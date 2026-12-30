//! Small `kernel32` queries and hints with no model behind them in WIE:
//! accounting counters, power requests, package identity, snapshots.
//!
//! Chromium imports every one of these statically, and an import nobody
//! implements ends the session when it is called. Each answers what WIE can
//! state truthfully, or fails with the error Windows documents.

use super::{
    Context, ERROR_INVALID_PARAMETER, HandlerContext, Result, WinApiHandlerResult, low_u32,
    write_guest_u32,
};
use crate::guest_memory::{read_u16, read_u32, read_u64, write_u16, write_u64};
use crate::kernel32::{ERROR_INSUFFICIENT_BUFFER, ERROR_PATH_NOT_FOUND};

/// `INVALID_HANDLE_VALUE`.
const INVALID_HANDLE: u64 = u64::MAX;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;

/// Fail a `BOOL` call with `error`.
fn fail(ctx: &mut HandlerContext<'_>, error: u32) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(error);
    ctx.finish(0)
}

/// `BOOL K32QueryWorkingSetEx(HANDLE, PVOID pv, DWORD cb)`: for each
/// `PSAPI_WORKING_SET_EX_INFORMATION`, whether its page is resident. Committed
/// guest pages always are.
pub fn handle_k32_query_working_set_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `VirtualAddress` @0, `VirtualAttributes` @8.
    const ENTRY: u64 = 16;
    const MEM_COMMIT: u32 = 0x1000;
    let entries_va = ctx.engine.read_rdx()?;
    let count = u64::from(low_u32(ctx.engine.read_r8()?, "QueryWorkingSetEx size")?) / ENTRY;
    if entries_va == 0 || count == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    for index in 0..count {
        let entry = entries_va.wrapping_add(index * ENTRY);
        let address = read_u64(ctx.engine, entry)?;
        let page = ctx.engine.virtual_query(address);
        let attributes = if page.state == MEM_COMMIT {
            // Valid @bit 0, Win32Protection @bits 4..15.
            1 | (u64::from(page.protect & 0x7FF) << 4)
        } else {
            0
        };
        write_u64(ctx.engine, entry.wrapping_add(8), attributes)?;
    }
    ctx.finish(1)
}

/// `BOOL GetProcessIoCounters(HANDLE, PIO_COUNTERS)`: WIE counts no I/O.
pub fn handle_get_process_io_counters(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let counters_va = ctx.engine.read_rdx()?;
    if counters_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    ctx.engine
        .mem_write(counters_va, &[0_u8; 48])
        .context("failed to write IO_COUNTERS")?;
    ctx.finish(1)
}

/// `QueryProcessCycleTime` / `QueryThreadCycleTime`: a counter that only grows,
/// which is all the unit allows a caller to rely on.
pub fn handle_query_cycle_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let cycles_va = ctx.engine.read_rdx()?;
    if cycles_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
    let cycles = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
    write_u64(ctx.engine, cycles_va, cycles)?;
    ctx.finish(1)
}

/// `BOOL GetThreadPriorityBoost(HANDLE, PBOOL pDisable)`: never disabled.
/// `BOOL GetThreadIOPendingFlag(HANDLE, PBOOL pPending)`: a transfer never
/// needs the thread that started it.
pub fn handle_get_thread_flag(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let disabled_va = ctx.engine.read_rdx()?;
    if disabled_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    write_guest_u32(ctx.engine, disabled_va, 0)?;
    ctx.finish(1)
}

/// `BOOL GetThreadGroupAffinity(HANDLE, PGROUP_AFFINITY)`: group 0, every
/// processor `GetSystemInfo` reports.
pub fn handle_get_thread_group_affinity(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let affinity_va = ctx.engine.read_rdx()?;
    if affinity_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    // Mask @0, Group @8, Reserved @10.
    write_u64(ctx.engine, affinity_va, super::topology::processor_mask())?;
    write_u64(ctx.engine, affinity_va.wrapping_add(8), 0)?;
    ctx.finish(1)
}

/// `BOOL GetProcessGroupAffinity(HANDLE, PUSHORT GroupCount, PUSHORT GroupArray)`:
/// every process runs in group 0.
pub fn handle_get_process_group_affinity(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = ctx.engine.read_rdx()?;
    let groups_va = ctx.engine.read_r8()?;
    if count_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let capacity = read_u16(ctx.engine, count_va)?;
    write_u16(ctx.engine, count_va, 1)?;
    if capacity == 0 || groups_va == 0 {
        return fail(ctx, ERROR_INSUFFICIENT_BUFFER);
    }
    write_u16(ctx.engine, groups_va, 0)?;
    ctx.finish(1)
}

