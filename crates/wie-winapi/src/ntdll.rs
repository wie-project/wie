//! Handles `ntdll.dll` — the Nt*/Rtl* surface used by modern toolchains
//! (string dispatch). Stateless: handlers forward to the kernel32
//! implementations where the semantics match. The Nt* layer maps the NTSTATUS
//! ABI onto kernel32 handler semantics (handle teardown, virtual memory,
//! sleep, clocks); the Rtl* layer is mostly thin forwards plus guest-memory
//! primitives.
//!
//! Documented gaps (fail gracefully as `Ok(None)` / `is_export == false`):
//! `NtCreateProcess` / `NtCreateUserProcess` (kernel process creation is a
//! non-goal) and `api-ms-win-core-*` sets (not CRT families, do not route
//! here).

use anyhow::{Context, Result};

use crate::guest_memory::{
    read_u64, write_u16 as write_guest_u16, write_u32 as write_guest_u32,
    write_u64 as write_guest_u64,
};
use crate::kernel32::{
    INVALID_HANDLE_VALUE, find_open_file, handle_delete_critical_section,
    handle_enter_critical_section, handle_heap_alloc, handle_heap_free, handle_heap_realloc,
    handle_initialize_condition_variable, handle_initialize_critical_section,
    handle_leave_critical_section, handle_rtl_capture_context, handle_rtl_unwind_ex, handle_sleep,
    handle_sleep_condition_variable_cs, handle_sleep_condition_variable_srw,
    handle_wake_all_condition_variable, handle_wake_condition_variable, is_open_file_handle,
    persist_open_file_to_host, read_wide_string_from_cpu, sync_open_bytes_to_virtual,
};
use crate::win64_args::arg;
use crate::{HandlerContext, KernelHandle, WinApiHandlerResult};

const STATUS_SUCCESS: u64 = 0;
const STATUS_TIMEOUT: u64 = 0x0000_0102;
const STATUS_UNSUCCESSFUL: u64 = 0xC000_0001;
const STATUS_NOT_IMPLEMENTED: u64 = 0xC000_0002;
const STATUS_INVALID_HANDLE: u64 = 0xC000_0008;
const STATUS_INVALID_INFO_CLASS: u64 = 0xC000_0003;
const STATUS_INFO_LENGTH_MISMATCH: u64 = 0xC000_0004;
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
/// `STATUS_INVALID_SYSTEM_SERVICE` — a `syscall` whose SSN names no export.
///
/// Public because the session answers an out-of-range SSN with it, from the
/// CPU layer rather than from a handler.
pub const STATUS_INVALID_SYSTEM_SERVICE: u64 = 0xC000_001C;
const STATUS_NO_MEMORY: u64 = 0xC000_0017;
/// `STATUS_BUFFER_TOO_SMALL` — an out buffer the caller under-sized.
const STATUS_BUFFER_TOO_SMALL: u64 = 0xC000_0023;
const STATUS_OBJECT_NAME_NOT_FOUND: u64 = 0xC000_0034;
const STATUS_OBJECT_PATH_NOT_FOUND: u64 = 0xC000_003A;
/// `STATUS_RESOURCE_DATA_NOT_FOUND` — the module has no resource directory (or
/// none holding the requested level).
const STATUS_RESOURCE_DATA_NOT_FOUND: u64 = 0xC000_0089;
/// `STATUS_VARIABLE_NOT_FOUND` — the environment block carries no such name.
const STATUS_VARIABLE_NOT_FOUND: u64 = 0xC000_0100;
/// `STATUS_DLL_NOT_FOUND` — no module of that name is loaded.
const STATUS_DLL_NOT_FOUND: u64 = 0xC000_0135;
/// Wine's private `MEMORY_INFORMATION_CLASS` asking for a module's Unix-call
/// table (`MemoryWineUnixFuncs`, after the real classes end at 14).
const MEMORY_WINE_UNIX_FUNCS: u64 = 1000;
/// `sizeof(unixlib_handle_t)` — the buffer `MemoryWineUnixFuncs` writes.
const UNIXLIB_HANDLE_SIZE: u64 = 8;
/// Mirrors `kernel32::FIXED_PERFORMANCE_FREQUENCY` — the 10 MHz QPC base.
const QPC_FREQUENCY: u64 = 10_000_000;
/// `NORMAL_PRIORITY_CLASS` base priority in `PROCESS_BASIC_INFORMATION`.
const BASE_PRIORITY_NORMAL: u32 = 8;
/// 10 000 × 100 ns per millisecond (`NtDelayExecution` conversion).
const HUNDRED_NS_PER_MS: u64 = 10_000;
const PAGE_SIZE: u32 = 0x1000;
const ALLOCATION_GRANULARITY: u32 = 0x1_0000;
const MIN_USER_MODE_ADDRESS: u64 = 0x1_0000;
const MAX_USER_MODE_ADDRESS: u64 = 0x0000_7fff_ffff_ffff;
/// Byte width of `PROCESS_BASIC_INFORMATION` (x64).
const PBI_SIZE: u64 = 48;
/// `PROCESSINFOCLASS::ProcessHandleTable` (Windows 8.1+).
const PROCESS_HANDLE_TABLE: u64 = 58;
/// Byte width of `SYSTEM_BASIC_INFORMATION` (x64).
const SBI_SIZE: u64 = 56;
/// `SectionBasicInformation` — the one `SECTION_INFORMATION_CLASS` WIE fills.
const SECTION_BASIC_INFORMATION_CLASS: u64 = 0;
/// Byte width of `SECTION_BASIC_INFORMATION` (x64).
const SECTION_BASIC_SIZE: usize = 24;
/// `SEC_COMMIT` — the section's pages are committed (pagefile-backed).
const SEC_COMMIT: u32 = 0x0800_0000;
/// `SEC_FILE` — the section is backed by a file rather than the pagefile.
const SEC_FILE: u32 = 0x0080_0000;

/// Every `ntdll.dll` export this module dispatches. Census oracle for
/// `is_export`; must stay in sync with the match arms in [`dispatch_ntdll`]
/// (enforced by `every_reported_export_dispatches`).
///
/// `pub(crate)` so the cross-registry census guard (`dispatch_table`'s
/// `census_tests`) and the ntdll oracle test consume THIS list rather than
/// keeping a hand-copied twin that silently drifts.
///
/// The spellings are Windows' — `NtAllocateVirtualMemory`, not
/// `ntallocatevirtualmemory` — because this list is also what the synthetic
/// `ntdll.dll` image publishes in its export directory, and a guest walks that
/// directory with a `strcmp` binary search (`kernel32::module`). Lookups stay
/// case-insensitive ([`is_export`], [`dispatch_ntdll`]); only the image needs
/// the real spelling.
pub(crate) const NTDL_EXPORTS: &[&str] = &[
    "CallNtPowerInformation",
    "LdrAddRefDll",
    "LdrFindResourceDirectory_U",
    "LdrGetDllHandle",
    "__wine_dbg_get_channel_flags",
    "__wine_dbg_header",
    "__wine_dbg_output",
    "__wine_dbg_strdup",
    "_setjmp",
    "_setjmpex",
    "_vsnprintf",
    "longjmp",
    "NtAllocateVirtualMemory",
    "NtCancelIoFileEx",
    "NtClose",
    "NtCreateKey",
    "NtDeleteKey",
    "NtDelayExecution",
    "NtDeviceIoControlFile",
    "NtFreeVirtualMemory",
    "NtFsControlFile",
    "NtOpenKey",
    "NtPowerInformation",
    "NtProtectVirtualMemory",
    "NtQueryDirectoryFile",
    "NtQueryInformationFile",
    "NtQueryInformationProcess",
    "NtQueryInformationThread",
    "NtQueryObject",
    "NtQueryPerformanceCounter",
    "NtQuerySection",
    "NtQuerySystemInformation",
    "NtQuerySystemTime",
    "NtQueryVolumeInformationFile",
    "NtQueryVirtualMemory",
    "NtReadFile",
    "NtSetInformationFile",
    "NtTerminateProcess",
    "NtWriteFile",
    "PowerDeterminePlatformRoleEx",
    "RtlAllocateHeap",
    "RtlAreBitsClear",
    "RtlAreBitsSet",
    "RtlCaptureContext",
    "RtlCloseHandle",
    "RtlCompareMemory",
    "RtlComputeCrc32",
    "RtlCopyMemory",
    "RtlCreateEnvironment",
    "RtlCreateUnicodeStringFromAsciiz",
    "RtlDeleteCriticalSection",
    "RtlDestroyEnvironment",
    "RtlDosPathNameToNtPathName_U",
    "RtlEnterCriticalSection",
    "RtlExpandEnvironmentStrings_U",
    "RtlFindExportedRoutineByName",
    "RtlFreeUnicodeString",
    "RtlFreeHeap",
    "RtlGetCurrentPeb",
    "RtlGetCurrentThread",
    "RtlGetVersion",
    "RtlGUIDFromString",
    "RtlImageDirectoryEntryToData",
    "RtlImageNtHeader",
    "RtlImageRvaToSection",
    "RtlImageRvaToVa",
    "RtlInitializeBitmap",
    "RtlInitializeCriticalSection",
    "RtlInitializeConditionVariable",
    "RtlInitUnicodeString",
    "RtlIpv6AddressToStringExW",
    "RtlIpv6StringToAddressW",
    "RtlIsCurrentProcess",
    "RtlIsCriticalSectionLockedByThread",
    "RtlIsTextUnicode",
    "RtlLeaveCriticalSection",
    "RtlLookupFunctionEntry",
    "RtlMoveMemory",
    "RtlNtStatusToDosError",
    "RtlPcToFileHeader",
    "RtlQueryEnvironmentVariable_U",
    "RtlRandom",
    "RtlReAllocateHeap",
    "RtlSetBits",
    "RtlSetEnvironmentVariable",
    "RtlSleepConditionVariableCS",
    "RtlSleepConditionVariableSRW",
    "RtlTimeToSecondsSince1970",
    "RtlUnicodeToMultiByteN",
    "RtlUnicodeToMultiByteSize",
    "RtlUnwind",
    "RtlUnwindEx",
    "RtlVirtualUnwind2",
    "RtlWaitOnAddress",
    "RtlWakeAddressSingle",
    "RtlWakeAllConditionVariable",
    "RtlWakeConditionVariable",
    "RtlZeroMemory",
    "wine_get_host_version",
];

