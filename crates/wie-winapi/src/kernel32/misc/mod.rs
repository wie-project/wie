use super::{
    Context, ERROR_INVALID_PARAMETER, FIXED_PERFORMANCE_FREQUENCY, FLS_OUT_OF_INDEXES, FlsSlot,
    GUEST_OS_BUILD, GUEST_OS_MAJOR, GUEST_OS_MINOR, GUEST_OS_PLATFORM_NT, HandlerContext,
    LANG_EN_US, OnceLock, PF_3DNOW_INSTRUCTIONS_AVAILABLE, PF_CHANNELS_ENABLED,
    PF_COMPARE_EXCHANGE_DOUBLE, PF_COMPARE_EXCHANGE128, PF_COMPARE64_EXCHANGE128,
    PF_FASTFAIL_AVAILABLE, PF_FLOATING_POINT_PRECISION_ERRATA, PF_MMX_INSTRUCTIONS_AVAILABLE,
    PF_NX_ENABLED, PF_PAE_ENABLED, PF_RDTSC_INSTRUCTION_AVAILABLE, PF_RDWRFSGSBASE_AVAILABLE,
    PF_SSE_DAZ_MODE_AVAILABLE, PF_SSE3_INSTRUCTIONS_AVAILABLE, PF_XMMI_INSTRUCTIONS_AVAILABLE,
    PF_XMMI64_INSTRUCTIONS_AVAILABLE, PF_XSAVE_ENABLED, Result, TIME_ZONE_ID_INVALID,
    TIME_ZONE_ID_UNKNOWN, WinApiHandlerResult, WinApiState, checked_address, low_u32,
    read_guest_ansi_lossy, read_guest_utf16_lossy, ret_bool_true, ret_u64, write_capped_string_a,
    write_capped_string_w, write_guest_u16, write_guest_u32, write_guest_u64,
};
use crate::user32::lang::ui_language;
use crate::user32::low_i32;

pub use host_facts::*;
pub use identity::*;
pub use profile::*;
pub use time::*;
pub use topology::*;

mod host_facts;
mod identity;
mod profile;
mod time;
mod topology;

/// Resolve the host computer and DNS names now, on the calling thread.
///
/// Both are `OnceLock` caches whose first use spawns a host process
/// (`scutil --get ComputerName`, `hostname`), so a handler that trips one holds
/// the shared WinAPI state lock across the spawn and the presenter waits it
/// out. Session init fills them instead (see
/// [`crate::host_facts::prefetch_host_facts`]); the values, and the once-only
/// fill, are unchanged.
pub(crate) fn prefetch_host_names() {
    identity::friendly_computer_name();
    identity::dns_hostname();
}