/// `BOOL SetThreadGroupAffinity(HANDLE, const GROUP_AFFINITY *, PGROUP_AFFINITY
/// Previous)`: accepted; macOS decides where a thread runs.
pub fn handle_set_thread_group_affinity(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let previous_va = ctx.engine.read_r8()?;
    if previous_va != 0 {
        write_u64(ctx.engine, previous_va, super::topology::processor_mask())?;
        write_u64(ctx.engine, previous_va.wrapping_add(8), 0)?;
    }
    ctx.finish(1)
}

/// `VOID GetCurrentProcessorNumberEx(PPROCESSOR_NUMBER)`: processor 0 of
/// group 0, a `WORD` and two `BYTE`s.
pub fn handle_get_current_processor_number_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let number_va = ctx.engine.read_rcx()?;
    write_guest_u32(ctx.engine, number_va, 0)?;
    ctx.finish(0)
}

/// `GetThreadIdealProcessorEx(HANDLE, PPROCESSOR_NUMBER)` and
/// `SetThreadIdealProcessorEx(HANDLE, PPROCESSOR_NUMBER, PPROCESSOR_NUMBER
/// Previous)`: processor 0, before and after.
pub fn handle_thread_ideal_processor_ex(
    ctx: &mut HandlerContext<'_>,
    number_va: u64,
) -> Result<WinApiHandlerResult> {
    if number_va != 0 {
        write_guest_u32(ctx.engine, number_va, 0)?;
    }
    ctx.finish(1)
}

/// `BOOL GetNumaHighestNodeNumber(PULONG)`: node 0 is the only one.
pub fn handle_get_numa_highest_node_number(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let node_va = ctx.engine.read_rcx()?;
    if node_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    write_guest_u32(ctx.engine, node_va, 0)?;
    ctx.finish(1)
}

/// `BOOL GetNumaProcessorNodeEx(PPROCESSOR_NUMBER, PUSHORT NodeNumber)`.
pub fn handle_get_numa_processor_node_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let node_va = ctx.engine.read_rdx()?;
    if node_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    write_u16(ctx.engine, node_va, 0)?;
    ctx.finish(1)
}

/// `HANDLE CreateMemoryResourceNotification(MEMORY_RESOURCE_NOTIFICATION_TYPE)`:
/// an object that is never signalled, because macOS compresses and swaps
/// instead of telling a process that memory is low.
pub fn handle_create_memory_resource_notification(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (handle, _event) = ctx.state.kernel.sync.register_event(true, false);
    ctx.finish(handle)
}

/// `VOID RaiseFailFastException(PEXCEPTION_RECORD, PCONTEXT, DWORD)`: ends the
/// process with the exception's code, past every handler.
pub fn handle_raise_fail_fast_exception(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const STATUS_FAIL_FAST_EXCEPTION: u32 = 0xC000_0602;
    let record_va = ctx.engine.read_rcx()?;
    let code = if record_va == 0 {
        STATUS_FAIL_FAST_EXCEPTION
    } else {
        read_u32(ctx.engine, record_va)?
    };
    tracing::error!(
        code = format_args!("{code:#x}"),
        "RaiseFailFastException: the process exits with its code"
    );
    Err(anyhow::Error::from(
        crate::WinApiControlSignal::UnhandledException { code },
    ))
}