/// Cold-path string dispatch for `ntdll.dll` exports.
pub fn dispatch_ntdll(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let lowercase_name = name.to_ascii_lowercase();
    match lowercase_name.as_str() {
        "__wine_dbg_get_channel_flags" => Ok(Some(wine::handle_get_channel_flags(ctx)?)),
        "__wine_dbg_header" => Ok(Some(wine::handle_header(ctx)?)),
        "__wine_dbg_output" => Ok(Some(wine::handle_output(ctx)?)),
        "__wine_dbg_strdup" => Ok(Some(wine::handle_strdup(ctx)?)),
        "_vsnprintf" => Ok(Some(wine::handle_vsnprintf(ctx)?)),
        // WIE never unloads a module early, so there is no count to raise.
        "ldraddrefdll" => Ok(Some(ctx.finish(STATUS_SUCCESS)?)),
        "ldrgetdllhandle" => Ok(Some(handle_ldr_get_dll_handle(ctx)?)),
        "ldrfindresourcedirectory_u" => {
            Ok(Some(resource::handle_ldr_find_resource_directory_u(ctx)?))
        }
        "rtlfindexportedroutinebyname" => Ok(Some(handle_rtl_find_exported_routine_by_name(ctx)?)),
        "ntclose" | "rtlclosehandle" => Ok(Some(handle_nt_close(ctx)?)),
        "ntqueryinformationprocess" => Ok(Some(handle_nt_query_information_process(ctx)?)),
        "ntquerysysteminformation" => Ok(Some(handle_nt_query_system_information(ctx)?)),
        "ntdelayexecution" => Ok(Some(handle_nt_delay_execution(ctx)?)),
        "ntqueryperformancecounter" => Ok(Some(handle_nt_query_performance_counter(ctx)?)),
        "ntallocatevirtualmemory" => Ok(Some(handle_nt_allocate_virtual_memory(ctx)?)),
        "ntfreevirtualmemory" => Ok(Some(handle_nt_free_virtual_memory(ctx)?)),
        "ntprotectvirtualmemory" => Ok(Some(handle_nt_protect_virtual_memory(ctx)?)),
        "ntqueryvirtualmemory" => Ok(Some(handle_nt_query_virtual_memory(ctx)?)),
        "ntquerysystemtime" => Ok(Some(handle_nt_query_system_time(ctx)?)),
        "ntterminateprocess" => Ok(Some(handle_nt_terminate_process(ctx)?)),
        "rtlallocateheap" => Ok(Some(handle_rtl_heap_forward(ctx, HeapOp::Alloc)?)),
        "rtlfreeheap" => Ok(Some(handle_rtl_heap_forward(ctx, HeapOp::Free)?)),
        "rtlreallocateheap" => Ok(Some(handle_rtl_heap_forward(ctx, HeapOp::Realloc)?)),
        "rtlmovememory" | "rtlcopymemory" => Ok(Some(handle_rtl_move_memory(ctx)?)),
        "rtlzeromemory" => Ok(Some(handle_rtl_zero_memory(ctx)?)),
        "rtlcomparememory" => Ok(Some(handle_rtl_compare_memory(ctx)?)),
        "rtlinitunicodestring" => Ok(Some(handle_rtl_init_unicode_string(ctx)?)),
        "rtlcreateunicodestringfromasciiz" => {
            Ok(Some(handle_rtl_create_unicode_string_from_asciiz(ctx)?))
        }
        "rtlfreeunicodestring" => Ok(Some(handle_rtl_free_unicode_string(ctx)?)),
        "rtlimagentheader" => Ok(Some(handle_rtl_image_nt_header(ctx)?)),
        "rtlimagedirectoryentrytodata" => Ok(Some(handle_rtl_image_directory_entry_to_data(ctx)?)),
        "rtlimagervatosection" => Ok(Some(handle_rtl_image_rva_to_section(ctx)?)),
        "rtlimagervatova" => Ok(Some(handle_rtl_image_rva_to_va(ctx)?)),
        "rtlinitializecriticalsection" => Ok(Some(handle_initialize_critical_section(ctx)?)),
        // Wine's PE `kernelbase.dll` reaches the condition variables through
        // their `Rtl*` spellings, the same way it reaches critical sections.
        "rtlinitializeconditionvariable" => Ok(Some(handle_initialize_condition_variable(ctx)?)),
        "rtlwakeconditionvariable" => Ok(Some(handle_wake_condition_variable(ctx)?)),
        "rtlwakeallconditionvariable" => Ok(Some(handle_wake_all_condition_variable(ctx)?)),
        "rtlsleepconditionvariablecs" => Ok(Some(handle_sleep_condition_variable_cs(ctx)?)),
        "rtlsleepconditionvariablesrw" => Ok(Some(handle_sleep_condition_variable_srw(ctx)?)),
        "rtlentercriticalsection" => Ok(Some(handle_enter_critical_section(ctx)?)),
        "rtlleavecriticalsection" => Ok(Some(handle_leave_critical_section(ctx)?)),
        "rtldeletecriticalsection" => Ok(Some(handle_delete_critical_section(ctx)?)),
        "rtlgetcurrentpeb" => Ok(Some(handle_rtl_get_current_peb(ctx)?)),
        "rtlgetcurrentthread" => Ok(Some(handle_rtl_get_current_thread(ctx)?)),
        "rtlgetversion" => Ok(Some(handle_rtl_get_version(ctx)?)),
        // Windows exports these from ntdll (CRT teardown imports them there).
        "rtlcapturecontext" => Ok(Some(handle_rtl_capture_context(ctx)?)),
        "rtlunwindex" => Ok(Some(handle_rtl_unwind_ex(ctx)?)),
        // The SEH trio lives in kernel32's own dispatch, which an ntdll import
        // could not reach before; route the name to that one implementation.
        "rtlunwind" => Ok(Some(crate::kernel32::handle_rtl_unwind(ctx)?)),
        "rtllookupfunctionentry" => Ok(Some(crate::kernel32::handle_rtl_lookup_function_entry(
            ctx,
        )?)),
        "rtlpctofileheader" => Ok(Some(crate::kernel32::handle_rtl_pc_to_file_header(ctx)?)),
        "rtlvirtualunwind2" => Ok(Some(nt_io::handle_rtl_virtual_unwind2(ctx)?)),
        // The NT key surface (combase / ole32) — WIE's registry behind an
        // NTSTATUS return.
        "ntcreatekey" => Ok(Some(registry::handle_nt_create_key(ctx)?)),
        "ntopenkey" => Ok(Some(registry::handle_nt_open_key(ctx)?)),
        "ntdeletekey" => Ok(Some(registry::handle_nt_delete_key(ctx)?)),
        "ntpowerinformation" => Ok(Some(power::handle_nt_power_information(ctx)?)),
        // The NT file / thread / object calls: forwarded where a kernel32
        // handler has the same semantics, `STATUS_NOT_IMPLEMENTED` otherwise.
        "ntreadfile" => Ok(Some(nt_io::handle_nt_read_file(ctx)?)),
        "ntwritefile" => Ok(Some(nt_io::handle_nt_write_file(ctx)?)),
        // The two `powrprof` exports `api-ms-win-power-base-l1-1-0.dll`
        // publishes. Chromium delay-loads that set during startup (a platform
        // role, then the power levels), so both have to answer.
        "callntpowerinformation" => Ok(Some(power::handle_call_nt_power_information(ctx)?)),
        "powerdetermineplatformroleex" => {
            Ok(Some(power::handle_power_determine_platform_role_ex(ctx)?))
        }
        "ntqueryinformationfile" => Ok(Some(nt_io::handle_nt_query_information_file(ctx)?)),
        "ntfscontrolfile" => Ok(Some(nt_io::handle_nt_fs_control_file(ctx)?)),
        "ntdeviceiocontrolfile" => Ok(Some(nt_io::handle_nt_device_io_control_file(ctx)?)),
        "ntsetinformationfile" => Ok(Some(nt_io::handle_nt_set_information_file(ctx)?)),
        "ntquerydirectoryfile" => Ok(Some(nt_io::handle_nt_query_directory_file(ctx)?)),
        "ntqueryvolumeinformationfile" => {
            Ok(Some(nt_io::handle_nt_query_volume_information_file(ctx)?))
        }
        "ntcanceliofileex" => Ok(Some(nt_io::handle_nt_cancel_io_file_ex(ctx)?)),
        "ntqueryinformationthread" => Ok(Some(nt_io::handle_nt_query_information_thread(ctx)?)),
        "ntqueryobject" => Ok(Some(nt_io::handle_nt_query_object(ctx)?)),
        "ntquerysection" => Ok(Some(handle_nt_query_section(ctx)?)),
        // The CRT / string / time helpers the Wine PE DLLs import.
        "rtlntstatustodoserror" => Ok(Some(rtl::handle_rtl_nt_status_to_dos_error(ctx)?)),
        "rtlinitializebitmap" => Ok(Some(rtl::handle_rtl_initialize_bit_map(ctx)?)),
        "rtlsetbits" => Ok(Some(rtl::handle_rtl_set_bits(ctx)?)),
        "rtlarebitsclear" => Ok(Some(rtl::handle_rtl_are_bits_clear(ctx)?)),
        "rtlarebitsset" => Ok(Some(rtl::handle_rtl_are_bits_set(ctx)?)),
        "rtltimetosecondssince1970" => Ok(Some(rtl::handle_rtl_time_to_seconds_since1970(ctx)?)),
        "rtlcomputecrc32" => Ok(Some(rtl::handle_rtl_compute_crc32(ctx)?)),
        "rtlrandom" => Ok(Some(rtl::handle_rtl_random(ctx)?)),
        "rtlguidfromstring" => Ok(Some(rtl::handle_rtl_guid_from_string(ctx)?)),
        "rtliscurrentprocess" => Ok(Some(rtl::handle_rtl_is_current_process(ctx)?)),
        "rtlistextunicode" => Ok(Some(rtl::handle_rtl_is_text_unicode(ctx)?)),
        "rtlunicodetomultibyten" => Ok(Some(rtl::handle_rtl_unicode_to_multi_byte_n(ctx)?)),
        "rtlunicodetomultibytesize" => Ok(Some(rtl::handle_rtl_unicode_to_multi_byte_size(ctx)?)),
        // The RTL environment-block family (`userenv` builds its block here).
        "rtlcreateenvironment" => Ok(Some(env::handle_rtl_create_environment(ctx)?)),
        "rtldestroyenvironment" => Ok(Some(env::handle_rtl_destroy_environment(ctx)?)),
        "rtlqueryenvironmentvariable_u" => {
            Ok(Some(env::handle_rtl_query_environment_variable_u(ctx)?))
        }
        "rtlsetenvironmentvariable" => Ok(Some(env::handle_rtl_set_environment_variable(ctx)?)),
        "rtlexpandenvironmentstrings_u" => {
            Ok(Some(env::handle_rtl_expand_environment_strings_u(ctx)?))
        }
        "rtliscriticalsectionlockedbythread" => Ok(Some(
            rtl::handle_rtl_is_critical_section_locked_by_thread(ctx)?,
        )),
        "rtldospathnametontpathname_u" => {
            Ok(Some(rtl::handle_rtl_dos_path_name_to_nt_path_name_u(ctx)?))
        }
        "rtlipv6stringtoaddressw" => Ok(Some(rtl::handle_rtl_ipv6_string_to_address_w(ctx)?)),
        "rtlipv6addresstostringexw" => Ok(Some(rtl::handle_rtl_ipv6_address_to_string_ex_w(ctx)?)),
        "rtlwaitonaddress" => Ok(Some(rtl::handle_rtl_wait_on_address(ctx)?)),
        "rtlwakeaddresssingle" => Ok(Some(rtl::handle_rtl_wake_address_single(ctx)?)),
        "wine_get_host_version" => Ok(Some(rtl::handle_wine_get_host_version(ctx)?)),
        // The CRT's non-local jump pair, against the x64 `_JUMP_BUFFER`.
        "_setjmp" | "_setjmpex" => Ok(Some(rtl::handle_setjmp(ctx)?)),
        "longjmp" => Ok(Some(rtl::handle_longjmp(ctx)?)),
        _ => Ok(None),
    }
}