pub(crate) fn packed_version() -> u64 {
    // Low byte major, next minor, high word build. The high bit of the high
    // word is the WINDOWS 9x marker — clear on the NT family — so it stays
    // clear here: Wine's PE code (and plenty of real code) tests
    // `GetVersion() >= 0x8000_0000` to pick its Win9x branch, and shell32's
    // pidl walk recurses forever inside that branch.
    let packed = GUEST_OS_MAJOR | (GUEST_OS_MINOR << 8) | (GUEST_OS_BUILD << 16);
    u64::from(packed)
}
/// Handles `KERNEL32.dll!GetVersion` (legacy packed DWORD).
pub fn handle_get_version(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = packed_version();
    ctx.finish(return_value)
}
/// Fill an `OSVERSIONINFO{A,W}` / `OSVERSIONINFOEXW` / `RTL_OSVERSIONINFO*` at
/// `info_va`: the numeric fields, then every byte the caller's declared
/// `dwOSVersionInfoSize` covers past them (zeroed — WIE reports no service
/// pack). All of those structs put the fields at the same offsets.
pub(crate) fn fill_version_info(engine: &mut dyn wie_cpu::CpuEngine, info_va: u64) -> Result<()> {
    /// `sizeof(OSVERSIONINFOEXW)` — the largest of the three.
    const EX_SIZE: u32 = 284;
    /// Offset of `szCSDVersion`.
    const TEXT_OFFSET: u32 = 20;

    let size = crate::guest_memory::read_u32(engine, info_va)?.min(EX_SIZE);
    let tail = vec![0_u8; usize::try_from(size.saturating_sub(TEXT_OFFSET))?];
    engine.mem_write(info_va + u64::from(TEXT_OFFSET), &tail)?;

    // OSVERSIONINFOA:
    // DWORD dwOSVersionInfoSize; offset 0
    // DWORD dwMajorVersion;      offset 4
    // DWORD dwMinorVersion;      offset 8
    // DWORD dwBuildNumber;       offset 12
    // DWORD dwPlatformId;        offset 16
    let major_version_address = checked_address(info_va, 4, "dwMajorVersion");
    let minor_version_address = checked_address(info_va, 8, "dwMinorVersion");
    let build_number_address = checked_address(info_va, 12, "dwBuildNumber");
    let platform_id_address = checked_address(info_va, 16, "dwPlatformId");

    write_guest_u32(engine, major_version_address, GUEST_OS_MAJOR)?;
    write_guest_u32(engine, minor_version_address, GUEST_OS_MINOR)?;
    write_guest_u32(engine, build_number_address, GUEST_OS_BUILD)?;
    write_guest_u32(engine, platform_id_address, GUEST_OS_PLATFORM_NT)
}
/// Handles `KERNEL32.dll!GetVersionExA`.
pub fn handle_get_version_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let version_info_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GetVersionExA")?;

    if version_info_va == 0 {
        return ctx.finish(0);
    }

    fill_version_info(ctx.engine, version_info_va)?;

    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetVersionExW` — the same fill as `GetVersionExA`
/// (the numeric fields sit at the same offsets; the wide `szCSDVersion` comes
/// out as the same zeroed tail).
pub fn handle_get_version_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_version_ex_a(ctx)
}
/// Handles `KERNEL32.dll!GetCommandLineA`.
pub fn handle_get_command_line_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let command_line_va = ctx.environment.command_line_a_ptr;
    ctx.finish(command_line_va)
}
/// Handles `KERNEL32.dll!GetCommandLineW`.
pub fn handle_get_command_line_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let command_line_va = ctx.environment.command_line_w_ptr;
    ctx.finish(command_line_va)
}
/// Handles `KERNEL32.dll!GetTickCount`.
pub fn handle_get_tick_count(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = super::clock::tick_count_32();
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetTickCount64`.
pub fn handle_get_tick_count_64(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = super::clock::tick_count_64();
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!QueryPerformanceCounter`.
pub fn handle_query_performance_counter(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let counter_va = engine
        .read_rcx()
        .context("failed to read RCX for QueryPerformanceCounter")?;

    if counter_va != 0 {
        write_guest_u64(engine, counter_va, super::clock::performance_counter())?;
    }

    ctx.finish(1)
}
/// Handles `QueryUnbiasedInterruptTime[Precise]`: time since boot in 100 ns
/// units. Chromium delay-loads the precise one and aborts when it is missing.
pub fn handle_query_unbiased_interrupt_time(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let time_va = engine
        .read_rcx()
        .context("failed to read RCX for QueryUnbiasedInterruptTime")?;
    if time_va != 0 {
        write_guest_u64(engine, time_va, super::clock::performance_counter())?;
    }
    ctx.finish(u64::from(time_va != 0))
}
/// Guest VA of `index` in the calling thread's own FLS block, or `None` past
/// the last slot the TEB holds.
///
/// FLS is per thread on Windows: the slots live in the TEB page the engine is
/// bound to (`engine.gs_base()` — the primary thread's fixed TEB, a worker's
/// own `PerThreadTeb`), so the same index resolves to different storage on
/// different threads. A single process-wide array would hand one thread a
/// pointer another thread stored, which is how a `base::ThreadLocalStorage`
/// user ends up dereferencing a small integer.
fn fls_slot_va(engine: &dyn wie_cpu::CpuEngine, index: u32) -> Option<u64> {
    let index = u64::from(index);
    if index >= wie_cpu::guest_layout::TEB_FLS_SLOT_COUNT {
        return None;
    }
    Some(
        engine
            .gs_base()
            .saturating_add(wie_cpu::guest_layout::TEB_FLS_SLOTS_OFFSET)
            .saturating_add(index.saturating_mul(8)),
    )
}
/// Handles `KERNEL32.dll!FlsAlloc`.
pub fn handle_fls_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _callback = engine
        .read_rcx()
        .context("failed to read RCX for FlsAlloc")?;

    let index = state.heap_state.next_fls_index;

    let return_value = if index == u32::MAX {
        FLS_OUT_OF_INDEXES
    } else {
        state.heap_state.next_fls_index = index.checked_add(1).context("FLS index overflow")?;

        state.heap_state.fls_slots.push(FlsSlot { index });
        // The slot starts empty in every thread: a TEB is zero-filled at
        // creation (`PerThreadTeb::init`), so a freshly allocated index has no
        // value to clear in this or any other thread.
        u64::from(index)
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!FlsFree`.
pub fn handle_fls_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let index_raw = engine
        .read_rcx()
        .context("failed to read RCX for FlsFree")?;

    let index = u32::try_from(index_raw).context("FlsFree index does not fit u32")?;

    state
        .heap_state
        .fls_slots
        .retain(|slot| slot.index != index);
    // Only the caller's block is reachable here; another thread's data in the
    // same slot dies with that thread's TEB, which is what Windows leaves
    // unspecified too.
    if let Some(slot_va) = fls_slot_va(engine, index) {
        drop(engine.mem_write(slot_va, &0_u64.to_le_bytes()));
    }

    ctx.finish(1)
}
/// Handles `KERNEL32.dll!FlsSetValue`.
pub fn handle_fls_set_value(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let index_raw = engine
        .read_rcx()
        .context("failed to read RCX for FlsSetValue")?;

    let value = engine
        .read_rdx()
        .context("failed to read RDX for FlsSetValue")?;

    let index = u32::try_from(index_raw).context("FlsSetValue index does not fit u32")?;

    let Some(slot_va) = fls_slot_va(engine, index) else {
        return ctx.finish(0);
    };
    if !state
        .heap_state
        .fls_slots
        .iter()
        .any(|slot| slot.index == index)
    {
        state.heap_state.fls_slots.push(FlsSlot { index });
    }
    write_guest_u64(engine, slot_va, value)?;

    ctx.finish(1)
}
/// Handles `KERNEL32.dll!FlsGetValue`.
pub fn handle_fls_get_value(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let index_raw = engine
        .read_rcx()
        .context("failed to read RCX for FlsGetValue")?;

    let index = u32::try_from(index_raw).context("FlsGetValue index does not fit u32")?;

    let return_value = match fls_slot_va(engine, index) {
        Some(slot_va) => super::read_u64(engine, slot_va).unwrap_or(0),
        None => 0,
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!SetHandleCount`.
pub fn handle_set_handle_count(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle_count = engine
        .read_rcx()
        .context("failed to read RCX for SetHandleCount")?;

    ctx.finish(handle_count)
}
/// Handles `KERNEL32.dll!GetEnvironmentStringsW`: a fresh `NAME=value\0…\0`
/// block of the live environment, released with `FreeEnvironmentStringsW`.
///
/// Never the startup block: the CRT's `_putenv` calls `SetEnvironmentVariable`
/// and then rebuilds `_environ`/`_wenviron` from this call, so a stale block
/// silently drops every variable the guest set (Qt's `QT_STYLE_OVERRIDE`).
pub fn handle_get_environment_strings_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let mut units: Vec<u16> = Vec::new();
    for (name, value) in &ctx.state.process.environment {
        units.extend(name.encode_utf16());
        units.push(u16::from(b'='));
        units.extend(value.encode_utf16());
        units.push(0);
    }
    if units.is_empty() {
        units.push(0);
    }
    units.push(0);
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    let size = u64::try_from(bytes.len()).context("environment block length")?;
    let address = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(ctx.engine, size);
    if address != 0 {
        ctx.engine.mem_write(address, &bytes)?;
    }
    ctx.finish(address)
}
/// Handles `KERNEL32.dll!FreeEnvironmentStringsW`.
pub fn handle_free_environment_strings_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let block = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for FreeEnvironmentStringsW")?;
    // The startup block (the PEB's copy) is not a heap block.
    if block != 0 && block != ctx.environment.environment_strings_w_ptr {
        let _freed = ctx
            .heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .free_coherent(ctx.engine, block);
    }
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetLastError`.
pub fn handle_get_last_error(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = u64::from(ctx.last_error().last_error());

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!SetLastError`.
pub fn handle_set_last_error(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let error_raw = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for SetLastError")?;

    let error =
        u32::try_from(error_raw & 0xffff_ffff).context("SetLastError value does not fit u32")?;

    // `SetLastError` sets the alias; the dispatch boundary publishes it to the
    // guest's TEB (ADR-0005 stage 3, `LastErrorAccess`).
    ctx.last_error().set_process_last_error(error);

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!AddVectoredExceptionHandler`.
///
/// The registration is recorded and the handle is real; it is never dispatched,
/// because a fault no guest SEH frame claims ends the session with the `FAULT`
/// dump rather than calling a guest handler. Chromium installs one to catch
/// faults on its own terms, and a refused registration sends it down its
/// "no exception handling" path.
pub fn handle_add_vectored_exception_handler(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const API: &str = "AddVectoredExceptionHandler";
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let first = low_u32(engine.read_rcx()?, API)?;
    let handler = engine.read_rdx()?;
    // A NULL handler is the documented failure.
    if handler == 0 {
        return ctx.finish(0);
    }
    let handle = state.kernel.vectored_handlers.add(handler, first != 0);
    ctx.finish(handle)
}
/// Handles `KERNEL32.dll!RemoveVectoredExceptionHandler` — TRUE only for a
/// handle [`handle_add_vectored_exception_handler`] issued.
pub fn handle_remove_vectored_exception_handler(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let removed = ctx.state.kernel.vectored_handlers.remove(handle);
    ctx.finish(u64::from(removed))
}
/// Handles `KERNEL32.dll!SetUnhandledExceptionFilter`.
pub fn handle_set_unhandled_exception_filter(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _filter_va = engine
        .read_rcx()
        .context("failed to read RCX for SetUnhandledExceptionFilter")?;

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!GetSystemDefaultLangID`.
pub fn handle_get_system_default_lang_id(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(LANG_EN_US)
}
/// Handles `KERNEL32.dll!GetUserDefaultLangID`.
pub fn handle_get_user_default_lang_id(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(LANG_EN_US)
}
/// Handles `KERNEL32.dll!GetUserDefaultUILanguage`.
pub fn handle_get_user_default_ui_language(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // Reads the process-wide UI language (OnceLock, host-derived) so the
    // reported language always agrees with locale-aware resource resolution.
    let return_value = u64::from(ui_language());
    ctx.finish(return_value)
}
/// Handles dynamic `KERNEL32.dll!EncodePointer`.
pub fn handle_encode_pointer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let pointer = engine
        .read_rcx()
        .context("failed to read RCX for EncodePointer")?;

    ctx.finish(pointer)
}
/// Handles dynamic `KERNEL32.dll!DecodePointer`.
pub fn handle_decode_pointer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let pointer = engine
        .read_rcx()
        .context("failed to read RCX for DecodePointer")?;

    ctx.finish(pointer)
}
pub fn handle_set_file_apis_to_oem(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    ret_u64(engine, 0, "SetFileApisToOEM")
}
pub fn handle_query_performance_frequency(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let ptr = engine.read_rcx().context("QueryPerformanceFrequency RCX")?;
    if ptr != 0 {
        write_guest_u64(engine, ptr, FIXED_PERFORMANCE_FREQUENCY)?;
    }
    ret_bool_true(engine, "QueryPerformanceFrequency")
}
/// `SYSTEM_INFO` field offsets (sysinfoapi.h, Win64).
const SI_PROCESSOR_ARCHITECTURE: usize = 0;
/// End offset of the 16-bit processor-architecture field in the `SYSTEM_INFO` union.
const SI_PROCESSOR_ARCHITECTURE_END: usize = 2;
const SI_PAGE_SIZE: usize = 4;
const SI_MIN_APP_ADDRESS: usize = 8;
const SI_MAX_APP_ADDRESS: usize = 16;
const SI_ACTIVE_PROCESSOR_MASK: usize = 24;
const SI_NUMBER_OF_PROCESSORS: usize = 32;
const SI_PROCESSOR_TYPE: usize = 36;
const SI_ALLOCATION_GRANULARITY: usize = 40;
const SI_PROCESSOR_LEVEL: usize = 44;
const SI_PROCESSOR_REVISION: usize = 46;
/// Byte size of `SYSTEM_INFO` on Win64.
const SYSTEM_INFO_SIZE: usize = 48;

/// Handles `KERNEL32.dll!GetSystemInfo` — the fixed mock identity.
pub fn handle_get_system_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let ptr = engine.read_rcx().context("GetSystemInfo RCX")?;
    if ptr != 0 {
        // SYSTEM_INFO on x64 (48 bytes):
        // union { DWORD dwOemId; struct { WORD wProcessorArchitecture; WORD wReserved; } }
        // DWORD dwPageSize;
        // LPVOID lpMinimumApplicationAddress;
        // LPVOID lpMaximumApplicationAddress;
        // DWORD_PTR dwActiveProcessorMask;
        // DWORD dwNumberOfProcessors;
        // DWORD dwProcessorType;
        // DWORD dwAllocationGranularity;
        // WORD wProcessorLevel;
        // WORD wProcessorRevision;
        let mut buf = [0_u8; SYSTEM_INFO_SIZE];
        // wProcessorArchitecture = 9 (PROCESSOR_ARCHITECTURE_AMD64)
        buf[SI_PROCESSOR_ARCHITECTURE..SI_PROCESSOR_ARCHITECTURE_END]
            .copy_from_slice(&9_u16.to_le_bytes());
        // dwPageSize = 0x1000
        buf[SI_PAGE_SIZE..SI_MIN_APP_ADDRESS].copy_from_slice(&0x1000_u32.to_le_bytes());
        // min app address 0x10000
        buf[SI_MIN_APP_ADDRESS..SI_MAX_APP_ADDRESS].copy_from_slice(&0x1_0000_u64.to_le_bytes());
        // max app address
        buf[SI_MAX_APP_ADDRESS..SI_ACTIVE_PROCESSOR_MASK]
            .copy_from_slice(&0x0000_7fff_ffff_ffff_u64.to_le_bytes());
        // active processor mask = 1
        buf[SI_ACTIVE_PROCESSOR_MASK..SI_NUMBER_OF_PROCESSORS]
            .copy_from_slice(&1_u64.to_le_bytes());
        // number of processors = 1
        buf[SI_NUMBER_OF_PROCESSORS..SI_PROCESSOR_TYPE].copy_from_slice(&1_u32.to_le_bytes());
        // processor type = 8664
        buf[SI_PROCESSOR_TYPE..SI_ALLOCATION_GRANULARITY].copy_from_slice(&8664_u32.to_le_bytes());
        // allocation granularity = 0x10000
        buf[SI_ALLOCATION_GRANULARITY..SI_PROCESSOR_LEVEL]
            .copy_from_slice(&0x1_0000_u32.to_le_bytes());
        // level / revision
        buf[SI_PROCESSOR_LEVEL..SI_PROCESSOR_REVISION].copy_from_slice(&6_u16.to_le_bytes());
        buf[SI_PROCESSOR_REVISION..].copy_from_slice(&0x3c03_u16.to_le_bytes());
        engine.mem_write(ptr, &buf).context("GetSystemInfo write")?;
    }
    ret_u64(engine, 0, "GetSystemInfo")
}
pub fn handle_is_processor_feature_present(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let feature = low_u32(engine.read_rcx()?, "IsProcessorFeaturePresent")?;
    // The Haswell-class set `cpuid` advertises (see `wie_cpu::exec::cpuid_leaf`),
    // and nothing besides: an unknown feature, or one this CPU does not have —
    // 3DNow!, RDRAND, FSGSBASE — answers FALSE. `PF_FASTFAIL_AVAILABLE` is TRUE
    // because the guest `int 29` path is served, and `PF_XSAVE_ENABLED` follows
    // the XSAVE/OSXSAVE bits leaf 1 carries.
    let present = match feature {
        PF_COMPARE_EXCHANGE_DOUBLE
        | PF_MMX_INSTRUCTIONS_AVAILABLE
        | PF_XMMI_INSTRUCTIONS_AVAILABLE
        | PF_RDTSC_INSTRUCTION_AVAILABLE
        | PF_PAE_ENABLED
        | PF_XMMI64_INSTRUCTIONS_AVAILABLE
        | PF_SSE_DAZ_MODE_AVAILABLE
        | PF_NX_ENABLED
        | PF_SSE3_INSTRUCTIONS_AVAILABLE
        | PF_COMPARE_EXCHANGE128
        | PF_COMPARE64_EXCHANGE128
        | PF_CHANNELS_ENABLED
        | PF_XSAVE_ENABLED
        | PF_FASTFAIL_AVAILABLE => true,
        // Named so that the FALSE answer is a decision rather than a gap: the
        // Pentium FDIV erratum, 3DNow! (no translated instruction), and
        // FSGSBASE (leaf 7 EBX bit 0 is clear).
        PF_FLOATING_POINT_PRECISION_ERRATA
        | PF_3DNOW_INSTRUCTIONS_AVAILABLE
        | PF_RDWRFSGSBASE_AVAILABLE => false,
        _ => false,
    };
    ret_u64(engine, u64::from(present), "IsProcessorFeaturePresent")
}
pub fn handle_get_large_page_minimum(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    ret_u64(engine, 0, "GetLargePageMinimum")
}
/// Handles `KERNEL32.dll!FormatMessageA` — the ANSI spelling of
/// [`handle_format_message_w`], with the same zero-length answer.
///
/// Chromium formats a `Win32Error` only on an error path, and it treats
/// "0 characters written" as "no message text" rather than a failure, so the
/// empty answer keeps the diagnostic path alive instead of stopping the session.
pub fn handle_format_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine.read_rcx()?;
    let _source = engine.read_rdx()?;
    let _message_id = engine.read_r8()?;
    let _language_id = engine.read_r9()?;
    // Buffer args ignored; report 0 characters written.
    ret_u64(engine, 0, "FormatMessageA")
}

pub fn handle_format_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine.read_rcx()?;
    let _source = engine.read_rdx()?;
    let _message_id = engine.read_r8()?;
    let _language_id = engine.read_r9()?;
    // Buffer args ignored; report 0 characters written.
    ret_u64(engine, 0, "FormatMessageW")
}
/// `PRODUCT_PROFESSIONAL` — the edition WIE's registry reports
/// (`CurrentBuild 19045`, Windows 10 22H2 Pro).
const PRODUCT_PROFESSIONAL: u32 = 0x30;

/// Handles `KERNEL32.dll!GetProductInfo` — the edition of the running Windows.
///
/// `BOOL GetProductInfo(DWORD dwOSMajorVersion, DWORD dwOSMinorVersion,
/// DWORD dwSpMajorVersion, DWORD dwSpMinorVersion, PDWORD pdwReturnedProductType)`.
/// The version arguments are an input the caller asserts ("tell me about
/// 10.0"), not something WIE consults: the answer is this process's one
/// edition, the same way `GetVersionEx` reports one version. Chromium uses it
/// to recognise editions with restricted features (Starter, Education); Pro is
/// the desktop edition with none of them.
pub fn handle_get_product_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _os_major = engine.read_rcx()?;
    let _os_minor = engine.read_rdx()?;
    let _sp_major = engine.read_r8()?;
    let _sp_minor = engine.read_r9()?;
    let product_out_va = crate::win64_args::arg(engine, 4)?;
    if product_out_va == 0 {
        ctx.state.process.last_error = crate::kernel32::ERROR_INVALID_PARAMETER;
        return ret_u64(engine, 0, "GetProductInfo");
    }
    crate::guest_memory::write_u32(engine, product_out_va, PRODUCT_PROFESSIONAL)?;
    ctx.state.process.last_error = 0;
    ret_u64(engine, 1, "GetProductInfo")
}

/// Handles `KERNEL32.dll!GetNativeSystemInfo` — the same `SYSTEM_INFO` as
/// [`handle_get_system_info`].
///
/// The two differ only for a WOW64 process (a 32-bit guest asking about the
/// native architecture), and WIE runs 64-bit guests only, so the "native" view
/// is the only view there is.
pub fn handle_get_native_system_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_system_info(ctx)
}

/// Handles `KERNEL32.dll!GetErrorMode` — the mode `SetErrorMode` last set.
///
/// `UINT GetErrorMode(void)`: no `SetErrorMode` call yet means the documented
/// default of 0, which is what the state starts at.
pub fn handle_get_error_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(ctx.state.process.error_mode))
}

/// Handles `KERNEL32.dll!SwitchToThread` — yield the host thread.
///
/// `BOOL SwitchToThread(void)`: the guest scheduler is cooperative (one quantum
/// at a time per thread), so a yield is exactly "let the next runnable guest
/// thread run". TRUE reports that a switch was possible, which it is whenever
/// another guest thread is parked at a stop.
pub fn handle_switch_to_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    std::thread::yield_now();
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!SetThreadStackGuarantee`.
///
/// `BOOL SetThreadStackGuarantee(PULONG)` reserves stack for a stack-overflow
/// handler and hands back the previous reserve. Every Rust program calls it
/// before `main`. WIE keeps no reserve, so the previous one is always 0.
pub fn handle_set_thread_stack_guarantee(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let size_ptr = ctx.engine.read_rcx()?;
    if size_ptr == 0 {
        ctx.state.set_last_error(super::ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    write_guest_u32(&mut *ctx.engine, size_ptr, 0)?;
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!VirtualLock` — always succeeds.
///
/// `BOOL VirtualLock(LPVOID, SIZE_T)`: guest memory is host memory; WIE has no
/// pageable working set to pin, so pinning is a no-op that already holds.
pub fn handle_virtual_lock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _address = engine.read_rcx()?;
    let _size = engine.read_rdx()?;
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!VirtualUnlock` — the inverse no-op of
/// [`handle_virtual_lock`]. FALSE would claim a page was never locked.
pub fn handle_virtual_unlock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_virtual_lock(ctx)
}

/// Handles `KERNEL32.dll!AreFileApisANSI` — TRUE, the ANSI file API set.
///
/// WIE's `...A` file callers are served from the same stubs as the `...W` ones
/// (`SetFileApisToOEM`/`SetFileApisToANSI` are not modelled), which is the
/// default ANSI state.
pub fn handle_are_file_apis_ansi(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!CheckRemoteDebuggerPresent` — FALSE, not debugged.
///
/// Both out-parameters matter: `*pbDebuggerPresent` is cleared, and the call
/// succeeds, because `IsDebuggerPresent` already reports FALSE.
pub fn handle_check_remote_debugger_present(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let present_out_va = engine.read_rdx()?;
    if present_out_va != 0 {
        crate::guest_memory::write_u32(engine, present_out_va, 0)?;
    }
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!RtlCaptureStackBackTrace`.
///
/// No frame is reported: WIE exposes no unwind to Win32, and the callers are
/// diagnostic paths (`CaptureStackBackTrace`, WER, `dbghelp`) that a zero means
/// "no trace" for. Reading return addresses off the raw stack instead would
/// hand a logger a stack that never happened.
pub fn handle_rtl_capture_stack_back_trace(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _frames_to_skip = engine.read_rcx()?;
    let _frames_to_capture = engine.read_rdx()?;
    let _back_trace = engine.read_r8()?;
    let hash_va = engine.read_r9()?;
    if hash_va != 0 {
        crate::guest_memory::write_u32(engine, hash_va, 0)?;
    }
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!GetPriorityClass` — `NORMAL_PRIORITY_CLASS`.
///
/// WIE does not schedule by priority (guest threads are cooperative), so the
/// class it reports is the one it always runs at; `SetPriorityClass` accepts a
/// request and keeps this answer.
pub fn handle_get_priority_class(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    ret_u64(
        engine,
        u64::from(crate::kernel32::NORMAL_PRIORITY_CLASS),
        "GetPriorityClass",
    )
}

/// Handles `KERNEL32.dll!SetPriorityClass` — accept and report success.
pub fn handle_set_priority_class(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let _priority = engine.read_rdx()?;
    ret_u64(engine, 1, "SetPriorityClass")
}

/// Handles `KERNEL32.dll!GetProcessHandleCount` — the handles WIE tracks for
/// this process.
///
/// WIE's handle tables are the open kernel objects, open files and loaded
/// modules; the sum is the honest count of what this process holds.
pub fn handle_get_process_handle_count(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let count_out_va = engine.read_rdx()?;
    if count_out_va == 0 {
        ctx.state.process.last_error = crate::kernel32::ERROR_INVALID_PARAMETER;
        return ret_u64(engine, 0, "GetProcessHandleCount");
    }
    let count = ctx.state.kernel.sync.objects.len()
        + ctx.state.file_io.open_files.len()
        + ctx.state.module_state.loaded_modules.len();
    crate::guest_memory::write_u32(
        engine,
        count_out_va,
        u32::try_from(count).unwrap_or(u32::MAX),
    )?;
    ret_u64(engine, 1, "GetProcessHandleCount")
}

/// Largest mitigation-policy structure WIE will answer into.
///
/// The real structures are 4 bytes (`PROCESS_MITIGATION_*_POLICY`), and the
/// largest (`PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY`) is 4 as well; the
/// bound rejection is for a caller that passes a size no policy has.
const MITIGATION_POLICY_MAX_SIZE: usize = 64;

/// Handles `KERNEL32.dll!GetProcessMitigationPolicy`.
///
/// `BOOL GetProcessMitigationPolicy(HANDLE hProcess,
/// PROCESS_MITIGATION_POLICY MitigationPolicy, PVOID lpBuffer,
/// SIZE_T dwLength)`: WIE applies **no** mitigation policies (no DEP/ASLR/CFG
/// emulation state, no dynamic-code restriction), so every policy's truthful
/// answer is a zero-filled structure — "this policy is not enforced here" —
/// rather than an `ERROR_INVALID_PARAMETER` a caller would read as "this policy
/// does not exist". Chromium probes several of them at startup to decide
/// whether it must arm its own mitigations, and an all-zero state is the answer
/// that matches what WIE actually does.
pub fn handle_get_process_mitigation_policy(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let _policy = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let length = engine.read_r9()?;
    let Ok(length) = usize::try_from(length) else {
        ctx.state.process.last_error = crate::kernel32::ERROR_INVALID_PARAMETER;
        return ret_u64(engine, 0, "GetProcessMitigationPolicy");
    };
    if buffer_va == 0 || length == 0 || length > MITIGATION_POLICY_MAX_SIZE {
        ctx.state.process.last_error = crate::kernel32::ERROR_INVALID_PARAMETER;
        return ret_u64(engine, 0, "GetProcessMitigationPolicy");
    }
    engine.mem_write(buffer_va, &vec![0_u8; length])?;
    ctx.state.process.last_error = 0;
    ret_u64(engine, 1, "GetProcessMitigationPolicy")
}

/// Handles `KERNEL32.dll!IsDebuggerPresent` — return FALSE.
pub fn handle_is_debugger_present(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
/// Handles `KERNEL32.dll!DebugBreak` — emit a trace warning (no real break).
pub fn handle_debug_break(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    tracing::warn!("DebugBreak called");
    ctx.finish(0)
}
/// Cap on one `OutputDebugString` message read from guest memory.
const MAX_DEBUG_STRING: usize = 1024;

/// Handles `KERNEL32.dll!OutputDebugStringA` — log and return.
pub fn handle_output_debug_string_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let msg_va = engine.read_rcx()?;
    if msg_va != 0 {
        let msg = read_guest_ansi_lossy(engine, msg_va, MAX_DEBUG_STRING).unwrap_or_default();
        tracing::debug!("OutputDebugStringA: {msg}");
    }
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!OutputDebugStringW` — log and return.
pub fn handle_output_debug_string_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let msg_va = engine.read_rcx()?;
    if msg_va != 0 {
        let msg = read_guest_utf16_lossy(engine, msg_va, MAX_DEBUG_STRING).unwrap_or_default();
        tracing::debug!("OutputDebugStringW: {msg}");
    }
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!SetErrorMode` — store and return previous mode.
pub fn handle_set_error_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let mode = u32::try_from(engine.read_rcx()? & 0xffff_ffff).unwrap_or(0);
    let prev = state.process.error_mode;
    state.process.error_mode = mode;
    ctx.finish(u64::from(prev))
}
/// Handles `KERNEL32.dll!SetThreadErrorMode` — store new mode, return previous.
pub fn handle_set_thread_error_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let mode = u32::try_from(engine.read_rcx()? & 0xffff_ffff).unwrap_or(0);
    let prev_mode_va = engine.read_rdx()?;
    let prev = state.process.error_mode;
    state.process.error_mode = mode;
    if prev_mode_va != 0 {
        write_guest_u32(engine, prev_mode_va, prev)?;
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!SetDefaultDllDirectories` — accept the flags, return
/// success.
///
/// The flags (`LOAD_LIBRARY_SEARCH_*`) choose the directories a *later*
/// `LoadLibraryEx` with `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` may search. WIE's
/// search order is fixed — a host-served builtin module first, then the
/// bottle's `System32` — so there is nothing here to reconfigure, and refusing
/// the call fails a guest that only means to make its own search explicit:
/// Chromium's sandboxed child calls this during startup and exits on `FALSE`
/// (`VSCodium`: the GPU process dying with code 1 right after its entry
/// point).
pub fn handle_set_default_dll_directories(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let flags = u32::try_from(engine.read_rcx()? & 0xffff_ffff).unwrap_or(0);
    tracing::debug!(flags, "SetDefaultDllDirectories");
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!SetProcessMitigationPolicy` — accept the policy,
/// return success.
///
/// A mitigation policy is a *restriction* the guest asks the OS to enforce on
/// itself: control-flow guard, dynamic code, image-load checks, strict handle
/// checks. WIE models none of them — there is no CFG to arm, and guest code is
/// translated rather than executed as the OS laid it out — so the honest
/// reading of "apply this restriction" is "there is nothing to apply", and the
/// restriction is what a guest would lose, not what it needs. Returning `FALSE`
/// stops the guest instead: Chromium's sandboxed child sets its mitigations
/// during startup and aborts the process on failure (`VSCodium`: the GPU
/// process exiting 1 straight after its entry point).
pub fn handle_set_process_mitigation_policy(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let policy = u32::try_from(engine.read_rcx()? & 0xffff_ffff).unwrap_or(0);
    let buffer = engine.read_rdx()?;
    let size = engine.read_r8()?;
    tracing::debug!(policy, buffer, size, "SetProcessMitigationPolicy");
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!RaiseException`.
///
/// An exception no frame handles takes Windows' default path: there is no
/// debugger and no top-level filter (`SetUnhandledExceptionFilter` records
/// none), so the process ends with the exception code as its exit code —
/// Chromium's out-of-memory `RaiseException(0xE0000008, ...)` is one — instead
/// of the session failing as an unsupported API.
///
/// That end is a [`crate::WinApiControlSignal::UnhandledException`], not a
/// return into the caller: `RaiseException` has no return path, and the caller
/// no longer exists, so resuming one frame later re-raises from the same RIP
/// forever (the guest's own noreturn fallthrough is `int3`).
pub(crate) fn handle_raise_exception(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let rcx = ctx.engine.read_rcx()?;
    let flags = ctx.engine.read_rdx()?;
    let count = ctx.engine.read_r8()?;
    let args_va = ctx.engine.read_r9()?;
    let result = crate::seh::dispatch_exception(&mut *ctx.engine, &mut *ctx.state);
    let Err(error) = result else {
        return result;
    };
    let Some(unhandled) = error.downcast_ref::<crate::seh::NoHandlerFound>() else {
        return Err(error);
    };
    // `dwExceptionCode`, or the code at the head of the `EXCEPTION_RECORD` the
    // internal throw stubs pass in its place.
    let code = if rcx > u64::from(u32::MAX) {
        crate::guest_memory::read_u32(&mut *ctx.engine, rcx).unwrap_or(0)
    } else {
        low_u32(rcx, "RaiseException")?
    };
    let frames: Vec<String> = crate::seh::guest_backtrace(&mut *ctx.engine, ctx.state, 16)
        .iter()
        .map(|(rip, _)| format!("{rip:#x}"))
        .collect();
    // The `lpArguments` array is the only channel the raising code has to say
    // WHY: Chromium's out-of-memory raise puts the failed size first, so a
    // crash report that drops it names no number at all.
    let arguments = exception_arguments(&mut *ctx.engine, args_va, count);
    tracing::error!(
        code = format_args!("{code:#x}"),
        throw_rip = format_args!("{:#x}", unhandled.throw_rip),
        flags = format_args!("{flags:#x}"),
        arguments = %arguments,
        backtrace = %frames.join(" <- "),
        "unhandled exception: the process exits with its code"
    );
    Err(anyhow::Error::from(
        crate::WinApiControlSignal::UnhandledException { code },
    ))
}

/// `nNumberOfArguments` `ULONG_PTR`s at `lpArguments`, comma-separated in hex,
/// or `none` when the caller passed a NULL array or a count too large to be a
/// real one.
fn exception_arguments(engine: &mut dyn wie_cpu::CpuEngine, args_va: u64, count: u64) -> String {
    const MAX_ARGUMENTS: u64 = 8;
    if args_va == 0 || count == 0 || count > MAX_ARGUMENTS {
        return String::from("none");
    }
    let mut values = Vec::new();
    for index in 0..count {
        let slot = args_va.wrapping_add(index.wrapping_mul(8));
        let mut bytes = [0_u8; 8];
        if engine.mem_read(slot, &mut bytes).is_err() {
            break;
        }
        values.push(format!("{:#x}", u64::from_le_bytes(bytes)));
    }
    values.join(",")
}
/// Win64 `CONTEXT64` layout offsets written by `RtlCaptureContext` (winnt.h).
const CONTEXT64_SIZE: usize = 0x200;
const CONTEXT64_FLAGS: usize = 0x30;
const CONTEXT64_GPRS: usize = 0x78;
const CONTEXT64_RFLAGS: usize = 0x44;
const CONTEXT64_RIP: usize = 0xF8;
const CONTEXT64_XMMS: usize = 0x100;
/// `CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_FLOATING_POINT`.
const CONTEXT64_FLAGS_VALUE: u32 = 0x0010_001F;

pub(crate) fn handle_rtl_capture_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use anyhow::Context;
    let engine = &mut *ctx.engine;

    let ctx_va = engine.read_rcx()?;
    if ctx_va == 0 {
        return ctx.finish(0);
    }

    let tctx = engine.snapshot_thread_context();
    // Write CONTEXT64 at ctx_va (subset of the Win64 CONTEXT layout).
    let mut cbuf = [0_u8; CONTEXT64_SIZE];
    // ContextFlags at +0x30
    if let Some(slot) = cbuf.get_mut(CONTEXT64_FLAGS..CONTEXT64_FLAGS.saturating_add(4)) {
        slot.copy_from_slice(&CONTEXT64_FLAGS_VALUE.to_le_bytes());
    }
    // GPRs at +0x78..+0xF8 (Rax..R15), Rip at +0xF8
    for reg in 0_usize..16 {
        let off = CONTEXT64_GPRS.saturating_add(reg.saturating_mul(8));
        if let (Some(slot), Some(val)) =
            (cbuf.get_mut(off..off.saturating_add(8)), tctx.gpr.get(reg))
        {
            slot.copy_from_slice(&val.to_le_bytes());
        }
    }
    if let Some(slot) = cbuf.get_mut(CONTEXT64_RIP..CONTEXT64_RIP.saturating_add(8)) {
        slot.copy_from_slice(&tctx.rip.to_le_bytes());
    }
    // Rflags at +0x44
    if let Some(slot) = cbuf.get_mut(CONTEXT64_RFLAGS..CONTEXT64_RFLAGS.saturating_add(8)) {
        slot.copy_from_slice(&u64::from(tctx.rflags).to_le_bytes());
    }
    // XMM0..XMM15 at +0x100
    for i in 0_usize..16 {
        let off = CONTEXT64_XMMS.saturating_add(i.saturating_mul(16));
        if let (Some(slot), Some(val)) =
            (cbuf.get_mut(off..off.saturating_add(16)), tctx.xmm.get(i))
        {
            slot.copy_from_slice(&val.to_le_bytes());
        }
    }
    engine
        .mem_write(ctx_va, &cbuf)
        .context("RtlCaptureContext: failed to write context")?;
    ctx.finish(0)
}
pub(crate) fn handle_rtl_unwind_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let target_frame = engine.read_rcx()?;
    let target_ip = engine.read_rdx()?;
    let return_value = engine.read_r9()?;
    let target_frame_rsp = if target_frame == 0 {
        None
    } else {
        Some(target_frame)
    };
    crate::seh::forced_unwind_to(engine, state, target_ip, target_frame_rsp, return_value)
}
/// Guest VA of the running thread's TEB slot for `index`, when it has one. The
/// slot is then the only copy: the in-guest `TlsGetValue` stub reads it.
fn teb_tls_slot(engine: &dyn wie_cpu::CpuEngine, index: usize) -> Option<u64> {
    use wie_cpu::guest_layout::{TEB_TLS_SLOT_COUNT, TEB_TLS_SLOTS_OFFSET};
    let index = u64::try_from(index).ok()?;
    (index < TEB_TLS_SLOT_COUNT).then(|| engine.gs_base() + TEB_TLS_SLOTS_OFFSET + index * 8)
}

pub(crate) fn handle_tls_get_value(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let index = engine.read_rcx()? & 0xffff_ffff;
    let idx = usize::try_from(index).unwrap_or(usize::MAX);
    // Microsoft: invalid index → 0 and last-error ERROR_INVALID_PARAMETER (87).
    let allocated = usize::try_from(state.kernel.threads.tls_index_count).unwrap_or(0);
    if idx >= allocated {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    state.kernel.threads.grow_active_tls_to_process_count();
    let value = match teb_tls_slot(engine, idx) {
        Some(slot) => crate::guest_memory::read_u64(engine, slot)?,
        None => state
            .kernel
            .threads
            .active
            .tls_values
            .get(idx)
            .copied()
            .unwrap_or(0),
    };
    state.process.last_error = 0;
    ctx.finish(value)
}
pub(crate) fn handle_tls_set_value(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let index = engine.read_rcx()? & 0xffff_ffff;
    let value = engine.read_rdx()?;
    let idx = usize::try_from(index).unwrap_or(usize::MAX);
    let allocated = usize::try_from(state.kernel.threads.tls_index_count).unwrap_or(0);
    if idx >= allocated {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    state.kernel.threads.grow_active_tls_to_process_count();
    if let Some(slot) = teb_tls_slot(engine, idx) {
        engine.mem_write(slot, &value.to_le_bytes())?;
        state.process.last_error = 0;
        return ctx.finish(1);
    }
    if let Some(slot) = state.kernel.threads.active.tls_values.get_mut(idx) {
        *slot = value;
        state.process.last_error = 0;
        return ctx.finish(1);
    }
    state.process.last_error = ERROR_INVALID_PARAMETER;
    ctx.finish(0)
}
pub(crate) fn handle_tls_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    // Process-wide index space; value storage is per active guest thread.
    let index = u64::from(state.kernel.threads.tls_index_count);
    state.kernel.threads.tls_index_count = state.kernel.threads.tls_index_count.saturating_add(1);
    state.kernel.threads.grow_active_tls_to_process_count();
    state.process.last_error = 0;
    ctx.finish(index)
}
pub(crate) fn handle_tls_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let index_raw = engine.read_rcx()?;
    let index = usize::try_from(index_raw).unwrap_or(usize::MAX);
    // Clear active thread value; index remains allocated (Windows does not reuse
    // TLS indices after TlsFree in a way micros depend on — zero is enough).
    let allocated = usize::try_from(state.kernel.threads.tls_index_count).unwrap_or(0);
    if index < allocated
        && let Some(slot) = teb_tls_slot(engine, index)
    {
        engine.mem_write(slot, &0_u64.to_le_bytes())?;
    } else if let Some(slot) = state.kernel.threads.active.tls_values.get_mut(index) {
        *slot = 0;
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!Sleep`.
pub fn handle_sleep(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // Flush any buffered console output so the frame is visible before sleeping.
    ctx.state.flush_console();
    let engine = &mut *ctx.engine;
    let milliseconds = engine.read_rcx().context("failed to read RCX for Sleep")?;
    let low32 = milliseconds & u64::from(u32::MAX);

    let policy = crate::idle::IdlePolicy::from_env_for(crate::idle::IdleContext::Persistent);
    // A real park blocks the host thread, and the caller of this handler holds
    // the shared WinAPI state lock for the whole of it — so hand the wait to the
    // runtime, which parks with no process lock held (`HostParkReason::Sleep`).
    // `Sleep(0)` keeps the plain in-handler yield: it costs microseconds, and
    // routing it through the park machinery would add two lock acquisitions per
    // yield, turning a cooperative yield into a lock convoy.
    if policy.should_park_sleep() && low32 > 0 {
        return Err(crate::WinApiControlSignal::HostPark {
            reason: crate::HostParkReason::Sleep {
                milliseconds: low32,
            },
        }
        .into());
    }
    crate::idle::apply_sleep(policy, low32);

    let return_value = 0;

    ctx.finish(return_value)
}
/// `GlobalAlloc` / `LocalAlloc` backing store: a guest-heap block, or 0 on OOM.
///
/// A zero-byte request still yields a distinct live handle, as on Windows — the
/// heap itself returns 0 for size 0, so the same `size == 0 -> 1` rule
/// `HeapAlloc` applies lives here. Wine's `ole32!clipbrd_create` opens the OLE
/// clipboard with `GlobalAlloc(GMEM_MOVEABLE | GMEM_SHARE, 0)` and treats a
/// NULL handle as out of memory, failing `OleSetClipboard` with
/// `CO_E_NOTINITIALIZED` for the rest of the session.
pub(crate) fn allocate_fake_heap_block(
    engine: &mut dyn wie_cpu::CpuEngine,
    heap: &std::sync::Arc<std::sync::Mutex<crate::GuestHeap>>,
    size: u64,
) -> u64 {
    let size = if size == 0 { 1 } else { size };
    heap.lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, size)
}
/// Handles `KERNEL32.dll!MulDiv`.
pub fn handle_mul_div(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let number_raw = engine.read_rcx().context("failed to read RCX for MulDiv")?;

    let numerator_raw = engine.read_rdx().context("failed to read RDX for MulDiv")?;

    let denominator_raw = engine.read_r8().context("failed to read R8 for MulDiv")?;

    let number = i64::from(low_i32(number_raw, "MulDiv number")?);
    let numerator = i64::from(low_i32(numerator_raw, "MulDiv numerator")?);
    let denominator = i64::from(low_i32(denominator_raw, "MulDiv denominator")?);

    let result = if denominator == 0 {
        -1_i64
    } else {
        number
            .checked_mul(numerator)
            .and_then(|product| product.checked_div(denominator))
            .unwrap_or(-1)
    };

    let result_i32 = i32::try_from(result).unwrap_or(-1);
    let result_u32 = u32::from_ne_bytes(result_i32.to_ne_bytes());
    let return_value = u64::from(result_u32);

    ctx.finish(return_value)
}

/// Handles `KERNEL32.dll!GetSystemPowerStatus`.
///
/// Honest host answer: on AC power, no battery present.
pub fn handle_get_system_power_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let status_va = engine
        .read_rcx()
        .context("failed to read RCX for GetSystemPowerStatus")?;
    if status_va == 0 {
        return ctx.finish(0);
    }
    // SYSTEM_POWER_STATUS (12 bytes):
    //   +0x0 BYTE ACLineStatus (1 = on AC)
    //   +0x1 BYTE BatteryFlag  (0x80 = no system battery)
    //   +0x2 BYTE BatteryLifePercent (255 = unknown)
    //   +0x3 BYTE SystemStatusFlag (0)
    //   +0x4 DWORD BatteryLifeTime (0xFFFFFFFF = unknown)
    //   +0x8 DWORD BatteryFullLifeTime (0xFFFFFFFF = unknown)
    let mut buf = [0_u8; 12];
    buf[0] = 1;
    buf[1] = 0x80;
    buf[2] = 0xFF;
    buf[4..8].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    buf[8..12].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    engine
        .mem_write(status_va, &buf)
        .context("failed to write SYSTEM_POWER_STATUS")?;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!SetThreadExecutionState` — returns the previous
/// `EXECUTION_STATE` (no host power management is exposed to the guest).
pub fn handle_set_thread_execution_state(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = engine
        .read_rcx()
        .context("failed to read RCX for SetThreadExecutionState")?;
    ctx.finish(state)
}
/// Handles `KERNEL32.dll!UnhandledExceptionFilter`.
///
/// Returning `EXCEPTION_CONTINUE_SEARCH` (0) lets the process terminate —
/// Windows calls this after the app's exception handlers all declined.
pub fn handle_unhandled_exception_filter(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _exception_ptrs = ctx.engine.read_rcx()?;
    ctx.finish(0)
}
/// Handles `KERNEL32.dll!SystemTimeToTzSpecificLocalTime`.
///
/// The guest has no timezone state; UTC and "local" are treated as identical
/// (the input SYSTEMTIME is copied to the output).
pub fn handle_system_time_to_tz_specific_local_time(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _tz = engine.read_rcx()?; // TIME_ZONE_INFORMATION*: ignored
    let utc_time_va = engine.read_rdx()?;
    let local_time_va = engine.read_r8()?;
    if utc_time_va == 0 || local_time_va == 0 {
        return ctx.finish(0);
    }
    let mut buf = [0_u8; 16];
    engine
        .mem_read(utc_time_va, &mut buf)
        .context("failed to read SYSTEMTIME")?;
    engine
        .mem_write(local_time_va, &buf)
        .context("failed to write SYSTEMTIME")?;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!SetThreadPriority` — no-op success (the guest thread
/// priority is not mapped to host scheduling).
pub fn handle_set_thread_priority(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    let _priority = ctx.engine.read_rdx()?;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!SetStdHandle`.
///
/// Records the redirect in the session's IPC table, so the guest's next
/// `GetStdHandle` returns the handle it set and `ReadFile`/`WriteFile` on that
/// value reaches the pipe end behind it. Passing `INVALID_HANDLE_VALUE` (or 0)
/// restores the console default.
pub fn handle_set_std_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let std_id = low_u32(ctx.engine.read_rcx()?, "SetStdHandle nStdHandle")?;
    let handle = ctx.engine.read_rdx()?;
    let redirect = if handle == 0 || handle == super::INVALID_HANDLE_VALUE {
        None
    } else {
        Some(handle)
    };
    ctx.state.ipc().set_std_handle(std_id, redirect);
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!CancelIo`: aborts the handle's in-flight overlapped
/// operation, the same one `CancelIoEx` aborts.
pub fn handle_cancel_io(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    super::os_floor::handle_cancel_io(ctx)
}
/// Handles `KERNEL32.dll!GetLocaleInfoA`.
///
/// Honest minimal answers for the common `LCType` queries: the ISO language /
/// country codes; anything else returns an empty string. The return value is
/// the buffer length in chars including the NUL (0 on failure).
pub fn handle_get_locale_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _locale = engine.read_rcx()?; // LCID: 0 = user default
    let lc_type_raw = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let buffer_len = low_u32(engine.read_r9()?, "GetLocaleInfoA buffer size")?;

    let lc_type = lc_type_raw & 0xFFFF;
    const LOCALE_SISO639LANGNAME: u64 = 0x0059;
    const LOCALE_SISO3166CTRYNAME: u64 = 0x005A;
    let answer: &str = match lc_type {
        LOCALE_SISO639LANGNAME => "en",
        LOCALE_SISO3166CTRYNAME => "US",
        _ => "",
    };
    if buffer_va == 0 {
        // Return the required size even without a buffer (some callers probe).
        return ctx.finish(u64::try_from(answer.len().saturating_add(1)).unwrap_or(0));
    }
    let copied = crate::guest_string::write_ansi_c_string(
        engine,
        buffer_va,
        usize::try_from(buffer_len).unwrap_or(0),
        answer,
    )
    .context("failed to write GetLocaleInfoA buffer")?;
    ctx.finish(u64::try_from(copied.saturating_add(1)).unwrap_or(0))
}

/// Handles `KERNEL32.dll!GetLocaleInfoW`: [`handle_get_locale_info_ex`] with an
/// LCID in place of the name, and WIE has one locale.
pub fn handle_get_locale_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_locale_info_ex(ctx)
}

/// Handles `KERNEL32.dll!GetLocaleInfoEx`.
///
/// `int GetLocaleInfoEx(LPCWSTR lpLocaleName, LCTYPE LCType, LPWSTR lpLCData,
/// int cchData)` — reports `en-US` locale values (strings or 32-bit numbers
/// when `LOCALE_RETURN_NUMBER` is set), supporting both size probes
/// (`cchData == 0` / `lpLCData == NULL`) and `ERROR_INSUFFICIENT_BUFFER`.
pub fn handle_get_locale_info_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const LOCALE_RETURN_NUMBER: u64 = 0x2000_0000;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _locale_name = engine.read_rcx()?;
    let lc_type_raw = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let buffer_len = low_u32(engine.read_r9()?, "GetLocaleInfoEx buffer size")?;

    let lc_type = lc_type_raw & 0xFFFF;
    if (lc_type_raw & LOCALE_RETURN_NUMBER) != 0 {
        // DWORD occupies 2 WCHARs (4 bytes).
        if buffer_va == 0 || buffer_len == 0 {
            return ctx.finish(2);
        }
        if buffer_len < 2 {
            state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
            return ctx.finish(0);
        }
        let num: u32 = match lc_type {
            0x000B => 437,  // LOCALE_IDEFAULTCODEPAGE
            0x000D => 1,    // LOCALE_IMEASURE (1 = US)
            0x0011 => 2,    // LOCALE_IDIGITS
            0x0012 => 1,    // LOCALE_ILZERO
            0x0023 => 0,    // LOCALE_ITIME (0 = 12-hour)
            0x1004 => 1252, // LOCALE_IDEFAULTANSICODEPAGE
            0x100C => 6,    // LOCALE_IFIRSTDAYOFWEEK (Sunday)
            _ => 0,
        };
        engine
            .mem_write(buffer_va, &num.to_le_bytes())
            .context("failed to write GetLocaleInfoEx number")?;
        return ctx.finish(2);
    }

    let answer: &str = match lc_type {
        0x0001 => "0409",           // LOCALE_ILANGUAGE
        0x0002 | 0x005C => "en-US", // LOCALE_SLOCALIZEDDISPLAYNAME / LOCALE_SNAME
        0x000B => "437",            // LOCALE_IDEFAULTCODEPAGE
        0x000D => "1",              // LOCALE_IMEASURE
        0x000E => ".",              // LOCALE_SDECIMAL
        0x000F => ",",              // LOCALE_STHOUSAND
        0x0010 => "3;0",            // LOCALE_SGROUPING
        0x0011 => "2",              // LOCALE_IDIGITS
        0x0012 => "1",              // LOCALE_ILZERO
        // LOCALE_SNATIVEDIGITS: Blink takes its ten characters unchecked.
        0x0013 => "0123456789",
        0x0014 => "$",                  // LOCALE_SCURRENCY
        0x001D => "/",                  // LOCALE_SDATE
        0x001E => ":",                  // LOCALE_STIME
        0x001F => "M/d/yyyy",           // LOCALE_SSHORTDATE
        0x0020 => "dddd, MMMM d, yyyy", // LOCALE_SLONGDATE
        0x0023 => "0",                  // LOCALE_ITIME
        0x0028 => "AM",                 // LOCALE_S1159
        0x0029 => "PM",                 // LOCALE_S2359
        0x0051 => "-",                  // LOCALE_SNEGATIVESIGN
        0x0059 => "en",                 // LOCALE_SISO639LANGNAME
        0x005A => "US",                 // LOCALE_SISO3166CTRYNAME
        0x0079 => "h:mm tt",            // LOCALE_SSHORTTIME
        0x1003 => "h:mm:ss tt",         // LOCALE_STIMEFORMAT
        0x1004 => "1252",               // LOCALE_IDEFAULTANSICODEPAGE
        0x100C => "6",                  // LOCALE_IFIRSTDAYOFWEEK
        _ => "",
    };

    let needed = answer.encode_utf16().count().saturating_add(1);
    if buffer_va == 0 || buffer_len == 0 {
        return ctx.finish(u64::try_from(needed).unwrap_or(0));
    }
    if usize::try_from(buffer_len).unwrap_or(0) < needed {
        state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
        return ctx.finish(0);
    }
    let copied = crate::guest_string::write_utf16_c_string(
        engine,
        buffer_va,
        usize::try_from(buffer_len).unwrap_or(0),
        answer,
    )
    .context("failed to write GetLocaleInfoEx buffer")?;
    ctx.finish(u64::try_from(copied.saturating_add(1)).unwrap_or(0))
}

/// Handles `KERNEL32.dll!VerSetConditionMask`.
///
/// Packs the 2-bit `VER_*` condition code into `ConditionMask` for every type
/// bit set in `TypeBitMask` (Microsoft Learn algorithm).
pub fn handle_ver_set_condition_mask(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let condition_mask = engine.read_rcx()?;
    let type_bit_mask = engine.read_rdx()?;
    let condition = engine.read_r8()? & 0xFF;

    let mut mask = condition_mask;
    for bit in 0_u64..32 {
        if type_bit_mask & (1_u64 << bit) != 0 {
            let shift = bit.saturating_mul(2);
            let cleared = mask & !(0b11_u64 << shift);
            mask = cleared | ((condition & 0b11) << shift);
        }
    }
    ctx.finish(mask)
}
/// Handles `KERNEL32.dll!VerifyVersionInfoW`.
///
/// Compares the guest-OS identity (`GUEST_OS_*` — Windows 10 19045) against
/// the `OSVERSIONINFOEXW` requirements using the condition-mask the caller
/// built with `VerSetConditionMask`. All present type conditions must pass
/// (AND semantics — the common `VER_GREATER_EQUAL` probe shape).
pub fn handle_verify_version_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let info_va = engine.read_rcx()?;
    let type_mask = low_u32(engine.read_rdx()?, "VerifyVersionInfoW type mask")?;
    let cond_mask = engine.read_r8()?;
    if info_va == 0 {
        return ctx.finish(0);
    }
    let mut buf = [0_u8; 0x20];
    let _unused = engine.mem_read(info_va, &mut buf);
    let field = |off: usize| -> u32 {
        let mut arr = [0_u8; 4];
        arr.copy_from_slice(buf.get(off..off.saturating_add(4)).unwrap_or(&[]));
        u32::from_le_bytes(arr)
    };
    let cond_for =
        |type_bit: u32| -> u32 { ((cond_mask >> (type_bit.saturating_mul(2))) & 3) as u32 };
    let cmp = |guest: u32, required: u32, cond: u32| -> bool {
        match cond {
            1 => guest == required, // VER_EQUAL
            2 => guest > required,  // VER_GREATER
            3 => guest >= required, // VER_GREATER_EQUAL
            4 => guest < required,  // VER_LESS
            5 => guest <= required, // VER_LESS_EQUAL
            _ => false,
        }
    };
    let mut results = Vec::new();
    if type_mask & 0x1 != 0 {
        results.push(cmp(GUEST_OS_MAJOR, field(4), cond_for(0)));
    }
    if type_mask & 0x2 != 0 {
        results.push(cmp(GUEST_OS_MINOR, field(8), cond_for(1)));
    }
    if type_mask & 0x4 != 0 {
        results.push(cmp(GUEST_OS_BUILD, field(12), cond_for(2)));
    }
    if type_mask & 0x8 != 0 {
        results.push(cmp(GUEST_OS_PLATFORM_NT, field(16), cond_for(3)));
    }
    let all_conditions_met = if results.is_empty() {
        true
    } else {
        results.iter().all(|&r| r)
    };
    ctx.finish(u64::from(all_conditions_met))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state};
    use wie_cpu::CpuEngine;

    /// `RtlCaptureStackBackTrace` reports no frames and leaves the hash at zero:
    /// a caller that logs a trace gets an empty one instead of invented IPs.
    #[test]
    fn rtl_capture_stack_back_trace_reports_no_frames() {
        let mut engine = test_engine();
        let mut state = test_state();

        /// Top of the fixture stack, with a return address already in it.
        const STACK_TOP: u64 = 0x100_FF00;
        const BACK_TRACE: u64 = 0x2000;
        const HASH: u64 = 0x2100;
        engine
            .mem_write(BACK_TRACE, &[0xaa_u8; 64])
            .expect("seed back-trace buffer");
        engine
            .mem_write(HASH, &0xffff_ffff_u32.to_le_bytes())
            .expect("seed hash");

        engine.write_rcx(0).ok();
        engine.write_rdx(8).ok();
        engine.write_r8(BACK_TRACE).ok();
        engine.write_r9(HASH).ok();
        engine.write_rsp(STACK_TOP).ok();

        let result = handle_rtl_capture_stack_back_trace(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlCaptureStackBackTrace handler");
        assert_eq!(result.return_value, 0, "no frames captured");

        let mut hash = [0_u8; 4];
        engine.mem_read(HASH, &mut hash).expect("read hash");
        assert_eq!(u32::from_le_bytes(hash), 0, "hash cleared");
        let mut buffer = [0_u8; 8];
        engine
            .mem_read(BACK_TRACE, &mut buffer)
            .expect("read back-trace buffer");
        assert_eq!(buffer, [0xaa_u8; 8], "no frame pointers are written");
    }

    /// `PF_*` answers track the Haswell-class feature set `cpuid` advertises:
    /// a TRUE for something the CPU lacks would let a guest take an
    /// instruction path the engine cannot run, and a FALSE for SSE2 breaks
    /// every CRT `memcpy` that dispatches on it.
    #[test]
    fn processor_features_track_the_cpuid_set() {
        let mut engine = test_engine();
        let mut state = test_state();
        let ask =
            |engine: &mut wie_cpu::IcedCpu, state: &mut crate::WinApiState, feature: u32| -> u64 {
                engine.write_rcx(u64::from(feature)).ok();
                handle_is_processor_feature_present(&mut HandlerContext::new(
                    engine,
                    test_environment(),
                    state,
                ))
                .expect("IsProcessorFeaturePresent")
                .return_value
            };

        // Present on the emulated CPU.
        for (feature, name) in [
            (PF_COMPARE_EXCHANGE_DOUBLE, "CX8"),
            (PF_MMX_INSTRUCTIONS_AVAILABLE, "MMX"),
            (PF_XMMI_INSTRUCTIONS_AVAILABLE, "SSE"),
            (PF_RDTSC_INSTRUCTION_AVAILABLE, "RDTSC"),
            (PF_PAE_ENABLED, "PAE"),
            (PF_XMMI64_INSTRUCTIONS_AVAILABLE, "SSE2"),
            (PF_SSE_DAZ_MODE_AVAILABLE, "DAZ"),
            (PF_NX_ENABLED, "NX"),
            (PF_SSE3_INSTRUCTIONS_AVAILABLE, "SSE3"),
            (PF_COMPARE_EXCHANGE128, "CX16"),
            (PF_COMPARE64_EXCHANGE128, "CX16 x64"),
            (PF_XSAVE_ENABLED, "XSAVE"),
            (PF_FASTFAIL_AVAILABLE, "fastfail"),
        ] {
            assert_eq!(ask(&mut engine, &mut state, feature), 1, "PF {name}");
        }

        // Absent, each for a named reason rather than by omission.
        for (feature, name) in [
            (PF_3DNOW_INSTRUCTIONS_AVAILABLE, "3DNow!"),
            (PF_FLOATING_POINT_PRECISION_ERRATA, "FDIV erratum"),
            (PF_RDWRFSGSBASE_AVAILABLE, "FSGSBASE"),
            // Not a feature id at all: an unknown number answers FALSE.
            (0xffff, "unknown"),
        ] {
            assert_eq!(ask(&mut engine, &mut state, feature), 0, "PF {name}");
        }
    }

    /// FLS is per thread: the same index resolves to each thread's own TEB
    /// block, so a value one thread stores is invisible to the next. One
    /// process-wide array would hand a worker the pointer another thread put
    /// there — the shape of bug that shows up as a small integer inside a path
    /// that dereferences it.
    #[test]
    fn fls_values_are_per_thread() {
        use wie_cpu::guest_layout::{TEB_FLS_SLOTS_OFFSET, TEB_PAGE_SIZE};
        const TEB_A: u64 = wie_cpu::GS_BASE;
        const TEB_B: u64 = wie_cpu::GS_BASE + 0x8000;
        const INDEX: u64 = 3;
        const VALUE_A: u64 = 0xAAAA_0000;

        let mut engine = test_engine();
        let mut state = test_state();
        for teb in [TEB_A, TEB_B] {
            engine
                .mem_map(teb, TEB_PAGE_SIZE, wie_cpu::RwxPerms::ALL)
                .expect("map TEB");
            engine
                .mem_write(teb, &vec![0_u8; TEB_PAGE_SIZE])
                .expect("zero TEB");
        }

        // Thread A stores into slot 3.
        engine.set_gs_base(TEB_A);
        engine.write_rcx(INDEX).ok();
        engine.write_rdx(VALUE_A).ok();
        let stored = handle_fls_set_value(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("FlsSetValue");
        assert_eq!(stored.return_value, 1, "in-range index stores");

        // Thread B sees its own (empty) slot, not A's value.
        engine.set_gs_base(TEB_B);
        engine.write_rcx(INDEX).ok();
        let read_b = handle_fls_get_value(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("FlsGetValue on thread B");
        assert_eq!(read_b.return_value, 0, "thread B's slot is still empty");

        // A's value is intact, and lives at A's own TEB + index*8.
        engine.set_gs_base(TEB_A);
        engine.write_rcx(INDEX).ok();
        let read_a = handle_fls_get_value(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("FlsGetValue on thread A");
        assert_eq!(read_a.return_value, VALUE_A);
        let mut slot = [0_u8; 8];
        engine
            .mem_read(TEB_A + TEB_FLS_SLOTS_OFFSET + INDEX * 8, &mut slot)
            .expect("read thread A's slot");
        assert_eq!(u64::from_le_bytes(slot), VALUE_A);

        // Out of range: NULL and FALSE, as Windows documents.
        engine
            .write_rcx(wie_cpu::guest_layout::TEB_FLS_SLOT_COUNT)
            .ok();
        let out_of_range = handle_fls_get_value(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("FlsGetValue out of range");
        assert_eq!(out_of_range.return_value, 0);
        engine
            .write_rcx(wie_cpu::guest_layout::TEB_FLS_SLOT_COUNT)
            .ok();
        engine.write_rdx(VALUE_A).ok();
        let out_of_range_set = handle_fls_set_value(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("FlsSetValue out of range");
        assert_eq!(out_of_range_set.return_value, 0);
    }

    #[test]
    fn get_locale_info_ex_handles_strings_numbers_and_buffer_sizing() {
        let mut engine = test_engine();
        let mut state = test_state();
        const BUF: u64 = 0x3000;
        const LOCALE_RETURN_NUMBER: u64 = 0x2000_0000;
        const LOCALE_SNAME: u64 = 0x005C;
        const LOCALE_IDEFAULTANSICODEPAGE: u64 = 0x1004;

        let call = |engine: &mut wie_cpu::IcedCpu,
                    state: &mut crate::WinApiState,
                    lc_type: u64,
                    buf: u64,
                    len: u64|
         -> u64 {
            engine.write_rcx(0).ok();
            engine.write_rdx(lc_type).ok();
            engine.write_r8(buf).ok();
            engine.write_r9(len).ok();
            handle_get_locale_info_ex(&mut HandlerContext::new(engine, test_environment(), state))
                .expect("GetLocaleInfoEx")
                .return_value
        };

        // Size probe for "en-US" (5 chars + NUL).
        assert_eq!(call(&mut engine, &mut state, LOCALE_SNAME, 0, 0), 6);

        // Short buffer returns 0 and sets ERROR_INSUFFICIENT_BUFFER (122).
        state.process.last_error = 0;
        assert_eq!(call(&mut engine, &mut state, LOCALE_SNAME, BUF, 4), 0);
        assert_eq!(state.process.last_error, 122);

        // Full string write returns WCHAR count including NUL.
        assert_eq!(call(&mut engine, &mut state, LOCALE_SNAME, BUF, 16), 6);
        let mut raw = [0_u8; 12];
        engine.mem_read(BUF, &mut raw).expect("read locale string");
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        assert_eq!(
            units,
            vec![
                b'e' as u16,
                b'n' as u16,
                b'-' as u16,
                b'U' as u16,
                b'S' as u16,
                0
            ]
        );

        // LOCALE_RETURN_NUMBER writes a DWORD (2 WCHARs).
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                LOCALE_IDEFAULTANSICODEPAGE | LOCALE_RETURN_NUMBER,
                BUF,
                2,
            ),
            2
        );
        let mut cp = [0_u8; 4];
        engine.mem_read(BUF, &mut cp).expect("read codepage");
        assert_eq!(u32::from_le_bytes(cp), 1252);
    }

    /// `GetEnvironmentStringsW` reflects a variable set after startup: the
    /// CRT rebuilds `_environ` from it after every `_putenv`.
    #[test]
    fn get_environment_strings_w_sees_later_sets() {
        let mut engine = test_engine();
        let mut state = crate::test_support::test_state_with_bump_heap();
        state
            .process
            .environment
            .push(("QT_STYLE_OVERRIDE".to_owned(), "Fusion".to_owned()));
        let block = handle_get_environment_strings_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetEnvironmentStringsW")
        .return_value;
        assert_ne!(block, 0);
        let mut bytes = vec![0_u8; 4096];
        engine.mem_read(block, &mut bytes).expect("read the block");
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let text = String::from_utf16_lossy(&units);
        assert!(text.contains("QT_STYLE_OVERRIDE=Fusion\0"), "{text:?}");
    }
}