/// `HRESULT WerRegisterRuntimeExceptionModule(PCWSTR, PVOID)`: noted by nobody,
/// since WIE has no error reporting to load the module into.
pub fn handle_wer_hint(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `HRESULT WerGetFlags(HANDLE hProcess, PDWORD pdwFlags)`: WIE has no Windows
/// Error Reporting flags set.
pub fn handle_wer_get_flags(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags_out = ctx.engine.read_rdx()?;
    if flags_out != 0 {
        crate::guest_memory::write_u32(ctx.engine, flags_out, 0)?;
    }
    ctx.finish(0)
}

/// Requests Windows is free to ignore, which WIE does: `SetThreadPriorityBoost`,
/// `SetProcessInformation` (throttling and memory priority), `PowerSetRequest`,
/// `PowerClearRequest`.
pub fn handle_accepted_hint(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `HANDLE PowerCreateRequest(PREASON_CONTEXT)`: a real handle, so the guest's
/// `CloseHandle` works. The request itself has no effect.
pub fn handle_power_create_request(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (handle, _event) = ctx.state.kernel.sync.register_event(true, false);
    ctx.finish(handle)
}

/// `BOOL SetFileCompletionNotificationModes(HANDLE, UCHAR)`: WIE always queues
/// the completion packet, so skipping it cannot be promised. Callers fall back
/// to waiting for the packet. Leaving the file handle unsignalled, the other
/// mode, is what it does anyway. No overlapped call on a request queue of
/// `httpapi` succeeds without a wait, so there is no packet to skip there.
pub fn handle_set_file_completion_notification_modes(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const FILE_SKIP_COMPLETION_PORT_ON_SUCCESS: u64 = 1;
    let handle = ctx.engine.read_rcx()?;
    if ctx.engine.read_rdx()? & FILE_SKIP_COMPLETION_PORT_ON_SUCCESS != 0
        && !ctx.state.httpapi().is_queue(handle)
    {
        return fail(ctx, ERROR_NOT_SUPPORTED);
    }
    ctx.finish(1)
}

/// `GetNamedPipeClientProcessId` / `GetNamedPipeServerProcessId`: the pipe
/// namespace does not record its processes.
pub fn handle_get_named_pipe_process_id(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    fail(ctx, ERROR_NOT_SUPPORTED)
}

/// `LONG GetPackagesByPackageFamily(PCWSTR, UINT32 *count, PWSTR *, UINT32
/// *bufferLength, WCHAR *)`: no package is installed.
pub fn handle_get_packages_by_package_family(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = ctx.engine.read_rdx()?;
    let length_va = ctx.engine.read_r9()?;
    if count_va == 0 || length_va == 0 {
        return ctx.finish(u64::from(ERROR_INVALID_PARAMETER));
    }
    write_guest_u32(ctx.engine, count_va, 0)?;
    write_guest_u32(ctx.engine, length_va, 0)?;
    ctx.finish(0)
}

/// `BOOLEAN CreateSymbolicLinkW(...)`: what an account without the privilege or
/// Developer Mode gets, which every caller has to handle.
pub fn handle_create_symbolic_link_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    fail(ctx, ERROR_PRIVILEGE_NOT_HELD)
}

/// `BOOL CompareObjectHandles(HANDLE, HANDLE)`: whether two handles name one
/// kernel object. A duplicate shares the object, not the value.
pub fn handle_compare_object_handles(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    use crate::KernelObject as Object;
    use std::sync::Arc;
    let first = ctx.engine.read_rcx()?;
    let second = ctx.engine.read_rdx()?;
    let sync = &ctx.state.kernel.sync;
    let same = first == second
        || match (sync.object(first), sync.object(second)) {
            (Some(Object::Thread(a)), Some(Object::Thread(b))) => Arc::ptr_eq(a, b),
            (Some(Object::Event(a)), Some(Object::Event(b))) => Arc::ptr_eq(a, b),
            (Some(Object::Semaphore(a)), Some(Object::Semaphore(b))) => Arc::ptr_eq(a, b),
            (Some(Object::Process(a)), Some(Object::Process(b))) => Arc::ptr_eq(a, b),
            _ => false,
        };
    ctx.finish(u64::from(same))
}

/// `BOOL GetVolumePathNameW(LPCWSTR file, LPWSTR out, DWORD cch)`: the root of
/// the drive the path is on.
pub fn handle_get_volume_path_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let path_va = ctx.engine.read_rcx()?;
    let out_va = ctx.engine.read_rdx()?;
    let capacity = low_u32(ctx.engine.read_r8()?, "GetVolumePathNameW size")?;
    if path_va == 0 || out_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let path = crate::guest_string::read_utf16_lossy(ctx.engine, path_va, 32_768)?;
    let full = crate::kernel32::resolve_full_windows_path(&ctx.state.file_io.cwd_utf8(), &path);
    let drive = full.strip_prefix(r"\\?\").unwrap_or(&full);
    let root = format!("{}:\\", drive.chars().next().unwrap_or('C'));
    write_name(ctx, out_va, capacity, &root, ERROR_FILENAME_TOO_LONG)
}
const ERROR_FILENAME_TOO_LONG: u32 = 206;
const ERROR_MORE_DATA: u32 = 234;

/// `BOOL GetVolumeNameForVolumeMountPointW(LPCWSTR root, LPWSTR out, DWORD cch)`.
pub fn handle_get_volume_name_for_volume_mount_point_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let root_va = ctx.engine.read_rcx()?;
    let out_va = ctx.engine.read_rdx()?;
    let capacity = low_u32(
        ctx.engine.read_r8()?,
        "GetVolumeNameForVolumeMountPointW size",
    )?;
    if root_va == 0 || out_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let root = crate::guest_string::read_utf16_lossy(ctx.engine, root_va, 32_768)?;
    let name = volume_name(root.chars().next().map(|drive| drive.to_ascii_uppercase()));
    write_name(ctx, out_va, capacity, &name, ERROR_FILENAME_TOO_LONG)
}