/// Census oracle: which `ntdll.dll` exports are implemented.
pub fn is_export(name: &str) -> bool {
    NTDL_EXPORTS
        .iter()
        .any(|export| export.eq_ignore_ascii_case(name))
}

/// `ntdll.dll` exports a Windows guest resolves that WIE does not implement.
///
/// Windows' ntdll publishes the whole syscall surface, and a guest resolves it
/// whether or not anything below it works: Chromium's sandbox walks the export
/// directory for the `Nt*` functions it hooks and CHECKs every resolve non-null
/// (the crash this list exists for — `NtOpenThread` was the first one asked).
/// Omitting them turns "unimplemented" into a guest `int3`; publishing them
/// turns it into `unsupported WinAPI call: ntdll.dll!NtOpenThread` if anything
/// ever calls one, which is the diagnosable failure WIE wants.
///
/// Spellings are Windows'; see [`NTDL_EXPORTS`]. A name here must NOT be in
/// [`NTDL_EXPORTS`] — `every_extra_export_is_unimplemented` enforces it.
pub(crate) const NTDLL_UNIMPLEMENTED_EXPORTS: &[&str] = &[
    "NtAlpcConnectPort",
    "NtCreateFile",
    "NtCreateSection",
    "NtDuplicateObject",
    "NtMapViewOfSection",
    "NtOpenFile",
    "NtOpenProcess",
    "NtOpenProcessToken",
    "NtOpenProcessTokenEx",
    "NtOpenThread",
    "NtOpenThreadToken",
    "NtOpenThreadTokenEx",
    "NtQueryAttributesFile",
    "NtQueryFullAttributesFile",
    "NtReadVirtualMemory",
    "NtResumeProcess",
    "NtSetInformationThread",
    "NtSignalAndWaitForSingleObject",
    "NtSuspendProcess",
    "NtUnmapViewOfSection",
    "NtWaitForSingleObject",
    "NtWow64QueryInformationProcess64",
    "NtWow64ReadVirtualMemory64",
];

