use super::{
    Context, ERROR_INVALID_PARAMETER, FIXED_PERFORMANCE_FREQUENCY, FLS_OUT_OF_INDEXES, FlsSlot,
    GUEST_OS_BUILD, GUEST_OS_MAJOR, GUEST_OS_MINOR, GUEST_OS_PLATFORM_NT, HandlerContext,
    LANG_EN_US, OnceLock, PF_3DNOW_INSTRUCTIONS_AVAILABLE, PF_COMPARE_EXCHANGE_DOUBLE,
    PF_COMPARE_EXCHANGE128, PF_FLOATING_POINT_PRECISION_ERRATA, PF_MMX_INSTRUCTIONS_AVAILABLE,
    PF_NX_ENABLED, PF_RDTSC_INSTRUCTION_AVAILABLE, PF_SSE3_INSTRUCTIONS_AVAILABLE,
    PF_XMMI_INSTRUCTIONS_AVAILABLE, PF_XMMI64_INSTRUCTIONS_AVAILABLE, Result, TIME_ZONE_ID_INVALID,
    TIME_ZONE_ID_UNKNOWN, WinApiHandlerResult, WinApiState, checked_address, low_u32,
    read_guest_ansi_lossy, read_guest_utf16_lossy, ret_bool_true, ret_u64, write_capped_string_a,
    write_capped_string_w, write_guest_u16, write_guest_u32, write_guest_u64,
};
use crate::user32::lang::ui_language;
use crate::user32::low_i32;

pub use identity::*;
pub use profile::*;
pub use time::*;

mod identity;
mod profile;
mod time;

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
pub(crate) fn publish_fls_slot(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    index: u32,
    value: u64,
) {
    let table = state.heap_state.guest_fls_table_va;
    if table == 0 || index >= 256 {
        return;
    }
    let slot_va = table.saturating_add(u64::from(index).saturating_mul(8));
    drop(engine.mem_write(slot_va, &value.to_le_bytes()));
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

        state.heap_state.fls_slots.push(FlsSlot { index, value: 0 });
        publish_fls_slot(engine, state, index, 0);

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
    publish_fls_slot(engine, state, index, 0);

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

    if let Some(slot) = state
        .heap_state
        .fls_slots
        .iter_mut()
        .find(|slot| slot.index == index)
    {
        slot.value = value;
    } else {
        state.heap_state.fls_slots.push(FlsSlot { index, value });
    }
    publish_fls_slot(engine, state, index, value);

    ctx.finish(1)
}
/// Handles `KERNEL32.dll!FlsGetValue`.
pub fn handle_fls_get_value(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let index_raw = engine
        .read_rcx()
        .context("failed to read RCX for FlsGetValue")?;

    let index = u32::try_from(index_raw).context("FlsGetValue index does not fit u32")?;

    let return_value = state
        .heap_state
        .fls_slots
        .iter()
        .find(|slot| slot.index == index)
        .map_or(0, |slot| slot.value);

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
/// Handles `KERNEL32.dll!GetEnvironmentStringsW`.
pub fn handle_get_environment_strings_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let environment_strings_w_ptr = ctx.environment.environment_strings_w_ptr;
    ctx.finish(environment_strings_w_ptr)
}
/// Handles `KERNEL32.dll!FreeEnvironmentStringsW`.
pub fn handle_free_environment_strings_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _environment_block = engine
        .read_rcx()
        .context("failed to read RCX for FreeEnvironmentStringsW")?;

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
    // Advertise the common x64 feature set as present; unknown → FALSE.
    let present = matches!(
        feature,
        PF_FLOATING_POINT_PRECISION_ERRATA
            | PF_COMPARE_EXCHANGE_DOUBLE
            | PF_MMX_INSTRUCTIONS_AVAILABLE
            | PF_XMMI_INSTRUCTIONS_AVAILABLE
            | PF_3DNOW_INSTRUCTIONS_AVAILABLE
            | PF_XMMI64_INSTRUCTIONS_AVAILABLE
            | PF_SSE3_INSTRUCTIONS_AVAILABLE
            | PF_NX_ENABLED
            | PF_RDTSC_INSTRUCTION_AVAILABLE
            | PF_COMPARE_EXCHANGE128
    );
    ret_u64(engine, u64::from(present), "IsProcessorFeaturePresent")
}
pub fn handle_get_large_page_minimum(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    ret_u64(engine, 0, "GetLargePageMinimum")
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
pub(crate) fn handle_raise_exception(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    crate::seh::dispatch_exception(engine, state)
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
/// Handles `KERNEL32.dll!CancelIo` — no overlapped I/O is in flight.
pub fn handle_cancel_io(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    ctx.finish(1)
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

/// Handles `KERNEL32.dll!GetLocaleInfoW` — the UTF-16 spelling of
/// [`handle_get_locale_info_a`], answering the same two `LCType` queries.
pub fn handle_get_locale_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _locale = engine.read_rcx()?; // LCID: 0 = user default
    let lc_type_raw = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let buffer_len = low_u32(engine.read_r9()?, "GetLocaleInfoW buffer size")?;

    let lc_type = lc_type_raw & 0xFFFF;
    const LOCALE_SISO639LANGNAME: u64 = 0x0059;
    const LOCALE_SISO3166CTRYNAME: u64 = 0x005A;
    let answer: &str = match lc_type {
        LOCALE_SISO639LANGNAME => "en",
        LOCALE_SISO3166CTRYNAME => "US",
        _ => "",
    };
    if buffer_va == 0 {
        // The size probe form: report the required length in WCHARs, NUL included.
        return ctx
            .finish(u64::try_from(answer.encode_utf16().count().saturating_add(1)).unwrap_or(0));
    }
    let copied = crate::guest_string::write_utf16_c_string(
        engine,
        buffer_va,
        usize::try_from(buffer_len).unwrap_or(0),
        answer,
    )
    .context("failed to write GetLocaleInfoW buffer")?;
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