/// `\\?\Volume{guid}\`, the name of the volume on `drive`.
fn volume_name(drive: Option<char>) -> String {
    let guid = crate::kernel32::file_io::path::volume_guid_for_drive(drive);
    format!(r"\\?\Volume{{{guid}}}\")
}

/// `BOOL GetVolumePathNamesForVolumeNameW(LPCWSTR volume, LPWCH out, DWORD cch,
/// PDWORD len)`: the drive roots `volume` is mounted at, as a list that an empty
/// string ends.
pub fn handle_get_volume_path_names_for_volume_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let volume_va = ctx.engine.read_rcx()?;
    let out_va = ctx.engine.read_rdx()?;
    let capacity = ctx.engine.read_r8()? & 0xffff_ffff;
    let length_va = ctx.engine.read_r9()?;
    if volume_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let volume = crate::guest_string::read_utf16_lossy(ctx.engine, volume_va, 64)?;
    let Some(drive) = ('A'..='Z').find(|&drive| volume_name(Some(drive)) == volume) else {
        return fail(ctx, ERROR_PATH_NOT_FOUND);
    };
    let list: Vec<u16> = format!("{drive}:\\\0\0").encode_utf16().collect();
    let length = u32::try_from(list.len())?;
    if length_va != 0 {
        ctx.engine.mem_write(length_va, &length.to_le_bytes())?;
    }
    if out_va == 0 || capacity < u64::from(length) {
        return fail(ctx, ERROR_MORE_DATA);
    }
    ctx.engine
        .mem_write(out_va, &crate::guest_string::utf16_units_to_le(&list))?;
    ctx.finish(1)
}

/// `GetSystemTimes(lpIdleTime, lpKernelTime, lpUserTime)`: the time since the
/// start, all of it idle.
///
/// shortcut: the processor is never busy. .NET's thread pool reads this to stop
/// adding threads at full load; measure the host when a guest shows the number.
pub fn handle_get_system_times(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let idle_va = ctx.engine.read_rcx()?;
    let kernel_va = ctx.engine.read_rdx()?;
    let user_va = ctx.engine.read_r8()?;
    let uptime = crate::kernel32::clock::tick_count_64().saturating_mul(10_000);
    // Kernel time includes idle time.
    for (va, time) in [(idle_va, uptime), (kernel_va, uptime), (user_va, 0)] {
        if va != 0 {
            write_u64(ctx.engine, va, time)?;
        }
    }
    ctx.finish(1)
}