/// Handles `NtClose` / `RtlCloseHandle` — `CloseHandle` teardown with an
/// NTSTATUS return (`STATUS_SUCCESS` / `STATUS_INVALID_HANDLE`).
fn handle_nt_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for NtClose")?;

    let status = if handle == 0 || handle == INVALID_HANDLE_VALUE {
        STATUS_INVALID_HANDLE
    } else if is_open_file_handle(state, handle) {
        // Same teardown as CloseHandle: flush to virtual store and/or bottle,
        // then resolve `FILE_FLAG_DELETE_ON_CLOSE` (after the write-back, or it
        // would recreate the file just unlinked).
        let close_path = find_open_file(state, handle)
            .filter(|open_file| open_file.delete_on_close)
            .map(|open_file| (open_file.path.clone(), open_file.is_directory()));
        if let Some(open_file) = find_open_file(state, handle) {
            let path = open_file.path.clone();
            sync_open_bytes_to_virtual(state, &path, handle);
        }
        persist_open_file_to_host(state, handle);
        let _ = crate::guest_io_host::unregister_open_file(engine, state, handle).ok();
        state.file_io.open_files.remove(&handle);
        state.file_io.cached_streams.remove(&handle);
        // The NT directory cursor belongs to the handle, like its bytes.
        state.file_io.dir_scans.remove(&handle);
        if let Some((path, directory)) = close_path {
            let _ = crate::kernel32::file_io::finish_delete_on_close(state, &path, directory);
        }
        STATUS_SUCCESS
    } else if state
        .kernel
        .sync
        .objects
        .remove(&KernelHandle::from(handle))
        .is_some()
    {
        // Thread / event kernel handles (object may still be live via Arc).
        STATUS_SUCCESS
    } else {
        // Console / module / other fake kernel objects: accept and no-op.
        STATUS_SUCCESS
    };

    ctx.finish(status)
}

/// Handles `NtQuerySection` — `SectionBasicInformation` (class 0); other
/// classes → `STATUS_INVALID_INFO_CLASS`.
///
/// Chromium resolves this through `GetProcAddress` while it sizes a shared
/// buffer (a Mojo `SharedBuffer`/`PlatformSharedMemoryRegion`), so a missing
/// export is not a graceful degradation: the cached function pointer stays
/// NULL and the first call to it jumps to address 0. The answer Chromium
/// needs is `Size` — the section's byte length — plus the attribute word, and
/// WIE's section objects already carry the length the guest asked for
/// (`CreateFileMappingW`), whether the section is registry-named, anonymous
/// pagefile-backed or a snapshot of an open file.
fn handle_nt_query_section(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let info_class = engine.read_rdx()? & u64::from(u32::MAX);
    let info_va = engine.read_r8()?;
    let info_len = usize::try_from(engine.read_r9()?).unwrap_or(usize::MAX);
    let return_len_va = arg(engine, 4)?;

    let Some((size, attributes)) = section_facts(ctx.state, handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    if info_class != SECTION_BASIC_INFORMATION_CLASS {
        return ctx.finish(STATUS_INVALID_INFO_CLASS);
    }
    // `SECTION_BASIC_INFORMATION` (x64): `BaseAddress` `PVOID` at 0 — WIE maps
    // every view through an arena of its own, so a section has no user base
    // address to report and 0 is what a not-yet-mapped section reports on
    // Windows too — `SectionAttributes` `ULONG` at 8, `Size` at 16.
    let mut dest = [0_u8; SECTION_BASIC_SIZE];
    dest[8..12].copy_from_slice(&attributes.to_le_bytes());
    dest[16..24].copy_from_slice(&size.to_le_bytes());
    if return_len_va != 0 {
        write_guest_u64(engine, return_len_va, SECTION_BASIC_SIZE as u64)?;
    }
    if info_va == 0 || info_len < SECTION_BASIC_SIZE {
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }
    engine
        .mem_write(info_va, &dest)
        .context("failed to write SECTION_BASIC_INFORMATION")?;
    ctx.finish(STATUS_SUCCESS)
}

/// `(size, SectionAttributes)` of the section `handle` names, if it names one.
///
/// Two tables hold sections: the IPC registry's shared sections (named and
/// anonymous pagefile-backed) and the kernel object table's file mappings. The
/// attribute word distinguishes them the way Windows does — `SEC_FILE` for a
/// file-backed section, `SEC_COMMIT` (pagefile-backed) otherwise.
fn section_facts(state: &mut crate::WinApiState, handle: u64) -> Option<(u64, u32)> {
    if let Some(section) = crate::kernel32::ipc::section_for_handle(state, handle) {
        return Some((section.size(), SEC_COMMIT));
    }
    match state.kernel.sync.object(handle)? {
        crate::sync_obj::KernelObject::FileMapping(mapping) => {
            Some((mapping.size, SEC_COMMIT | SEC_FILE))
        }
        _ => None,
    }
}

/// Handles `NtTerminateProcess` — the NT spelling of `TerminateProcess`.
///
/// Wine's own `NtTerminateProcess` treats a NULL handle as the current process,
/// and that is what guest code reaches here with as often as the pseudohandle,
/// so both mean "end this session with the status as the exit code" (see
/// [`crate::kernel32::handle_terminate_process`] for why that never returns).
fn handle_nt_terminate_process(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for NtTerminateProcess")?;
    let status = engine
        .read_rdx()
        .context("failed to read RDX for NtTerminateProcess")?;
    let code = u32::try_from(status & u64::from(u32::MAX)).unwrap_or(0);
    if handle == 0 || handle == u64::MAX {
        return Err(crate::WinApiControlSignal::TerminateProcess { code }.into());
    }
    if let Some(child) = state.kernel.sync.process_by_handle(handle) {
        if child.pid == state.process.process_id {
            return Err(crate::WinApiControlSignal::TerminateProcess { code }.into());
        }
        child.terminate(code);
        return ctx.finish(STATUS_SUCCESS);
    }
    ctx.finish(STATUS_INVALID_HANDLE)
}

/// Handles `NtQueryInformationProcess` — minimal: `ProcessBasicInformation`
/// (class 0) and an empty `ProcessHandleTable` (class 58); other classes →
/// `STATUS_INVALID_INFO_CLASS`.
fn handle_nt_query_information_process(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process_handle = engine.read_rcx()?;
    let info_class = engine.read_rdx()? & 0xffff_ffff;
    let info_va = engine.read_r8()?;
    let info_len = engine.read_r9()?;
    let return_len_va = arg(engine, 4)?;

    if info_class == PROCESS_HANDLE_TABLE {
        // An array of `ULONG` handle values. Chromium's sandbox handle closer
        // reads it and closes the ALPC ports / sections it names; WIE creates
        // none of those, so an empty table is the honest answer, and failing
        // the class makes the target kill itself with SBOX_FATAL_CLOSEHANDLES.
        if return_len_va != 0 {
            write_guest_u32(engine, return_len_va, 0)?;
        }
        return ctx.finish(STATUS_SUCCESS);
    }
    if info_class != 0 {
        tracing::debug!(info_class, "NtQueryInformationProcess: unsupported class");
        return ctx.finish(STATUS_INVALID_INFO_CLASS);
    }
    if info_va == 0 || info_len < PBI_SIZE {
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }
    // `PebBaseAddress` is the process PEB the calling thread's TEB points at —
    // read it from there rather than restating the address, so every thread
    // (and every engine GS base) answers with the one PEB the session mapped.
    // A TEB that is not mapped (no session behind this engine) has no PEB to
    // report; the field is left NULL, as it was before the PEB existed.
    let teb_peb_va = engine
        .gs_base()
        .wrapping_add(wie_cpu::guest_layout::TEB_PEB_OFFSET);
    let peb_base = read_u64(engine, teb_peb_va).unwrap_or(0);
    // ExitStatus, PebBaseAddress, AffinityMask, BasePriority, UniqueProcessId,
    // InheritedFromUniqueProcessId — the same two ids `GetCurrentProcessId` and
    // the child's `PROCESS_INFORMATION` carry, because a guest that cross-checks
    // them (Chromium's process-type detection does) must not see two answers.
    let process_id = u64::from(ctx.state.process.process_id);
    let parent_process_id = u64::from(ctx.state.process.parent_process_id);
    let mut buf = [0_u8; 48];
    buf[0..4].copy_from_slice(&crate::STILL_ACTIVE.to_le_bytes());
    buf[8..16].copy_from_slice(&peb_base.to_le_bytes()); // PebBaseAddress
    buf[16..24].copy_from_slice(&1_u64.to_le_bytes()); // AffinityMask = 1
    buf[24..28].copy_from_slice(&BASE_PRIORITY_NORMAL.to_le_bytes());
    buf[32..40].copy_from_slice(&process_id.to_le_bytes());
    buf[40..48].copy_from_slice(&parent_process_id.to_le_bytes());
    engine
        .mem_write(info_va, &buf)
        .context("failed to write PROCESS_BASIC_INFORMATION")?;
    // `ReturnLength` is a `PULONG`: four bytes, not eight.
    if return_len_va != 0 {
        write_guest_u32(engine, return_len_va, u32::try_from(PBI_SIZE)?)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `NtQuerySystemInformation` — minimal: `SystemBasicInformation`
/// (class 0) only; other classes → `STATUS_INVALID_INFO_CLASS`.
fn handle_nt_query_system_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let info_class = engine.read_rcx()?;
    let info_va = engine.read_rdx()?;
    let info_len = engine.read_r8()?;
    let return_len_va = engine.read_r9()?;

    if info_class != 0 {
        return ctx.finish(STATUS_INVALID_INFO_CLASS);
    }
    if info_va == 0 || info_len < SBI_SIZE {
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }
    // Single-process emulator: processor count 1, affinity mask 1 (matches
    // GetSystemInfo). 4 GiB physical memory → 0x10_0000 pages.
    let mut buf = [0_u8; 56];
    buf[8..12].copy_from_slice(&PAGE_SIZE.to_le_bytes());
    buf[12..16].copy_from_slice(&0x10_0000_u32.to_le_bytes());
    buf[24..28].copy_from_slice(&ALLOCATION_GRANULARITY.to_le_bytes());
    buf[28..36].copy_from_slice(&MIN_USER_MODE_ADDRESS.to_le_bytes());
    buf[36..44].copy_from_slice(&MAX_USER_MODE_ADDRESS.to_le_bytes());
    buf[44..52].copy_from_slice(&1_u64.to_le_bytes()); // ActiveProcessorsAffinityMask
    buf[52] = 1; // NumberOfProcessors (CCHAR)
    engine
        .mem_write(info_va, &buf)
        .context("failed to write SYSTEM_BASIC_INFORMATION")?;
    if return_len_va != 0 {
        // ReturnLength is a PULONG: an 8-byte store clobbers the caller's
        // neighbouring local.
        write_guest_u32(engine, return_len_va, u32::try_from(SBI_SIZE)?)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Whole milliseconds in the `LARGE_INTEGER` timeout at `timeout_va`, rounded up:
/// 100 ns units, negative when relative, a `FILETIME` when positive, and no
/// limit when the pointer is null.
pub(super) fn nt_timeout_ms(engine: &mut dyn wie_cpu::CpuEngine, timeout_va: u64) -> Result<u32> {
    if timeout_va == 0 {
        return Ok(crate::INFINITE);
    }
    let raw = read_u64(engine, timeout_va).context("failed to read an NT timeout")?;
    let ticks = i64::from_le_bytes(raw.to_le_bytes());
    let left = if ticks <= 0 {
        ticks.unsigned_abs()
    } else {
        ticks
            .unsigned_abs()
            .saturating_sub(crate::kernel32::system_time_filetime())
    };
    let milliseconds = u32::try_from(left.div_ceil(HUNDRED_NS_PER_MS)).unwrap_or(u32::MAX);
    Ok(milliseconds.min(crate::INFINITE - 1))
}

/// Handles `NtDelayExecution` — `Sleep` semantics. The delay is a
/// `LARGE_INTEGER` in 100 ns units; negative values are relative delays.
fn handle_nt_delay_execution(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _alertable = engine.read_rcx()?;
    let interval_va = engine.read_rdx()?;

    let delay_100ns = if interval_va == 0 {
        0
    } else {
        let raw =
            read_u64(engine, interval_va).context("failed to read NtDelayExecution interval")?;
        // Bit-preserving i64 view: negative = relative delay.
        i64::from_le_bytes(raw.to_le_bytes()).unsigned_abs()
    };
    if delay_100ns == 0 {
        return ctx.finish(STATUS_SUCCESS);
    }

    // Ceil to whole milliseconds so sub-ms delays still yield at least 1 ms.
    let milliseconds = delay_100ns
        .checked_add(HUNDRED_NS_PER_MS - 1)
        .and_then(|sum| u32::try_from(sum / HUNDRED_NS_PER_MS).ok())
        .unwrap_or(u32::MAX)
        .max(1);

    ctx.engine
        .write_rcx(u64::from(milliseconds))
        .context("failed to write RCX for Sleep forward")?;
    // `handle_sleep` performs the host park and returns STATUS_SUCCESS (0).
    handle_sleep(ctx)
}

/// Handles `NtQueryPerformanceCounter` — writes the QPC counter and optional
/// frequency, sharing the kernel32 monotonic clock epoch.
fn handle_nt_query_performance_counter(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let counter_va = engine.read_rcx()?;
    let frequency_va = engine.read_rdx()?;

    if counter_va != 0 {
        write_guest_u64(engine, counter_va, crate::kernel32::performance_counter())?;
    }
    if frequency_va != 0 {
        write_guest_u64(engine, frequency_va, QPC_FREQUENCY)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `NtAllocateVirtualMemory` — `VirtualAlloc` semantics with in/out
/// base-address and region-size pointers written back on success.
fn handle_nt_allocate_virtual_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process_handle = engine.read_rcx()?;
    let base_ptr = engine.read_rdx()?;
    let _zero_bits = engine.read_r8()?;
    let size_ptr = engine.read_r9()?;
    let alloc_type_raw = arg(engine, 4)?;
    let protect_raw = arg(engine, 5)?;

    if base_ptr == 0 || size_ptr == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let alloc_type = u32::try_from(alloc_type_raw & u64::from(u32::MAX)).unwrap_or(0);
    let protect = u32::try_from(protect_raw & u64::from(u32::MAX)).unwrap_or(0);
    let base = read_u64(engine, base_ptr)?;
    let size = read_u64(engine, size_ptr)?;
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);

    match engine.virtual_alloc(base, size_usize, alloc_type, protect) {
        Ok(new_base) => {
            write_guest_u64(engine, base_ptr, new_base)?;
            write_guest_u64(engine, size_ptr, size)?;
            ctx.finish(STATUS_SUCCESS)
        }
        Err(_) => {
            write_guest_u64(engine, base_ptr, 0)?; // Windows zeroes it on failure
            ctx.finish(STATUS_NO_MEMORY)
        }
    }
}

/// Handles `NtFreeVirtualMemory` — `VirtualFree` semantics with the in/out
/// base/size pointers zeroed on success.
fn handle_nt_free_virtual_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process_handle = engine.read_rcx()?;
    let base_ptr = engine.read_rdx()?;
    let size_ptr = engine.read_r9()?;
    let free_type_raw = arg(engine, 4)?;

    if base_ptr == 0 || size_ptr == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let free_type = u32::try_from(free_type_raw & u64::from(u32::MAX)).unwrap_or(0);
    let base = read_u64(engine, base_ptr)?;
    let size = read_u64(engine, size_ptr)?;
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);

    match engine.virtual_free(base, size_usize, free_type) {
        Ok(()) => {
            write_guest_u64(engine, base_ptr, 0)?;
            write_guest_u64(engine, size_ptr, 0)?;
            ctx.finish(STATUS_SUCCESS)
        }
        Err(_) => ctx.finish(STATUS_INVALID_PARAMETER),
    }
}

/// Handles `NtProtectVirtualMemory` — `VirtualProtect` semantics with the
/// in/out base/size pointers and the old-protection out pointer.
fn handle_nt_protect_virtual_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process_handle = engine.read_rcx()?;
    let base_ptr = engine.read_rdx()?;
    let size_ptr = engine.read_r9()?;
    let new_protect_raw = arg(engine, 4)?;
    let old_protect_ptr = arg(engine, 5)?;

    if base_ptr == 0 || size_ptr == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let new_protect = u32::try_from(new_protect_raw & u64::from(u32::MAX)).unwrap_or(0);
    let base = read_u64(engine, base_ptr)?;
    let size = read_u64(engine, size_ptr)?;
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);

    match engine.virtual_protect(base, size_usize, new_protect) {
        Ok(old) => {
            if old_protect_ptr != 0 {
                write_guest_u32(engine, old_protect_ptr, old)?;
            }
            write_guest_u64(engine, base_ptr, base)?;
            write_guest_u64(engine, size_ptr, size)?;
            ctx.finish(STATUS_SUCCESS)
        }
        Err(_) => ctx.finish(STATUS_INVALID_PARAMETER),
    }
}