/// `GetProcessWorkingSetSizeEx(hProcess, lpMin, lpMax, lpFlags)`: the limits
/// Windows starts a process with, which are not enforced.
pub fn handle_get_process_working_set_size(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const PAGE: u64 = 0x1000;
    let minimum_va = ctx.engine.read_rdx()?;
    let maximum_va = ctx.engine.read_r8()?;
    let flags_va = ctx.engine.read_r9()?;
    write_u64(ctx.engine, minimum_va, 50 * PAGE)?;
    write_u64(ctx.engine, maximum_va, 345 * PAGE)?;
    if flags_va != 0 {
        write_guest_u32(ctx.engine, flags_va, 0)?;
    }
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!GetProcessWorkingSetSize`: the `Ex` form without flags,
/// whose register holds nothing.
pub fn handle_get_process_working_set_size_plain(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.engine.write_r9(0)?;
    handle_get_process_working_set_size(ctx)
}

/// `BOOL GetNumaNodeProcessorMaskEx(USHORT Node, PGROUP_AFFINITY)`: node 0 has
/// every processor, and there is no other.
pub fn handle_get_numa_node_processor_mask_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    if ctx.engine.read_rcx()? & 0xffff != 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    handle_get_thread_group_affinity(ctx)
}

/// Handles `KERNEL32.dll!SetSystemTime`: only an administrator sets the clock.
pub fn handle_set_system_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `ERROR_PRIVILEGE_NOT_HELD`
    const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
    fail(ctx, ERROR_PRIVILEGE_NOT_HELD)
}

/// `IsValidLocale` and `EnumSystemLocales*`: any locale will do, and there is
/// none to name beyond the user's own.
pub fn handle_accepted_locale(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `int LCIDToLocaleName(LCID, LPWSTR, int cch, DWORD)`: the one user locale and
/// the invariant one. A zero `cch` asks for the length.
pub fn handle_lcid_to_locale_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let lcid = low_u32(ctx.engine.read_rcx()?, "LCIDToLocaleName lcid")?;
    let out_va = ctx.engine.read_rdx()?;
    let capacity = low_u32(ctx.engine.read_r8()?, "LCIDToLocaleName size")?;
    let name = match lcid {
        // en-US, LOCALE_USER_DEFAULT, LOCALE_SYSTEM_DEFAULT, "neutral".
        0x0409 | 0x0400 | 0x0800 | 0 => "en-US",
        0x007F => "",
        _ => return fail(ctx, ERROR_INVALID_PARAMETER),
    };
    let units = u64::try_from(name.len() + 1).context("locale name length")?;
    if capacity == 0 {
        return ctx.finish(units);
    }
    let result = write_name(ctx, out_va, capacity, name, ERROR_INSUFFICIENT_BUFFER)?;
    Ok(WinApiHandlerResult {
        return_value: if result.return_value == 0 { 0 } else { units },
        ..result
    })
}

/// `GEOID GetUserGeoID(GEOCLASS)`: the United States, matching the user locale.
pub fn handle_get_user_geo_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(244)
}

/// `int GetGeoInfoW(GEOID, GEOTYPE, LPWSTR, int cch, LANGID)`: the country codes
/// of [`handle_get_user_geo_id`]'s one country.
pub fn handle_get_geo_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name = match low_u32(ctx.engine.read_rdx()?, "GetGeoInfoW type")? {
        4 => "US",  // GEO_ISO2
        5 => "USA", // GEO_ISO3
        8 => "United States",
        _ => return fail(ctx, ERROR_INVALID_PARAMETER),
    };
    let out_va = ctx.engine.read_r8()?;
    let capacity = low_u32(ctx.engine.read_r9()?, "GetGeoInfoW size")?;
    let units = u64::try_from(name.len() + 1).context("geo name length")?;
    if capacity == 0 {
        return ctx.finish(units);
    }
    let result = write_name(ctx, out_va, capacity, name, ERROR_INSUFFICIENT_BUFFER)?;
    Ok(WinApiHandlerResult {
        return_value: if result.return_value == 0 { 0 } else { units },
        ..result
    })
}

/// Return TRUE with `name` in a buffer of `capacity` UTF-16 units, or fail with
/// `too_small`.
fn write_name(
    ctx: &mut HandlerContext<'_>,
    out_va: u64,
    capacity: u32,
    name: &str,
    too_small: u32,
) -> Result<WinApiHandlerResult> {
    let units: Vec<u16> = name.encode_utf16().chain([0]).collect();
    if out_va == 0 || usize::try_from(capacity).unwrap_or(0) < units.len() {
        return fail(ctx, too_small);
    }
    ctx.engine
        .mem_write(out_va, &crate::guest_string::utf16_units_to_le(&units))
        .context("failed to write a name")?;
    ctx.finish(1)
}

/// `HRESULT RegisterApplicationRestart(PCWSTR, DWORD)`: `S_OK`; WIE never
/// restarts an application, which Windows does not promise either.
pub fn handle_register_application_restart(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `LONG GetPackagePathByFullName(PCWSTR, UINT32 *length, PWSTR)`.
pub fn handle_get_package_path_by_full_name(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const ERROR_NOT_FOUND: u64 = 1168;
    let length_va = ctx.engine.read_rdx()?;
    if length_va != 0 {
        write_guest_u32(ctx.engine, length_va, 0)?;
    }
    ctx.finish(ERROR_NOT_FOUND)
}

/// `HANDLE ReOpenFile(...)`: not modelled.
pub fn handle_reopen_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NOT_SUPPORTED);
    ctx.finish(INVALID_HANDLE)
}