/// Handles `NtQueryVirtualMemory` — minimal: `MemoryBasicInformation`
/// (class 0) and Wine's `MemoryWineUnixFuncs`; other classes →
/// `STATUS_INVALID_INFO_CLASS`.
///
/// `MemoryWineUnixFuncs` is how a Wine PE module bootstraps its Unix library:
/// `__wine_init_unix_call` (compiled into the module) asks for the address of
/// that module's `__wine_unix_call_funcs` table, and every Wine DLL whose
/// `DllMain` calls it — `crypt32` does — fails its attach if this returns an
/// error. WIE has no Unix side to hand out, so it answers with the module base
/// as an opaque unixlib handle: the guest's own `__wine_unix_call_dispatcher`
/// lookup then falls back to its `unix_call_fallback` stub, which reports
/// `STATUS_DLL_NOT_FOUND` per call instead of failing the whole attach. The
/// length check is Wine's (`sizeof(unixlib_handle_t)`), so a caller that asks
/// for the wrong size sees the same `STATUS_INFO_LENGTH_MISMATCH`.
fn handle_nt_query_virtual_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process_handle = engine.read_rcx()?;
    let address = engine.read_rdx()?;
    let info_class = engine.read_r8()?;
    let info_va = engine.read_r9()?;
    let info_len = arg(engine, 4)?;
    let return_len_va = arg(engine, 5)?;

    if info_class == MEMORY_WINE_UNIX_FUNCS {
        if info_va == 0 || info_len != UNIXLIB_HANDLE_SIZE {
            return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
        }
        write_guest_u64(engine, info_va, address)?;
        if return_len_va != 0 {
            write_guest_u64(engine, return_len_va, UNIXLIB_HANDLE_SIZE)?;
        }
        return ctx.finish(STATUS_SUCCESS);
    }
    if info_class != 0 {
        return ctx.finish(STATUS_INVALID_INFO_CLASS);
    }
    if info_va == 0 || info_len < 48 {
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }
    let mbi = engine.virtual_query(address);
    engine
        .mem_write(info_va, &mbi.to_bytes())
        .context("failed to write MEMORY_BASIC_INFORMATION")?;
    if return_len_va != 0 {
        write_guest_u64(engine, return_len_va, 48)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `LdrGetDllHandle(PUNICODE_STRING DllPath, ULONG DllCharacteristics,
/// PUNICODE_STRING DllName, PVOID *DllHandle)` — the loader's "find an already
/// loaded module" call.
///
/// Wine's PE modules reach it to bootstrap their Unix library
/// (`unix_call_init` looks ntdll up this way), so the handle must be the same
/// one `GetModuleHandleW` reports: the main image, a loaded guest PE, or the
/// fake handle of a host-served DLL. An unloaded name is
/// `STATUS_DLL_NOT_FOUND` with the out slot zeroed.
fn handle_ldr_get_dll_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let _dll_path = engine.read_rcx()?;
    let _dll_characteristics = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let out_va = engine.read_r9()?;

    if name_va == 0 || out_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    // UNICODE_STRING: Length (bytes, no NUL) at +0, Buffer at +8.
    let mut length_bytes = [0_u8; 2];
    engine.mem_read(name_va, &mut length_bytes)?;
    let mut buffer = [0_u8; 8];
    engine.mem_read(name_va.wrapping_add(8), &mut buffer)?;
    let units = usize::from(u16::from_le_bytes(length_bytes) / 2);
    let name =
        read_wide_string_from_cpu(engine, u64::from_le_bytes(buffer), units).unwrap_or_default();

    let handle =
        crate::kernel32::resolve_loaded_module_handle(&name, ctx.environment.image_base, state);
    if handle == 0 {
        write_guest_u64(engine, out_va, 0)?;
        return ctx.finish(STATUS_DLL_NOT_FOUND);
    }
    write_guest_u64(engine, out_va, handle)?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlFindExportedRoutineByName(PVOID DllHandle, PCSTR RoutineName)` —
/// the module's export address, or `NULL`.
///
/// Only a loaded guest PE has an export table to search; a host-served DLL's
/// fake handle answers `NULL`, which is what the documented "not found"
/// result is. Wine's `unix_call_init` relies on exactly that: ntdll's
/// `__wine_unix_call_dispatcher` is a data export WIE does not have, so the
/// guest installs its own `unix_call_fallback` stub.
fn handle_rtl_find_exported_routine_by_name(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let module_handle = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;

    if module_handle < crate::dll_loader::REAL_MODULE_HANDLE_BASE || name_va == 0 {
        return ctx.finish(0);
    }
    let name = crate::kernel32::read_guest_ansi_lossy(engine, name_va, 256)?;
    let address = state
        .module_state
        .loaded_modules
        .values()
        .find(|module| module.handle == module_handle)
        .and_then(|module| module.get_export_va(&name))
        .unwrap_or(0);
    ctx.finish(address)
}

/// Handles `NtQuerySystemTime` — writes the wall clock as a `FILETIME`
/// (100 ns since 1601-01-01 UTC).
fn handle_nt_query_system_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let system_time_va = engine.read_rcx()?;

    if system_time_va != 0 {
        let filetime = crate::kernel32::system_time_filetime();
        let low = u32::try_from(filetime & u64::from(u32::MAX)).unwrap_or(0);
        let high = u32::try_from(filetime >> 32).unwrap_or(0);
        write_guest_u32(engine, system_time_va, low)?;
        write_guest_u32(engine, system_time_va.wrapping_add(4), high)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Rewrite `rcx` to the default process heap when the guest passes NULL.
fn remap_default_heap(ctx: &mut HandlerContext<'_>, heap_handle: u64) -> Result<()> {
    let heap = if heap_handle == 0 {
        ctx.environment.process_heap_handle
    } else {
        heap_handle
    };
    ctx.engine.write_rcx(heap)?;
    Ok(())
}

/// Handles `RtlAllocateHeap` / `RtlFreeHeap` / `RtlReAllocateHeap` — forwards
/// to the `HeapAlloc` / `HeapFree` / `HeapReAlloc` handlers, mapping a NULL
/// heap handle to the default process heap.
#[derive(Clone, Copy)]
enum HeapOp {
    Alloc,
    Free,
    Realloc,
}

fn handle_rtl_heap_forward(
    ctx: &mut HandlerContext<'_>,
    op: HeapOp,
) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let flags = ctx.engine.read_rdx()?;
    remap_default_heap(ctx, heap_handle)?;
    ctx.engine.write_rdx(flags)?;
    match op {
        HeapOp::Alloc => {
            let size = ctx.engine.read_r8()?;
            ctx.engine.write_r8(size)?;
            handle_heap_alloc(ctx)
        }
        HeapOp::Free => {
            let memory = ctx.engine.read_r8()?;
            ctx.engine.write_r8(memory)?;
            handle_heap_free(ctx)
        }
        HeapOp::Realloc => {
            let memory = ctx.engine.read_r8()?;
            let new_size = ctx.engine.read_r9()?;
            ctx.engine.write_r8(memory)?;
            ctx.engine.write_r9(new_size)?;
            handle_heap_realloc(ctx)
        }
    }
}

/// Handles `RtlMoveMemory` / `RtlCopyMemory` — guest memcpy (memmove semantics
/// inside wie-cpu, so overlap is safe for both).
fn handle_rtl_move_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dst = engine.read_rcx()?;
    let src = engine.read_rdx()?;
    let len = usize::try_from(engine.read_r8()?).unwrap_or(0);

    if len > 0 && !engine.mem_copy(dst, src, len) {
        // Cross-arena or SPC-denied: bounce through a host buffer.
        let mut bytes = vec![0_u8; len];
        engine.mem_read(src, &mut bytes)?;
        engine.mem_write(dst, &bytes)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlZeroMemory` — guest memset of zero bytes.
fn handle_rtl_zero_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dst = engine.read_rcx()?;
    let len = usize::try_from(engine.read_rdx()?).unwrap_or(0);

    if len > 0 && !engine.mem_fill(dst, 0, len) {
        let zeros = vec![0_u8; len];
        engine.mem_write(dst, &zeros)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlCompareMemory` — bytewise compare returning the count of leading
/// equal bytes (`SIZE_T`).
fn handle_rtl_compare_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let src1 = engine.read_rcx()?;
    let src2 = engine.read_rdx()?;
    let len = engine.read_r8()?;

    // Chunked (64 B) so a page boundary never needs a cross-page bulk read.
    let mut equal = 0_u64;
    let mut cursor = 0_u64;
    while cursor < len {
        let take = usize::try_from((len - cursor).min(64)).unwrap_or(0);
        let mut chunk1 = [0_u8; 64];
        let mut chunk2 = [0_u8; 64];
        let chunk1_slice = chunk1.get_mut(..take).context("RtlCompareMemory a slice")?;
        let chunk2_slice = chunk2.get_mut(..take).context("RtlCompareMemory b slice")?;
        engine.mem_read(src1.wrapping_add(cursor), chunk1_slice)?;
        engine.mem_read(src2.wrapping_add(cursor), chunk2_slice)?;
        for (left_byte, right_byte) in chunk1_slice.iter().zip(chunk2_slice.iter()) {
            if left_byte != right_byte {
                return ctx.finish(equal);
            }
            equal = equal.saturating_add(1);
        }
        cursor = cursor.saturating_add(u64::try_from(take).unwrap_or(0));
    }
    ctx.finish(equal)
}

/// `IMAGE_NT_HEADERS` signature.
const NT_SIGNATURE: [u8; 4] = *b"PE\0\0";
/// `IMAGE_DOS_HEADER.e_lfanew` — the offset of `IMAGE_NT_HEADERS`.
const E_LFANEW_OFFSET: u64 = 0x3c;
/// Bytes read from the DOS header: everything up to and including `e_lfanew`.
const DOS_HEADER_PREFIX: usize = 0x40;
/// `IMAGE_NT_HEADERS` = 4-byte signature + 20-byte `IMAGE_FILE_HEADER`.
const OPTIONAL_HEADER_FROM_NT: u64 = 24;
/// `IMAGE_FILE_HEADER.NumberOfSections`.
const FILE_HEADER_SECTION_COUNT: u64 = 4 + 2;
/// `IMAGE_FILE_HEADER.SizeOfOptionalHeader`.
const FILE_HEADER_OPTIONAL_SIZE: u64 = 4 + 16;
/// `IMAGE_OPTIONAL_HEADER*.SizeOfHeaders`.
const OPTIONAL_HEADER_IMAGE_SIZE_OFFSET: u64 = 0x3c;
/// `IMAGE_NT_HEADERS64` / `IMAGE_NT_HEADERS32` magic.
const PE32_PLUS_MAGIC: u16 = 0x020b;
const PE32_MAGIC: u16 = 0x010b;
/// One `IMAGE_SECTION_HEADER`.
const SECTION_HEADER_SIZE: u64 = 40;
const SECTION_VIRTUAL_SIZE: u64 = 8;
const SECTION_VIRTUAL_ADDRESS: u64 = 12;
const SECTION_RAW_SIZE: u64 = 16;
const SECTION_RAW_POINTER: u64 = 20;

/// Guest `IMAGE_NT_HEADERS` VA for `image_base`, or `0` when the bytes there
/// are not `MZ` followed by a `PE\0\0` header.
///
/// Every `RtlImage*` helper starts here: Wine's `dbghelp` hands these functions
/// module bases and file mappings, and a base that is not a PE image has to
/// answer NULL rather than a plausible-looking offset.
fn image_nt_headers(engine: &mut dyn wie_cpu::CpuEngine, image_base: u64) -> Result<u64> {
    if image_base == 0 {
        return Ok(0);
    }
    let mut dos = [0_u8; DOS_HEADER_PREFIX];
    if engine.mem_read(image_base, &mut dos).is_err() || dos.get(..2) != Some(b"MZ") {
        return Ok(0);
    }
    let lfanew = dos
        .get(E_LFANEW_OFFSET as usize..DOS_HEADER_PREFIX)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map_or(0, u32::from_le_bytes);
    let nt_headers = image_base.wrapping_add(u64::from(lfanew));
    let mut signature = [0_u8; 4];
    if engine.mem_read(nt_headers, &mut signature).is_err() || signature != NT_SIGNATURE {
        return Ok(0);
    }
    Ok(nt_headers)
}

/// `(NumberOfRvaAndSizes`, `DataDirectory` offset) inside the optional header
/// of the image whose optional header starts at `optional_header`.
fn image_data_directory(
    engine: &mut dyn wie_cpu::CpuEngine,
    optional_header: u64,
) -> Result<Option<(u32, u64)>> {
    let (count_offset, directory_offset) =
        match crate::guest_memory::read_u16(engine, optional_header)? {
            PE32_PLUS_MAGIC => (108_u64, 112_u64),
            PE32_MAGIC => (92, 96),
            _ => return Ok(None),
        };
    let count = crate::guest_memory::read_u32(engine, optional_header.wrapping_add(count_offset))?;
    Ok(Some((
        count,
        optional_header.wrapping_add(directory_offset),
    )))
}

/// `IMAGE_SECTION_HEADER` VA holding `rva`, or `0`.
///
/// Headers (`rva < SizeOfHeaders`) and gaps between sections belong to no
/// section, exactly as `RtlImageRvaToSection` reports them.
fn image_rva_to_section(
    engine: &mut dyn wie_cpu::CpuEngine,
    nt_headers: u64,
    rva: u32,
) -> Result<u64> {
    if nt_headers == 0 {
        return Ok(0);
    }
    let optional_header = nt_headers.wrapping_add(OPTIONAL_HEADER_FROM_NT);
    let size_of_headers = crate::guest_memory::read_u32(
        engine,
        optional_header.wrapping_add(OPTIONAL_HEADER_IMAGE_SIZE_OFFSET),
    )?;
    if rva < size_of_headers {
        return Ok(0);
    }
    let section_count =
        crate::guest_memory::read_u16(engine, nt_headers.wrapping_add(FILE_HEADER_SECTION_COUNT))?;
    let optional_size =
        crate::guest_memory::read_u16(engine, nt_headers.wrapping_add(FILE_HEADER_OPTIONAL_SIZE))?;
    let section_table = optional_header.wrapping_add(u64::from(optional_size));
    for index in 0..section_count {
        let section =
            section_table.wrapping_add(u64::from(index).saturating_mul(SECTION_HEADER_SIZE));
        let virtual_size =
            crate::guest_memory::read_u32(engine, section.wrapping_add(SECTION_VIRTUAL_SIZE))?;
        let virtual_address =
            crate::guest_memory::read_u32(engine, section.wrapping_add(SECTION_VIRTUAL_ADDRESS))?;
        let raw_size =
            crate::guest_memory::read_u32(engine, section.wrapping_add(SECTION_RAW_SIZE))?;
        // A section spans its virtual size, or its raw size when that is
        // larger (the linker pads `.text` that way).
        let span = u64::from(virtual_size.max(raw_size));
        let start = u64::from(virtual_address);
        let address = u64::from(rva);
        if start <= address && address < start.saturating_add(span) {
            return Ok(section);
        }
    }
    Ok(0)
}

/// `RtlImageRvaToVa` on a *file* mapping: the VA of the bytes backing `rva`,
/// or `0` when no section holds it.
fn image_rva_to_va(
    engine: &mut dyn wie_cpu::CpuEngine,
    nt_headers: u64,
    base: u64,
    rva: u32,
) -> Result<u64> {
    let section = image_rva_to_section(engine, nt_headers, rva)?;
    if section == 0 {
        return Ok(0);
    }
    let raw_pointer =
        crate::guest_memory::read_u32(engine, section.wrapping_add(SECTION_RAW_POINTER))?;
    let virtual_address =
        crate::guest_memory::read_u32(engine, section.wrapping_add(SECTION_VIRTUAL_ADDRESS))?;
    Ok(base
        .wrapping_add(u64::from(raw_pointer))
        .wrapping_add(u64::from(rva.wrapping_sub(virtual_address))))
}

/// Handles `RtlImageDirectoryEntryToData` — the address of a data directory's
/// bytes plus its size.
///
/// `MappedAsImage` picks which address space the caller is looking at: an image
/// section is reachable at `base + rva`, a raw file view only through the
/// section table (`PointerToRawData`). Wine's `dbghelp` maps PE files and asks
/// with `FALSE`.
fn handle_rtl_image_directory_entry_to_data(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let base = engine.read_rcx()?;
    let mapped_as_image = engine.read_rdx()? != 0;
    let directory = u32::try_from(engine.read_r8()? & 0xffff).unwrap_or(u32::MAX);
    let size_out = engine.read_r9()?;

    let nt_headers = image_nt_headers(engine, base)?;
    if nt_headers == 0 {
        return ctx.finish(0);
    }
    let optional_header = nt_headers.wrapping_add(OPTIONAL_HEADER_FROM_NT);
    let Some((count, directory_base)) = image_data_directory(engine, optional_header)? else {
        return ctx.finish(0);
    };
    if directory >= count {
        return ctx.finish(0);
    }
    let entry = directory_base.wrapping_add(u64::from(directory).saturating_mul(8));
    let rva = crate::guest_memory::read_u32(engine, entry)?;
    let size = crate::guest_memory::read_u32(engine, entry.wrapping_add(4))?;
    if rva == 0 {
        return ctx.finish(0);
    }
    if size_out != 0 {
        write_guest_u32(engine, size_out, size)?;
    }
    let size_of_headers = crate::guest_memory::read_u32(
        engine,
        optional_header.wrapping_add(OPTIONAL_HEADER_IMAGE_SIZE_OFFSET),
    )?;
    // The headers are at the front of a file view too, so an RVA inside them
    // needs no section lookup.
    if mapped_as_image || rva < size_of_headers {
        return ctx.finish(base.wrapping_add(u64::from(rva)));
    }
    let va = image_rva_to_va(engine, nt_headers, base, rva)?;
    ctx.finish(va)
}

/// Handles `RtlImageRvaToSection` — the `IMAGE_SECTION_HEADER` holding `rva`,
/// or NULL.
fn handle_rtl_image_rva_to_section(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let nt_headers = engine.read_rcx()?;
    let _base = engine.read_rdx()?;
    let rva = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(u32::MAX);
    let section = image_rva_to_section(engine, nt_headers, rva)?;
    ctx.finish(section)
}

/// Handles `RtlImageRvaToVa` — the guest VA of the bytes backing `rva` in a
/// file mapping, plus the owning section when the caller asked for it.
fn handle_rtl_image_rva_to_va(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let nt_headers = engine.read_rcx()?;
    let base = engine.read_rdx()?;
    let rva = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(u32::MAX);
    let section_out = engine.read_r9()?;

    let section = image_rva_to_section(engine, nt_headers, rva)?;
    if section_out != 0 {
        write_guest_u64(engine, section_out, section)?;
    }
    if section == 0 {
        return ctx.finish(0);
    }
    let va = image_rva_to_va(engine, nt_headers, base, rva)?;
    ctx.finish(va)
}

/// Handles `RtlImageNtHeader` — the guest address of a mapped image's
/// `IMAGE_NT_HEADERS`, or NULL when the image has no `MZ`/`PE` signature.
///
/// Wine's `dbghelp` calls this on a module's base before it reads any field of
/// the header through `ReadProcessMemory`, so a base that is not a PE image
/// must answer NULL rather than an address that turns out to be garbage.
fn handle_rtl_image_nt_header(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let image_base = ctx.engine.read_rcx()?;
    let nt_headers = image_nt_headers(&mut *ctx.engine, image_base)?;
    ctx.finish(nt_headers)
}

/// Handles `RtlInitUnicodeString` — materialize a `UNICODE_STRING` (`USHORT
/// Length`, `USHORT MaximumLength`, `PWSTR Buffer`) from the source string.
fn handle_rtl_init_unicode_string(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dst_va = engine.read_rcx()?;
    let src_va = engine.read_rdx()?;

    if dst_va == 0 {
        return ctx.finish(STATUS_SUCCESS);
    }
    let (length, maximum_length, buffer) = if src_va == 0 {
        (0_u16, 0_u16, 0_u64)
    } else {
        let text = read_wide_string_from_cpu(engine, src_va, 32_768)
            .context("failed to read RtlInitUnicodeString source")?;
        // Byte length excludes the NUL; MaximumLength includes it.
        let byte_len =
            u16::try_from(text.encode_utf16().count().saturating_mul(2)).unwrap_or(u16::MAX);
        (byte_len, byte_len.saturating_add(2), src_va)
    };

    write_guest_u16(engine, dst_va, length)?;
    write_guest_u16(engine, dst_va.wrapping_add(2), maximum_length)?;
    write_guest_u64(engine, dst_va.wrapping_add(8), buffer)?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlCreateUnicodeStringFromAsciiz` — `(PUNICODE_STRING Dest, PCSZ
/// src)`, a BOOLEAN result.
///
/// The one Rtl string helper that allocates: the ANSI source is widened into a
/// fresh process-heap block, and `Dest` becomes an owning `UNICODE_STRING`
/// (`MaximumLength` covers the NUL). [`handle_rtl_free_unicode_string`] is the
/// matching release, and Wine's `comdlg32` uses the pair around its drag/drop
/// and file-name parsing.
fn handle_rtl_create_unicode_string_from_asciiz(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// The `RtlInitUnicodeString` scan cap, so a bogus pointer cannot stall.
    const MAX_SCAN: usize = 32_768;

    let engine = &mut *ctx.engine;
    let dest_va = engine.read_rcx()?;
    let src_va = engine.read_rdx()?;

    if dest_va == 0 || src_va == 0 {
        return ctx.finish(0);
    }

    let text = crate::guest_string::read_ansi_lossy(engine, src_va, MAX_SCAN)
        .context("failed to read RtlCreateUnicodeStringFromAsciiz source")?;
    let units: Vec<u16> = text.encode_utf16().collect();

    // Content units plus the NUL, at two bytes each.
    let byte_len = u64::try_from(units.len().saturating_mul(2)).unwrap_or(u64::MAX);
    let buffer = crate::kernel32::allocate_fake_heap_block(engine, &ctx.heap, byte_len + 2);
    if buffer == 0 {
        return ctx.finish(0);
    }
    let mut bytes: Vec<u8> = Vec::with_capacity(units.len().saturating_mul(2) + 2);
    for unit in &units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    engine
        .mem_write(buffer, &bytes)
        .context("failed to write RtlCreateUnicodeStringFromAsciiz buffer")?;

    // UNICODE_STRING: +0 Length, +2 MaximumLength, +8 Buffer.
    write_guest_u16(engine, dest_va, u16::try_from(byte_len).unwrap_or(u16::MAX))?;
    write_guest_u16(
        engine,
        dest_va.wrapping_add(2),
        u16::try_from(byte_len.saturating_add(2)).unwrap_or(u16::MAX),
    )?;
    write_guest_u64(engine, dest_va.wrapping_add(8), buffer)?;
    ctx.finish(1)
}

/// Handles `RtlFreeUnicodeString` — releases the buffer
/// [`handle_rtl_create_unicode_string_from_asciiz`] allocated and clears the
/// three fields, leaving a zeroed `UNICODE_STRING` as Windows does.
fn handle_rtl_free_unicode_string(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let string_va = engine.read_rcx()?;
    if string_va != 0 {
        let buffer = read_u64(engine, string_va.wrapping_add(8))?;
        if buffer != 0 {
            let _ = ctx
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .free_coherent(engine, buffer);
        }
        write_guest_u16(engine, string_va, 0)?;
        write_guest_u16(engine, string_va.wrapping_add(2), 0)?;
        write_guest_u64(engine, string_va.wrapping_add(8), 0)?;
    }
    // The documented prototype returns void.
    ctx.finish(0)
}

/// Handles `RtlGetCurrentPeb` — the process PEB the session mapped, read back
/// from the calling thread's `TEB.ProcessEnvironmentBlock`.
fn handle_rtl_get_current_peb(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let teb_peb_va = engine
        .gs_base()
        .wrapping_add(wie_cpu::guest_layout::TEB_PEB_OFFSET);
    // An unmapped TEB means no session PEB — NULL is the honest answer.
    let peb = read_u64(engine, teb_peb_va).unwrap_or(0);
    ctx.finish(peb)
}

/// Handles `RtlGetCurrentThread` — returns the guest TEB VA (`wie_cpu::GS_BASE`),
/// the closest analogue the emulator exposes. Real Windows returns the
/// current-thread pseudo-handle (`(HANDLE)-2`); CRT teardown treats the value
/// as an opaque token, so the TEB VA is safe.
fn handle_rtl_get_current_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(wie_cpu::GS_BASE)
}

/// Handles `RtlGetVersion` — the NTSTATUS form of `GetVersionExW`.
///
/// `RTL_OSVERSIONINFOW` / `RTL_OSVERSIONINFOEXW` are `OSVERSIONINFO{W,EXW}`
/// field for field, so the fill is shared and only the answer differs
/// (`STATUS_SUCCESS` here, a `BOOL` there). Wine's `dwmapi.dll` asks on every
/// `DwmIsCompositionEnabled` call, which is how a guest that loads it reaches
/// this.
fn handle_rtl_get_version(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let info = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for RtlGetVersion")?;
    if info == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    crate::kernel32::fill_version_info(ctx.engine, info)?;
    ctx.finish(STATUS_SUCCESS)
}

pub(crate) mod env;
mod nt_io;
pub(crate) use nt_io::query_information_file;
mod power;
mod registry;
mod resource;
pub(crate) mod rtl;
pub(crate) use rtl::wait_address_bytes_equal;
mod wine;

#[cfg(test)]
mod tests;
