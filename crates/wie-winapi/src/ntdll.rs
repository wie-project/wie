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
use crate::kernel32::memory::in_other_process;
use crate::kernel32::{
    INVALID_HANDLE_VALUE, handle_delete_critical_section, handle_enter_critical_section,
    handle_heap_alloc, handle_heap_free, handle_heap_realloc, handle_initialize_condition_variable,
    handle_initialize_critical_section, handle_leave_critical_section, handle_rtl_unwind_ex,
    handle_sleep, handle_sleep_condition_variable_cs, handle_sleep_condition_variable_srw,
    handle_wake_all_condition_variable, handle_wake_condition_variable, read_wide_string_from_cpu,
};
use crate::win64_args::arg;
use crate::xproc_mem::RemoteMemoryOp;
use crate::{HandlerContext, WinApiHandlerResult};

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
    "LdrLockLoaderLock",
    "LdrUnlockLoaderLock",
    "longjmp",
    "NtAllocateVirtualMemory",
    "NtCancelIoFileEx",
    "NtClose",
    "NtCreateFile",
    "NtCreateKey",
    "NtCreateNamedPipeFile",
    "NtDeleteKey",
    "NtDelayExecution",
    "NtDeviceIoControlFile",
    "NtFreeVirtualMemory",
    "NtFsControlFile",
    "NtOpenFile",
    "NtOpenKey",
    "NtPowerInformation",
    "NtProtectVirtualMemory",
    "NtQueryDirectoryFile",
    "NtQueryInformationFile",
    "NtQueryInformationProcess",
    "NtQueryInformationThread",
    "NtQueryKey",
    "NtQueryObject",
    "NtQueryPerformanceCounter",
    "NtQuerySection",
    "NtQuerySystemInformation",
    "NtQuerySystemTime",
    "NtQueryVolumeInformationFile",
    "NtQueryVirtualMemory",
    "NtReadFile",
    "NtSetEaFile",
    "NtSetInformationFile",
    "NtSetInformationProcess",
    "NtTerminateProcess",
    "NtWriteFile",
    "PowerDeterminePlatformRoleEx",
    "RtlAddGrowableFunctionTable",
    "RtlAllocateHeap",
    "RtlAreBitsClear",
    "RtlAreBitsSet",
    "RtlCaptureContext",
    "RtlCaptureStackBackTrace",
    "RtlCloseHandle",
    "RtlCompareMemory",
    "RtlComputeCrc32",
    "RtlCopyMemory",
    "RtlCreateEnvironment",
    "RtlCreateUnicodeStringFromAsciiz",
    "RtlDeleteCriticalSection",
    "RtlDeleteGrowableFunctionTable",
    "RtlDestroyEnvironment",
    "RtlDosPathNameToNtPathName_U",
    "RtlDosPathNameToNtPathName_U_WithStatus",
    "RtlEnterCriticalSection",
    "RtlExpandEnvironmentStrings_U",
    "RtlFindExportedRoutineByName",
    "RtlFreeUnicodeString",
    "RtlFreeHeap",
    "RtlGetCurrentPeb",
    "RtlGetCurrentThread",
    "RtlGetLastNtStatus",
    "RtlGetVersion",
    "RtlVerifyVersionInfo",
    "VerSetConditionMask",
    "RtlGrowFunctionTable",
    "RtlQueryProcessPlaceholderCompatibilityMode",
    "RtlSetProcessPlaceholderCompatibilityMode",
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
    "RtlRestoreContext",
    "RtlSetBits",
    "RtlClearBits",
    "RtlFindClearBitsAndSet",
    "RtlInitializeSListHead",
    "RtlInterlockedFlushSList",
    "RtlInterlockedPopEntrySList",
    "RtlInterlockedPushEntrySList",
    "RtlQueryDepthSList",
    "DbgPrintEx",
    "RtlSetEnvironmentVariable",
    "RtlSleepConditionVariableCS",
    "RtlSleepConditionVariableSRW",
    "RtlTimeToSecondsSince1970",
    "RtlUnicodeToMultiByteN",
    "RtlUnicodeToMultiByteSize",
    "RtlUnwind",
    "RtlUnwindEx",
    "RtlVirtualUnwind",
    "RtlVirtualUnwind2",
    "RtlWaitOnAddress",
    "RtlWakeAddressSingle",
    "RtlWakeAllConditionVariable",
    "RtlWakeConditionVariable",
    "RtlZeroMemory",
    "PowerGetActiveScheme",
    "PowerReadACValue",
    "PowerReadDCValue",
    "NtCreateSection",
    "NtDuplicateObject",
    "NtMapViewOfSection",
    "NtOpenDirectoryObject",
    "NtOpenKeyEx",
    "NtQueryDirectoryObject",
    "NtQueryValueKey",
    "NtReadVirtualMemory",
    "NtSetValueKey",
    "NtUnmapViewOfSection",
    "NtWriteVirtualMemory",
    "RtlAcquireSRWLockExclusive",
    "RtlAcquireSRWLockShared",
    "RtlAddFunctionTable",
    "RtlAnsiStringToUnicodeString",
    "RtlCompareUnicodeString",
    "RtlDuplicateUnicodeString",
    "RtlEqualUnicodeString",
    "RtlFormatCurrentUserKeyPath",
    "RtlGetLastWin32Error",
    "RtlInitAnsiString",
    "RtlInitializeSRWLock",
    "RtlQueryPerformanceCounter",
    "RtlReleaseSRWLockExclusive",
    "RtlReleaseSRWLockShared",
    "RtlRunOnceExecuteOnce",
    "RtlRunOnceInitialize",
    "RtlSetLastWin32Error",
    "RtlTryAcquireSRWLockExclusive",
    "RtlTryAcquireSRWLockShared",
    "wine_get_build_id",
    "wine_get_host_version",
    "AlpcGetMessageAttribute",
    "AlpcInitializeMessageAttribute",
    "DbgPrompt",
    "NtAllocateReserveObject",
    "NtAlpcAcceptConnectPort",
    "NtAlpcConnectPort",
    "NtAlpcCreatePort",
    "NtAlpcDisconnectPort",
    "NtAlpcImpersonateClientOfPort",
    "NtAlpcQueryInformation",
    "NtAlpcSendWaitReceivePort",
    "NtAssociateWaitCompletionPacket",
    "NtCancelWaitCompletionPacket",
    "NtCreateIoCompletion",
    "NtCreateWaitCompletionPacket",
    "NtQueryWnfStateData",
    "NtRemoveIoCompletionEx",
    "NtResumeProcess",
    "NtSetInformationThread",
    "NtSetIoCompletionEx",
    "RtlActivateActivationContextUnsafeFast",
    "RtlDeactivateActivationContextUnsafeFast",
    "RtlGetDeviceFamilyInfoEnum",
    "RtlIpv4AddressToStringExA",
    "RtlIpv6AddressToStringExA",
    "RtlIsMultiSessionSku",
    "RtlQueryInformationActiveActivationContext",
    "RtlReleaseActivationContext",
    "RtlSubscribeWnfStateChangeNotification",
    "RtlUnsubscribeWnfStateChangeNotification",
    "DbgBreakPoint",
    "NtAccessCheck",
    "NtAdjustPrivilegesToken",
    "NtAllocateLocallyUniqueId",
    "NtAssignProcessToJobObject",
    "NtCancelTimer",
    "NtCommitTransaction",
    "NtCreateDirectoryObject",
    "NtCreateEvent",
    "NtCreateJobObject",
    "NtCreateMutant",
    "NtCreateSemaphore",
    "NtCreateSymbolicLinkObject",
    "NtCreateTimer",
    "NtCreateTransaction",
    "NtDuplicateToken",
    "NtFlushBuffersFile",
    "NtLockFile",
    "NtLockVirtualMemory",
    "NtOpenEvent",
    "NtOpenJobObject",
    "NtOpenMutant",
    "NtOpenProcessToken",
    "NtOpenSection",
    "NtOpenSemaphore",
    "NtOpenSymbolicLinkObject",
    "NtOpenThreadToken",
    "NtPrivilegeCheck",
    "NtQueryAttributesFile",
    "NtQueryEaFile",
    "NtQueryEvent",
    "NtQueryInformationJobObject",
    "NtQueryInformationToken",
    "NtQueryQuotaInformationFile",
    "NtQuerySecurityObject",
    "NtQuerySemaphore",
    "NtQuerySymbolicLinkObject",
    "NtQueryTimer",
    "NtQueryTimerResolution",
    "NtRollbackTransaction",
    "NtSetEvent",
    "NtSetInformationJobObject",
    "NtSetInformationToken",
    "NtSetQuotaInformationFile",
    "NtSetSecurityObject",
    "NtSetTimer",
    "NtSetVolumeInformationFile",
    "NtUnlockFile",
    "NtUnlockVirtualMemory",
    "NtWaitForSingleObject",
    "RtlAbsoluteToSelfRelativeSD",
    "RtlAddAccessAllowedAce",
    "RtlAddAccessAllowedAceEx",
    "RtlAddAccessDeniedAceEx",
    "RtlAppendUnicodeStringToString",
    "RtlAppendUnicodeToString",
    "RtlCheckRegistryKey",
    "RtlConvertSidToUnicodeString",
    "RtlCopySid",
    "RtlCopyUnicodeString",
    "RtlCreateAcl",
    "RtlCreateQueryDebugBuffer",
    "RtlCreateSecurityDescriptor",
    "RtlDeleteElementGenericTable",
    "RtlDestroyQueryDebugBuffer",
    "RtlDowncaseUnicodeString",
    "RtlEnumerateGenericTableWithoutSplaying",
    "RtlEqualPrefixSid",
    "RtlEqualSid",
    "RtlFirstFreeAce",
    "RtlGetAce",
    "RtlGetControlSecurityDescriptor",
    "RtlGetCurrentTransaction",
    "RtlGetDaclSecurityDescriptor",
    "RtlGetGroupSecurityDescriptor",
    "RtlGetNtVersionNumbers",
    "RtlGetOwnerSecurityDescriptor",
    "RtlIdentifierAuthoritySid",
    "RtlInitializeGenericTable",
    "RtlInitializeSid",
    "RtlInsertElementGenericTable",
    "RtlLengthSid",
    "RtlLookupElementGenericTable",
    "RtlPrefixUnicodeString",
    "RtlQueryProcessDebugInformation",
    "RtlQueryRegistryValues",
    "RtlSetControlSecurityDescriptor",
    "RtlSetCurrentDirectory_U",
    "RtlSetCurrentTransaction",
    "RtlSetDaclSecurityDescriptor",
    "RtlSetGroupSecurityDescriptor",
    "RtlSetOwnerSecurityDescriptor",
    "RtlSubAuthorityCountSid",
    "RtlSubAuthoritySid",
    "RtlUnicodeStringToAnsiString",
    "RtlUpcaseUnicodeChar",
    "RtlUpcaseUnicodeString",
    "LdrProcessRelocationBlock",
    "NtCreateDebugObject",
    "NtDebugActiveProcess",
    "NtOpenProcess",
    "NtResumeThread",
    "NtSuspendProcess",
    "NtSuspendThread",
    "RtlDestroyProcessParameters",
    "RtlFindMessage",
    "RtlQueryWnfStateData",
    "RtlUnsubscribeWnfNotificationWaitForCompletion",
    "LdrAccessResource",
    "LdrFindResource_U",
    "LdrGetProcedureAddress",
    "LdrLoadAlternateResourceModule",
    "LdrLoadDll",
    "LdrUnloadAlternateResourceModule",
    "LdrUnloadDll",
    "NtAcceptConnectPort",
    "NtAdjustGroupsToken",
    "NtAlertThread",
    "NtCancelSynchronousIoFile",
    "NtClearEvent",
    "NtConnectPort",
    "NtCreateKeyedEvent",
    "NtCreatePort",
    "NtCreatePrivateNamespace",
    "NtCreateProcessEx",
    "NtCreateThreadEx",
    "NtDeleteValueKey",
    "NtEnumerateKey",
    "NtEnumerateSystemEnvironmentValuesEx",
    "NtEnumerateValueKey",
    "NtFlushInstructionCache",
    "NtGetContextThread",
    "NtGetNextProcess",
    "NtGetNextThread",
    "NtInitiatePowerAction",
    "NtIsProcessInJob",
    "NtLoadDriver",
    "NtLoadKeyEx",
    "NtOpenPrivateNamespace",
    "NtOpenThread",
    "NtPulseEvent",
    "NtQueryDefaultLocale",
    "NtQueryFullAttributesFile",
    "NtQueryInformationAtom",
    "NtQueryMutant",
    "NtQueryOpenSubKeysEx",
    "NtQuerySecurityAttributesToken",
    "NtQuerySystemEnvironmentValueEx",
    "NtQuerySystemInformationEx",
    "NtQueueApcThread",
    "NtQueueApcThreadEx",
    "NtReleaseKeyedEvent",
    "NtReleaseSemaphore",
    "NtRemoveIoCompletion",
    "NtRemoveProcessDebug",
    "NtReplyWaitReceivePort",
    "NtRequestWaitReplyPort",
    "NtResetEvent",
    "NtSetContextThread",
    "NtSetEventBoostPriority",
    "NtSetHighEventPair",
    "NtSetInformationDebugObject",
    "NtSetInformationObject",
    "NtSetLowEventPair",
    "NtSetSystemEnvironmentValueEx",
    "NtSetSystemInformation",
    "NtSetSystemPowerState",
    "NtSetTimerEx",
    "NtShutdownSystem",
    "NtSystemDebugControl",
    "NtTerminateJobObject",
    "NtTerminateThread",
    "NtTestAlert",
    "NtTraceControl",
    "NtUnloadDriver",
    "NtWaitForKeyedEvent",
    "NtWaitForMultipleObjects",
    "RtlAddSIDToBoundaryDescriptor",
    "RtlComputeImportTableHash",
    "RtlCreateBoundaryDescriptor",
    "RtlCreateHeap",
    "RtlCreateProcessParameters",
    "RtlCreateProcessReflection",
    "RtlCreateTimer",
    "RtlCreateTimerQueue",
    "RtlCreateUserProcess",
    "RtlDeleteBoundaryDescriptor",
    "RtlDeleteTimer",
    "RtlDeregisterWaitEx",
    "RtlDestroyHeap",
    "RtlDowncaseUnicodeChar",
    "RtlEncodePointer",
    "RtlExitUserProcess",
    "RtlFirstEntrySList",
    "RtlFormatMessage",
    "RtlGetFullPathName_UEx",
    "RtlGetUnloadEventTraceEx",
    "RtlIpv4AddressToStringExW",
    "RtlIpv4StringToAddressExW",
    "RtlIpv6StringToAddressExW",
    "RtlLcidToLocaleName",
    "RtlLengthSecurityDescriptor",
    "RtlMultiByteToUnicodeN",
    "RtlMultiByteToUnicodeSize",
    "RtlNtStatusToDosErrorNoTeb",
    "RtlNumberOfSetBits",
    "RtlQueryElevationFlags",
    "RtlQueryEnvironmentVariable",
    "RtlQueryHeapInformation",
    "RtlQueryPerformanceFrequency",
    "RtlQueueApcWow64Thread",
    "RtlRaiseStatus",
    "RtlRandomEx",
    "RtlRegisterWait",
    "RtlSelfRelativeToAbsoluteSD2",
    "RtlSetHeapInformation",
    "RtlSetSecurityObject",
    "RtlSizeHeap",
    "RtlStringFromGUID",
    "RtlTimeFieldsToTime",
    "RtlTimeToTimeFields",
    "RtlUTF8ToUnicodeN",
    "RtlUnicodeToUTF8N",
    "RtlUpdateTimer",
    "RtlValidAcl",
    "RtlValidRelativeSecurityDescriptor",
    "RtlValidSecurityDescriptor",
    "TpAllocIoCompletion",
    "TpAllocPool",
    "TpCancelAsyncIoOperation",
    "TpReleaseIoCompletion",
    "TpReleasePool",
    "TpSetPoolMaxThreads",
    "TpSetPoolMinThreads",
    "TpSimpleTryPost",
    "TpStartAsyncIoOperation",
    "TpWaitForIoCompletion",
];

/// Cold-path string dispatch for `ntdll.dll` exports.
pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        "__wine_dbg_get_channel_flags" => wine::handle_get_channel_flags,

        "__wine_dbg_header" => wine::handle_header,

        "__wine_dbg_output" => wine::handle_output,

        "__wine_dbg_strdup" => wine::handle_strdup,

        "_vsnprintf" => wine::handle_vsnprintf,

        // WIE never unloads a module early, so there is no count to raise.
        "ldraddrefdll" => |ctx| ctx.finish(STATUS_SUCCESS),

        "ldrgetdllhandle" => handle_ldr_get_dll_handle,
        "ldrlockloaderlock" => crate::dll_lifecycle::handle_ldr_lock_loader_lock,
        "ldrunlockloaderlock" => crate::dll_lifecycle::handle_ldr_unlock_loader_lock,
        "ntcreatefile" => files::handle_nt_create_file,
        "ntcreatenamedpipefile" => files::handle_nt_create_named_pipe_file,
        "ntopenfile" => files::handle_nt_open_file,
        // STATUS_EAS_NOT_SUPPORTED: no volume here keeps extended attributes.
        "ntseteafile" => |ctx| ctx.finish(0xC000_004F),
        // No class of either is modelled, and callers go on without them.
        "ntquerykey" | "ntsetinformationprocess" => |ctx| ctx.finish(STATUS_INVALID_INFO_CLASS),
        "rtlcapturestackbacktrace" => crate::kernel32::misc::handle_rtl_capture_stack_back_trace,
        "rtlgetlastntstatus" => |ctx| {
            /// `TEB.LastStatusValue` (x64).
            const LAST_STATUS: u64 = 0x1250;
            let teb = ctx.engine.gs_base();
            let status = crate::guest_memory::read_u32(ctx.engine, teb.wrapping_add(LAST_STATUS));
            ctx.finish(u64::from(status.unwrap_or(0)))
        },

        "ldrfindresourcedirectory_u" => resource::handle_ldr_find_resource_directory_u,

        "rtlfindexportedroutinebyname" => handle_rtl_find_exported_routine_by_name,

        "ntclose" | "rtlclosehandle" => handle_nt_close,

        "ntqueryinformationprocess" => handle_nt_query_information_process,

        "ntquerysysteminformation" => handle_nt_query_system_information,

        "ntdelayexecution" => handle_nt_delay_execution,

        "ntqueryperformancecounter" => handle_nt_query_performance_counter,

        "ntallocatevirtualmemory" => handle_nt_allocate_virtual_memory,

        "ntfreevirtualmemory" => handle_nt_free_virtual_memory,

        "ntprotectvirtualmemory" => handle_nt_protect_virtual_memory,

        "ntqueryvirtualmemory" => handle_nt_query_virtual_memory,

        "ntquerysystemtime" => handle_nt_query_system_time,

        "ntterminateprocess" => handle_nt_terminate_process,

        "rtlallocateheap" => |ctx| handle_rtl_heap_forward(ctx, HeapOp::Alloc),

        "rtlfreeheap" => |ctx| handle_rtl_heap_forward(ctx, HeapOp::Free),

        "rtlreallocateheap" => |ctx| handle_rtl_heap_forward(ctx, HeapOp::Realloc),

        "rtlmovememory" | "rtlcopymemory" => handle_rtl_move_memory,

        "rtlzeromemory" => handle_rtl_zero_memory,

        "rtlcomparememory" => handle_rtl_compare_memory,

        "rtlinitunicodestring" => handle_rtl_init_unicode_string,

        "rtlcreateunicodestringfromasciiz" => handle_rtl_create_unicode_string_from_asciiz,

        "rtlfreeunicodestring" => handle_rtl_free_unicode_string,

        "rtlimagentheader" => handle_rtl_image_nt_header,

        "rtlimagedirectoryentrytodata" => handle_rtl_image_directory_entry_to_data,

        "rtlimagervatosection" => handle_rtl_image_rva_to_section,

        "rtlimagervatova" => handle_rtl_image_rva_to_va,

        "rtlinitializecriticalsection" => handle_initialize_critical_section,

        // Wine's PE `kernelbase.dll` reaches the condition variables through
        // their `Rtl*` spellings, the same way it reaches critical sections.
        "rtlinitializeconditionvariable" => handle_initialize_condition_variable,

        "rtlwakeconditionvariable" => handle_wake_condition_variable,

        "rtlwakeallconditionvariable" => handle_wake_all_condition_variable,

        "rtlsleepconditionvariablecs" => handle_sleep_condition_variable_cs,

        "rtlsleepconditionvariablesrw" => handle_sleep_condition_variable_srw,

        "rtlentercriticalsection" => handle_enter_critical_section,

        "rtlleavecriticalsection" => handle_leave_critical_section,

        "rtldeletecriticalsection" => handle_delete_critical_section,

        "rtlgetcurrentpeb" => handle_rtl_get_current_peb,

        "rtlgetcurrentthread" => handle_rtl_get_current_thread,

        "rtlgetversion" => handle_rtl_get_version,
        "versetconditionmask" => crate::kernel32::handle_ver_set_condition_mask,
        "rtlverifyversioninfo" => |ctx| {
            const STATUS_REVISION_MISMATCH: u64 = 0xC000_0059;
            let holds = crate::kernel32::version_info_holds(ctx, 276)?;
            ctx.finish(if holds {
                STATUS_SUCCESS
            } else {
                STATUS_REVISION_MISMATCH
            })
        },
        // No file here is a cloud placeholder, so whether a process sees them as
        // such is always "yes" (`PHCM_EXPOSE_PLACEHOLDERS`), before and after.
        "rtlqueryprocessplaceholdercompatibilitymode"
        | "rtlsetprocessplaceholdercompatibilitymode" => |ctx| ctx.finish(2),

        // Windows exports these from ntdll (CRT teardown imports them there).
        "rtlcapturecontext" => crate::kernel32::context::handle_rtl_capture_context,

        "rtlunwindex" => handle_rtl_unwind_ex,

        // The SEH trio lives in kernel32's own dispatch, which an ntdll import
        // could not reach before; route the name to that one implementation.
        "rtlunwind" => crate::kernel32::handle_rtl_unwind,

        "rtlvirtualunwind" => crate::kernel32::context::handle_rtl_virtual_unwind,

        "rtlrestorecontext" => crate::kernel32::context::handle_rtl_restore_context,

        "rtladdgrowablefunctiontable" => {
            crate::kernel32::context::handle_rtl_add_growable_function_table
        }

        "rtlgrowfunctiontable" => crate::kernel32::context::handle_rtl_grow_function_table,

        "rtldeletegrowablefunctiontable" => crate::kernel32::handle_rtl_delete_function_table,

        "rtllookupfunctionentry" => crate::kernel32::handle_rtl_lookup_function_entry,

        "rtlpctofileheader" => crate::kernel32::handle_rtl_pc_to_file_header,

        "rtlvirtualunwind2" => nt_io::handle_rtl_virtual_unwind2,

        // The NT key surface (combase / ole32) — WIE's registry behind an
        // NTSTATUS return.
        "ntcreatekey" => registry::handle_nt_create_key,

        "ntopenkey" => registry::handle_nt_open_key,

        "ntdeletekey" => registry::handle_nt_delete_key,

        "ntcreatesection" => compat::create_section,
        "ntduplicateobject" => compat::duplicate_object,
        "ntmapviewofsection" => compat::map_view_of_section,
        "ntopendirectoryobject" => |ctx| ctx.finish(STATUS_OBJECT_NAME_NOT_FOUND),
        "ntopenkeyex" => registry::handle_nt_open_key,
        "ntquerydirectoryobject" => |ctx| ctx.finish(STATUS_INVALID_HANDLE),
        "ntqueryvaluekey" => registry::handle_nt_query_value_key,
        "ntreadvirtualmemory" => compat::read_virtual_memory,
        "ntsetvaluekey" => registry::handle_nt_set_value_key,
        "ntunmapviewofsection" => compat::unmap_view_of_section,
        "ntwritevirtualmemory" => compat::write_virtual_memory,
        "rtlacquiresrwlockexclusive" => crate::kernel32::handle_acquire_srw_lock_exclusive,
        "rtlacquiresrwlockshared" => crate::kernel32::handle_acquire_srw_lock_shared,
        "rtladdfunctiontable" => crate::kernel32::handle_rtl_add_function_table,
        "rtlansistringtounicodestring" => compat::ansi_string_to_unicode_string,
        "rtlcompareunicodestring" => compat::compare_unicode_string,
        "rtlduplicateunicodestring" => compat::duplicate_unicode_string,
        "rtlequalunicodestring" => compat::equal_unicode_string,
        "rtlformatcurrentuserkeypath" => compat::format_current_user_key_path,
        "rtlgetlastwin32error" => crate::kernel32::misc::handle_get_last_error,
        "rtlinitansistring" => compat::init_ansi_string,
        "rtlinitializesrwlock" => crate::kernel32::handle_initialize_srw_lock,
        "rtlqueryperformancecounter" => crate::kernel32::misc::handle_query_performance_counter,
        "rtlreleasesrwlockexclusive" => crate::kernel32::handle_release_srw_lock_exclusive,
        "rtlreleasesrwlockshared" => crate::kernel32::handle_release_srw_lock_shared,
        "rtlrunonceexecuteonce" => crate::kernel32::init_once::handle_init_once_execute_once,
        "rtlrunonceinitialize" => crate::kernel32::init_once::handle_init_once_initialize,
        "rtlsetlastwin32error" => crate::kernel32::misc::handle_set_last_error,
        "rtltryacquiresrwlockexclusive" => crate::kernel32::handle_try_acquire_srw_lock_exclusive,
        "rtltryacquiresrwlockshared" => crate::kernel32::handle_try_acquire_srw_lock_shared,

        // `ERROR_FILE_NOT_FOUND`: macOS has no Windows power schemes.
        "powergetactivescheme" | "powerreadacvalue" | "powerreaddcvalue" => |ctx| ctx.finish(2),

        "ntpowerinformation" => power::handle_nt_power_information,

        // The NT file / thread / object calls: forwarded where a kernel32
        // handler has the same semantics, `STATUS_NOT_IMPLEMENTED` otherwise.
        "ntreadfile" => nt_io::handle_nt_read_file,

        "ntwritefile" => nt_io::handle_nt_write_file,

        // The two `powrprof` exports `api-ms-win-power-base-l1-1-0.dll`
        // publishes. Chromium delay-loads that set during startup (a platform
        // role, then the power levels), so both have to answer.
        "callntpowerinformation" => power::handle_call_nt_power_information,

        "powerdetermineplatformroleex" => power::handle_power_determine_platform_role_ex,

        "ntqueryinformationfile" => nt_io::handle_nt_query_information_file,

        "ntfscontrolfile" => nt_io::handle_nt_fs_control_file,

        "ntdeviceiocontrolfile" => nt_io::handle_nt_device_io_control_file,

        "ntsetinformationfile" => nt_io::handle_nt_set_information_file,

        "ntquerydirectoryfile" => nt_io::handle_nt_query_directory_file,

        "ntqueryvolumeinformationfile" => nt_io::handle_nt_query_volume_information_file,

        "ntcanceliofileex" => nt_io::handle_nt_cancel_io_file_ex,

        "ntqueryinformationthread" => nt_io::handle_nt_query_information_thread,

        "ntqueryobject" => nt_io::handle_nt_query_object,

        "ntquerysection" => handle_nt_query_section,

        // The CRT / string / time helpers the Wine PE DLLs import.
        "rtlntstatustodoserror" => rtl::handle_rtl_nt_status_to_dos_error,

        "rtlinitializebitmap" => rtl::handle_rtl_initialize_bit_map,

        "rtlsetbits" => rtl::handle_rtl_set_bits,

        "rtlclearbits" => rtl::handle_rtl_clear_bits,

        "rtlfindclearbitsandset" => rtl::handle_rtl_find_clear_bits_and_set,

        // kernel32 forwards its names to these.
        "rtlinitializeslisthead" => crate::kernel32::handle_initialize_slist_head,
        "rtlinterlockedflushslist" => crate::kernel32::handle_interlocked_flush_slist,
        "rtlinterlockedpopentryslist" => crate::kernel32::handle_interlocked_pop_entry_slist,
        "rtlinterlockedpushentryslist" => crate::kernel32::handle_interlocked_push_entry_slist,
        "rtlquerydepthslist" => crate::kernel32::handle_query_depth_slist,

        // No kernel debugger listens.
        "dbgprintex" => |ctx| ctx.finish(STATUS_SUCCESS),

        "rtlarebitsclear" => rtl::handle_rtl_are_bits_clear,

        "rtlarebitsset" => rtl::handle_rtl_are_bits_set,

        "rtltimetosecondssince1970" => rtl::handle_rtl_time_to_seconds_since1970,

        "rtlcomputecrc32" => rtl::handle_rtl_compute_crc32,

        "rtlrandom" => rtl::handle_rtl_random,

        "rtlguidfromstring" => rtl::handle_rtl_guid_from_string,

        "rtliscurrentprocess" => rtl::handle_rtl_is_current_process,

        "rtlistextunicode" => rtl::handle_rtl_is_text_unicode,

        "rtlunicodetomultibyten" => rtl::handle_rtl_unicode_to_multi_byte_n,

        "rtlunicodetomultibytesize" => rtl::handle_rtl_unicode_to_multi_byte_size,

        // The RTL environment-block family (`userenv` builds its block here).
        "rtlcreateenvironment" => env::handle_rtl_create_environment,

        "rtldestroyenvironment" => env::handle_rtl_destroy_environment,

        "rtlqueryenvironmentvariable_u" => env::handle_rtl_query_environment_variable_u,

        "rtlsetenvironmentvariable" => env::handle_rtl_set_environment_variable,

        "rtlexpandenvironmentstrings_u" => env::handle_rtl_expand_environment_strings_u,

        "rtliscriticalsectionlockedbythread" => {
            rtl::handle_rtl_is_critical_section_locked_by_thread
        }

        "rtldospathnametontpathname_u" => rtl::handle_rtl_dos_path_name_to_nt_path_name_u,

        "rtldospathnametontpathname_u_withstatus" => {
            rtl::handle_rtl_dos_path_name_to_nt_path_name_u_with_status
        }

        "rtlipv6stringtoaddressw" => rtl::handle_rtl_ipv6_string_to_address_w,

        "rtlipv6addresstostringexw" => rtl::handle_rtl_ipv6_address_to_string_ex_w,

        "rtlwaitonaddress" => rtl::handle_rtl_wait_on_address,

        "rtlwakeaddresssingle" => rtl::handle_rtl_wake_address_single,

        "wine_get_build_id" => rtl::handle_wine_get_build_id,

        "wine_get_host_version" => rtl::handle_wine_get_host_version,

        // The CRT's non-local jump pair, against the x64 `_JUMP_BUFFER`.
        "_setjmp" | "_setjmpex" => rtl::handle_setjmp,

        "longjmp" => rtl::handle_longjmp,

        "ntresumeprocess"
        | "ntsuspendprocess"
        | "ntsetinformationthread"
        | "rtlactivateactivationcontextunsafefast"
        | "rtldeactivateactivationcontextunsafefast"
        | "rtldestroyprocessparameters"
        | "rtlreleaseactivationcontext"
        | "rtlsubscribewnfstatechangenotification"
        | "rtlunsubscribewnfstatechangenotification"
        | "rtlunsubscribewnfnotificationwaitforcompletion" => |ctx| ctx.finish(STATUS_SUCCESS),

        "ntresumethread" | "ntsuspendthread" => |ctx| {
            let prev_count_out = ctx.engine.read_rdx()?;
            if prev_count_out != 0 {
                crate::guest_memory::write_u32(ctx.engine, prev_count_out, 0)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "ntopenprocess" => |ctx| {
            let handle_out = ctx.engine.read_rcx()?;
            let client_id = ctx.engine.read_r9()?;
            if handle_out == 0 {
                return ctx.finish(0xC000_000D); // STATUS_INVALID_PARAMETER
            }
            let pid = if client_id != 0 {
                crate::guest_memory::read_u64(ctx.engine, client_id)?
            } else {
                0
            };
            if pid == 0 || pid == u64::from(ctx.state.process.process_id) {
                crate::guest_memory::write_u64(ctx.engine, handle_out, u64::MAX)?;
                ctx.finish(STATUS_SUCCESS)
            } else {
                ctx.finish(0xC000_0022) // STATUS_ACCESS_DENIED
            }
        },

        "ldrprocessrelocationblock" => |ctx| {
            let count = ctx.engine.read_rdx()? & 0xffff_ffff;
            let entries = ctx.engine.read_r8()?;
            ctx.finish(entries.wrapping_add(count.wrapping_mul(2)))
        },

        "rtlfindmessage" => |ctx| ctx.finish(0xC000_0109), // STATUS_MESSAGE_NOT_FOUND

        "rtlquerywnfstatedata" => |ctx| {
            let stamp_out = crate::win64_args::arg(ctx.engine, 3)?;
            let size_inout = crate::win64_args::arg(ctx.engine, 5)?;
            if stamp_out != 0 {
                crate::guest_memory::write_u32(ctx.engine, stamp_out, 0)?;
            }
            if size_inout != 0 {
                crate::guest_memory::write_u32(ctx.engine, size_inout, 0)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlgetdevicefamilyinfoenum" => |ctx| {
            let uap_out = ctx.engine.read_rcx()?;
            let dev_form_out = ctx.engine.read_rdx()?;
            let form_out = ctx.engine.read_r8()?;
            if uap_out != 0 {
                crate::guest_memory::write_u64(ctx.engine, uap_out, 0)?;
            }
            if dev_form_out != 0 {
                crate::guest_memory::write_u32(ctx.engine, dev_form_out, 3)?; // DEVICEFAMILYINFOENUM_DESKTOP
            }
            if form_out != 0 {
                crate::guest_memory::write_u32(ctx.engine, form_out, 0)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlismultisessionsku" | "dbgprompt" | "alpcgetmessageattribute" => |ctx| ctx.finish(0),

        "ntcreatewaitcompletionpacket" => |ctx| {
            static NEXT_PACKET: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0x0000_0000_6A00_0001);
            let handle_out = ctx.engine.read_rcx()?;
            if handle_out == 0 {
                return ctx.finish(0xC000_000D); // STATUS_INVALID_PARAMETER
            }
            let handle = NEXT_PACKET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::guest_memory::write_u64(ctx.engine, handle_out, handle)?;
            ctx.finish(STATUS_SUCCESS)
        },

        "ntassociatewaitcompletionpacket" => |ctx| {
            let already_signaled_out = crate::win64_args::arg(ctx.engine, 7)?;
            if already_signaled_out != 0 {
                crate::guest_memory::write_u8(ctx.engine, already_signaled_out, 0)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "ntcancelwaitcompletionpacket" => |ctx| ctx.finish(STATUS_SUCCESS),

        "alpcinitializemessageattribute"
        | "ntallocatereserveobject"
        | "ntalpcacceptconnectport"
        | "ntalpcconnectport"
        | "ntalpccreateport"
        | "ntalpcdisconnectport"
        | "ntalpcimpersonateclientofport"
        | "ntalpcqueryinformation"
        | "ntalpcsendwaitreceiveport"
        | "ntcreateiocompletion"
        | "ntcreatedebugobject"
        | "ntdebugactiveprocess"
        | "ntquerywnfstatedata"
        | "ntremoveiocompletionex"
        | "ntsetiocompletionex"
        | "rtlqueryinformationactiveactivationcontext" => {
            |ctx| ctx.finish(0xC000_0002) // STATUS_NOT_IMPLEMENTED
        }

        "rtlipv4addresstostringexa" => |ctx| {
            let addr_ptr = ctx.engine.read_rcx()?;
            let port = u16::from_be(u16::try_from(ctx.engine.read_rdx()? & 0xFFFF).unwrap_or(0));
            let buf_ptr = ctx.engine.read_r8()?;
            let len_ptr = ctx.engine.read_r9()?;
            if addr_ptr == 0 || len_ptr == 0 {
                return ctx.finish(0xC000_000D); // STATUS_INVALID_PARAMETER
            }
            let mut octets = [0u8; 4];
            ctx.engine.mem_read(addr_ptr, &mut octets)?;
            let ip = std::net::Ipv4Addr::from(octets);
            let s = if port != 0 {
                format!("{ip}:{port}")
            } else {
                ip.to_string()
            };
            let needed = u32::try_from(s.len().saturating_add(1)).unwrap_or(u32::MAX);
            let cap = crate::guest_memory::read_u32(ctx.engine, len_ptr)?;
            crate::guest_memory::write_u32(ctx.engine, len_ptr, needed)?;
            if buf_ptr == 0 || cap < needed {
                return ctx.finish(0xC000_0023); // STATUS_BUFFER_TOO_SMALL
            }
            let mut bytes = s.into_bytes();
            bytes.push(0);
            ctx.engine.mem_write(buf_ptr, &bytes)?;
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlipv6addresstostringexa" => |ctx| {
            let addr_ptr = ctx.engine.read_rcx()?;
            let _scope = ctx.engine.read_rdx()?;
            let port = u16::from_be(u16::try_from(ctx.engine.read_r8()? & 0xFFFF).unwrap_or(0));
            let buf_ptr = ctx.engine.read_r9()?;
            let len_ptr = crate::win64_args::arg(ctx.engine, 4)?;
            if addr_ptr == 0 || len_ptr == 0 {
                return ctx.finish(0xC000_000D); // STATUS_INVALID_PARAMETER
            }
            let mut octets = [0u8; 16];
            ctx.engine.mem_read(addr_ptr, &mut octets)?;
            let ip = std::net::Ipv6Addr::from(octets);
            let s = if port != 0 {
                format!("[{ip}]:{port}")
            } else {
                ip.to_string()
            };
            let needed = u32::try_from(s.len().saturating_add(1)).unwrap_or(u32::MAX);
            let cap = crate::guest_memory::read_u32(ctx.engine, len_ptr)?;
            crate::guest_memory::write_u32(ctx.engine, len_ptr, needed)?;
            if buf_ptr == 0 || cap < needed {
                return ctx.finish(0xC000_0023); // STATUS_BUFFER_TOO_SMALL
            }
            let mut bytes = s.into_bytes();
            bytes.push(0);
            ctx.engine.mem_write(buf_ptr, &bytes)?;
            ctx.finish(STATUS_SUCCESS)
        },

        "dbgbreakpoint"
        | "ntcanceltimer"
        | "ntflushbuffersfile"
        | "ntlockvirtualmemory"
        | "ntsetevent"
        | "ntunlockvirtualmemory"
        | "ntwaitforsingleobject"
        | "rtldestroyquerydebugbuffer" => |ctx| ctx.finish(STATUS_SUCCESS),

        "rtlgetntversionnumbers" => |ctx| {
            let major = ctx.engine.read_rcx()?;
            let minor = ctx.engine.read_rdx()?;
            let build = ctx.engine.read_r8()?;
            if major != 0 {
                crate::guest_memory::write_u32(ctx.engine, major, 10)?;
            }
            if minor != 0 {
                crate::guest_memory::write_u32(ctx.engine, minor, 0)?;
            }
            if build != 0 {
                crate::guest_memory::write_u32(ctx.engine, build, 0xF000_0000 | 19045)?;
            }
            ctx.finish(0)
        },

        "ntquerytimerresolution" => |ctx| {
            let min = ctx.engine.read_rcx()?;
            let max = ctx.engine.read_rdx()?;
            let cur = ctx.engine.read_r8()?;
            if min != 0 {
                crate::guest_memory::write_u32(ctx.engine, min, 156_250)?;
            }
            if max != 0 {
                crate::guest_memory::write_u32(ctx.engine, max, 5_000)?;
            }
            if cur != 0 {
                crate::guest_memory::write_u32(ctx.engine, cur, 10_000)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlupcaseunicodechar" => |ctx| {
            let ch = u32::try_from(ctx.engine.read_rcx()? & 0xFFFF).unwrap_or(0);
            let up = char::from_u32(ch).map_or(ch, |c| u32::from(c.to_ascii_uppercase()));
            ctx.finish(u64::from(up & 0xFFFF))
        },

        "rtldowncaseunicodechar" => |ctx| {
            let ch = u32::try_from(ctx.engine.read_rcx()? & 0xFFFF).unwrap_or(0);
            let down = char::from_u32(ch).map_or(ch, |c| u32::from(c.to_ascii_lowercase()));
            ctx.finish(u64::from(down & 0xFFFF))
        },

        "rtlencodepointer" => |ctx| {
            let ptr = ctx.engine.read_rcx()?;
            ctx.finish(ptr)
        },

        "rtlexituserprocess" => |ctx| {
            let code = u32::try_from(ctx.engine.read_rcx()? & 0xFFFF_FFFF).unwrap_or(0);
            Err(crate::WinApiControlSignal::TerminateProcess { code }.into())
        },
        "rtlntstatustodoserrornoteb" => handle_rtl_nt_status_to_dos_error,
        "rtlqueryperformancefrequency" => crate::kernel32::handle_query_performance_frequency,
        "rtlsizeheap" => crate::kernel32::heap::handle_heap_size,

        "rtlcreateheap" => |ctx| ctx.finish(0x0000_0000_1000_0000),
        "rtldestroyheap" => |ctx| ctx.finish(0),

        "rtlvalidacl" | "rtlvalidrelativesecuritydescriptor" | "rtlvalidsecuritydescriptor" => {
            |ctx| {
                let ptr = ctx.engine.read_rcx()?;
                ctx.finish(u64::from(ptr != 0))
            }
        }

        "rtllengthsecuritydescriptor" => |ctx| {
            let ptr = ctx.engine.read_rcx()?;
            ctx.finish(if ptr != 0 { 20 } else { 0 })
        },

        "rtlqueryelevationflags" => |ctx| {
            let out = ctx.engine.read_rcx()?;
            if out != 0 {
                crate::guest_memory::write_u32(ctx.engine, out, 0)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "ntquerydefaultlocale" => |ctx| {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                crate::guest_memory::write_u32(ctx.engine, out, 0x0409)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlrandomex" => |ctx| {
            let seed_va = ctx.engine.read_rcx()?;
            if seed_va == 0 {
                return ctx.finish(0);
            }
            let seed = crate::guest_memory::read_u32(ctx.engine, seed_va)?;
            let next = seed.wrapping_mul(0x07FF_FFED).wrapping_add(0x7FFF_FFC3) & 0x7FFF_FFFF;
            crate::guest_memory::write_u32(ctx.engine, seed_va, next)?;
            ctx.finish(u64::from(next))
        },

        "tpallocpool" | "tpallociocompletion" => |ctx| {
            let out = ctx.engine.read_rcx()?;
            if out != 0 {
                crate::guest_memory::write_u64(ctx.engine, out, 1)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlmultibytetounicodesize" => |ctx| {
            let out = ctx.engine.read_rcx()?;
            let mb_len = u32::try_from(ctx.engine.read_r8()? & 0xFFFF_FFFF).unwrap_or(0);
            if out != 0 {
                crate::guest_memory::write_u32(ctx.engine, out, mb_len.saturating_mul(2))?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlmultibytetounicoden" | "rtlutf8tounicoden" => |ctx| {
            let dst = ctx.engine.read_rcx()?;
            let max_dst = usize::try_from(ctx.engine.read_rdx()? & 0xFFFF_FFFF).unwrap_or(0);
            let out_len = ctx.engine.read_r8()?;
            let src = ctx.engine.read_r9()?;
            let src_len = usize::try_from(arg(ctx.engine, 4)? & 0xFFFF_FFFF).unwrap_or(0);
            let mut input = vec![0_u8; src_len.min(0x10_0000)];
            if !input.is_empty() && src != 0 {
                ctx.engine.mem_read(src, &mut input)?;
            }
            let text = String::from_utf8_lossy(&input);
            let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let copy_len = wide.len().min(max_dst & !1);
            if dst != 0 && copy_len > 0 {
                if let Some(slice) = wide.get(..copy_len) {
                    ctx.engine.mem_write(dst, slice)?;
                }
            }
            if out_len != 0 {
                let reported =
                    u32::try_from(if dst == 0 { wide.len() } else { copy_len }).unwrap_or(u32::MAX);
                crate::guest_memory::write_u32(ctx.engine, out_len, reported)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlunicodetoutf8n" => |ctx| {
            let dst = ctx.engine.read_rcx()?;
            let max_dst = usize::try_from(ctx.engine.read_rdx()? & 0xFFFF_FFFF).unwrap_or(0);
            let out_len = ctx.engine.read_r8()?;
            let src = ctx.engine.read_r9()?;
            let src_bytes = usize::try_from(arg(ctx.engine, 4)? & 0xFFFF_FFFF).unwrap_or(0);
            let mut raw = vec![0_u8; (src_bytes & !1).min(0x10_0000)];
            if !raw.is_empty() && src != 0 {
                ctx.engine.mem_read(src, &mut raw)?;
            }
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| {
                    let b0 = c.first().copied().unwrap_or(0);
                    let b1 = c.get(1).copied().unwrap_or(0);
                    u16::from_le_bytes([b0, b1])
                })
                .collect();
            let utf8 = String::from_utf16_lossy(&units).into_bytes();
            let copy_len = utf8.len().min(max_dst);
            if dst != 0 && copy_len > 0 {
                if let Some(slice) = utf8.get(..copy_len) {
                    ctx.engine.mem_write(dst, slice)?;
                }
            }
            if out_len != 0 {
                let reported =
                    u32::try_from(if dst == 0 { utf8.len() } else { copy_len }).unwrap_or(u32::MAX);
                crate::guest_memory::write_u32(ctx.engine, out_len, reported)?;
            }
            ctx.finish(STATUS_SUCCESS)
        },

        "rtlfirstentryslist" | "rtlnumberofsetbits" => |ctx| ctx.finish(0),

        "ldrunloadalternateresourcemodule"
        | "ldrunloaddll"
        | "ntalertthread"
        | "ntcancelsynchronousiofile"
        | "ntclearevent"
        | "ntflushinstructioncache"
        | "ntpulseevent"
        | "ntreleasekeyedevent"
        | "ntreleasesemaphore"
        | "ntremoveprocessdebug"
        | "ntresetevent"
        | "ntseteventboostpriority"
        | "ntsethigheventpair"
        | "ntsetinformationdebugobject"
        | "ntsetinformationobject"
        | "ntsetloweventpair"
        | "ntterminatejobobject"
        | "ntterminatethread"
        | "nttestalert"
        | "rtldeleteboundarydescriptor"
        | "rtldeletetimer"
        | "rtlderegisterwaitex"
        | "rtlsetheapinformation"
        | "rtlupdatetimer"
        | "tpcancelasynciooperation"
        | "tpreleaseiocompletion"
        | "tpreleasepool"
        | "tpsetpoolmaxthreads"
        | "tpsetpoolminthreads"
        | "tpstartasynciooperation"
        | "tpwaitforiocompletion" => |ctx| ctx.finish(STATUS_SUCCESS),

        "rtlsetcurrenttransaction" => |ctx| ctx.finish(1),

        "rtlcreatequerydebugbuffer"
        | "rtldeleteelementgenerictable"
        | "rtlenumerategenerictablewithoutsplaying"
        | "rtlequalprefixsid"
        | "rtlequalsid"
        | "rtlfirstfreeace"
        | "rtlgetcurrenttransaction"
        | "rtlinitializegenerictable"
        | "rtlinsertelementgenerictable"
        | "rtllookupelementgenerictable"
        | "rtlprefixunicodestring" => |ctx| ctx.finish(0),

        "rtlcopysid" => crate::advapi32::handle_copy_sid,
        "rtllengthsid" => crate::advapi32::handle_get_length_sid,
        "rtlsubauthoritycountsid" => crate::advapi32::handle_get_sid_sub_authority_count,
        "rtlsubauthoritysid" => crate::advapi32::handle_get_sid_sub_authority,
        "rtlidentifierauthoritysid" => |ctx| {
            let sid = ctx.engine.read_rcx()?;
            ctx.finish(sid.wrapping_add(2))
        },

        "ntaccesscheck"
        | "ntadjustprivilegestoken"
        | "ntallocatelocallyuniqueid"
        | "ntassignprocesstojobobject"
        | "ntcommittransaction"
        | "ntcreatedirectoryobject"
        | "ntcreateevent"
        | "ntcreatejobobject"
        | "ntcreatemutant"
        | "ntcreatesemaphore"
        | "ntcreatesymboliclinkobject"
        | "ntcreatetimer"
        | "ntcreatetransaction"
        | "ntduplicatetoken"
        | "ntlockfile"
        | "ntopenevent"
        | "ntopenjobobject"
        | "ntopenmutant"
        | "ntopenprocesstoken"
        | "ntopensection"
        | "ntopensemaphore"
        | "ntopensymboliclinkobject"
        | "ntopenthreadtoken"
        | "ntprivilegecheck"
        | "ntqueryattributesfile"
        | "ntqueryeafile"
        | "ntqueryevent"
        | "ntqueryinformationjobobject"
        | "ntqueryinformationtoken"
        | "ntqueryquotainformationfile"
        | "ntquerysecurityobject"
        | "ntquerysemaphore"
        | "ntquerysymboliclinkobject"
        | "ntquerytimer"
        | "ntrollbacktransaction"
        | "ntsetinformationjobobject"
        | "ntsetinformationtoken"
        | "ntsetquotainformationfile"
        | "ntsetsecurityobject"
        | "ntsettimer"
        | "ntsetvolumeinformationfile"
        | "ntunlockfile"
        | "rtlabsolutetoselfrelativesd"
        | "rtladdaccessallowedace"
        | "rtladdaccessallowedaceex"
        | "rtladdaccessdeniedaceex"
        | "rtlappendunicodestringtostring"
        | "rtlappendunicodetostring"
        | "rtlcheckregistrykey"
        | "rtlconvertsidtounicodestring"
        | "rtlcopyunicodestring"
        | "rtlcreateacl"
        | "rtlcreatesecuritydescriptor"
        | "rtldowncaseunicodestring"
        | "rtlgetace"
        | "rtlgetcontrolsecuritydescriptor"
        | "rtlgetdaclsecuritydescriptor"
        | "rtlgetgroupsecuritydescriptor"
        | "rtlgetownersecuritydescriptor"
        | "rtlinitializesid"
        | "rtlqueryprocessdebuginformation"
        | "rtlqueryregistryvalues"
        | "rtlsetcontrolsecuritydescriptor"
        | "rtlsetcurrentdirectory_u"
        | "rtlsetdaclsecuritydescriptor"
        | "rtlsetgroupsecuritydescriptor"
        | "rtlsetownersecuritydescriptor"
        | "rtlunicodestringtoansistring"
        | "rtlupcaseunicodestring"
        | "ldraccessresource"
        | "ldrfindresource_u"
        | "ldrgetprocedureaddress"
        | "ldrloadalternateresourcemodule"
        | "ldrloaddll"
        | "ntacceptconnectport"
        | "ntadjustgroupstoken"
        | "ntconnectport"
        | "ntcreatekeyedevent"
        | "ntcreateport"
        | "ntcreateprivatenamespace"
        | "ntcreateprocessex"
        | "ntcreatethreadex"
        | "ntdeletevaluekey"
        | "ntenumeratekey"
        | "ntenumeratesystemenvironmentvaluesex"
        | "ntenumeratevaluekey"
        | "ntgetcontextthread"
        | "ntgetnextprocess"
        | "ntgetnextthread"
        | "ntinitiatepoweraction"
        | "ntisprocessinjob"
        | "ntloaddriver"
        | "ntloadkeyex"
        | "ntopenprivatenamespace"
        | "ntopenthread"
        | "ntqueryfullattributesfile"
        | "ntqueryinformationatom"
        | "ntquerymutant"
        | "ntqueryopensubkeysex"
        | "ntquerysecurityattributestoken"
        | "ntquerysystemenvironmentvalueex"
        | "ntquerysysteminformationex"
        | "ntqueueapcthread"
        | "ntqueueapcthreadex"
        | "ntremoveiocompletion"
        | "ntreplywaitreceiveport"
        | "ntrequestwaitreplyport"
        | "ntsetcontextthread"
        | "ntsetsystemenvironmentvalueex"
        | "ntsetsysteminformation"
        | "ntsetsystempowerstate"
        | "ntsettimerex"
        | "ntshutdownsystem"
        | "ntsystemdebugcontrol"
        | "nttracecontrol"
        | "ntunloaddriver"
        | "ntwaitforkeyedevent"
        | "ntwaitformultipleobjects"
        | "rtladdsidtoboundarydescriptor"
        | "rtlcomputeimporttablehash"
        | "rtlcreateboundarydescriptor"
        | "rtlcreateprocessparameters"
        | "rtlcreateprocessreflection"
        | "rtlcreatetimer"
        | "rtlcreatetimerqueue"
        | "rtlcreateuserprocess"
        | "rtlformatmessage"
        | "rtlgetfullpathname_uex"
        | "rtlgetunloadeventtraceex"
        | "rtlipv4addresstostringexw"
        | "rtlipv4stringtoaddressexw"
        | "rtlipv6stringtoaddressexw"
        | "rtllcidtolocalename"
        | "rtlqueryenvironmentvariable"
        | "rtlqueryheapinformation"
        | "rtlqueueapcwow64thread"
        | "rtlraisestatus"
        | "rtlregisterwait"
        | "rtlselfrelativetoabsolutesd2"
        | "rtlsetsecurityobject"
        | "rtlstringfromguid"
        | "rtltimefieldstotime"
        | "rtltimetotimefields"
        | "tpsimpletrypost" => |ctx| ctx.finish(0xC000_0002),

        _ => return None,
    };
    Some(handler)
}

#[cfg(test)]
pub fn dispatch_ntdll(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::run(ctx, soft_handler(name))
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
    "NtImpersonateAnonymousToken",
    "NtOpenProcessTokenEx",
    "NtOpenThreadTokenEx",
    "NtSignalAndWaitForSingleObject",
    "NtWow64QueryInformationProcess64",
    "NtWow64ReadVirtualMemory64",
];

/// Handles `NtClose` / `RtlCloseHandle` — `CloseHandle` teardown with an
/// NTSTATUS return (`STATUS_SUCCESS` / `STATUS_INVALID_HANDLE`).
fn handle_nt_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    if handle == 0 || handle == INVALID_HANDLE_VALUE {
        return ctx.finish(STATUS_INVALID_HANDLE);
    }
    // Handles in no table are accepted, as `CloseHandle` accepts them.
    let _known = crate::handle_table::close(Some(&mut *ctx.engine), ctx.state, handle);
    ctx.finish(STATUS_SUCCESS)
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
    let process_handle = engine.read_rcx()?;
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
    let own = &ctx.state.process;
    let (process_id, parent_process_id) =
        match crate::kernel32::other_process(ctx.state, process_handle) {
            Some(other) => {
                let parent = other.facts.get().map_or(0, |facts| facts.parent_pid);
                (u64::from(other.pid), u64::from(parent))
            }
            None => (u64::from(own.process_id), u64::from(own.parent_process_id)),
        };
    let mut buf = [0_u8; 48];
    buf[0..4].copy_from_slice(&crate::STILL_ACTIVE.to_le_bytes());
    buf[8..16].copy_from_slice(&peb_base.to_le_bytes()); // PebBaseAddress
    buf[16..24].copy_from_slice(&crate::kernel32::processor_mask().to_le_bytes()); // AffinityMask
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

/// `SystemProcessInformation`.
const SYSTEM_PROCESS_INFORMATION: u64 = 5;

/// Handles `NtQuerySystemInformation`: `SystemBasicInformation` (class 0) and
/// `SystemProcessInformation`; other classes → `STATUS_INVALID_INFO_CLASS`.
fn handle_nt_query_system_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let info_class = engine.read_rcx()? & 0xffff_ffff;
    let info_va = engine.read_rdx()?;
    let info_len = engine.read_r8()? & 0xffff_ffff;
    let return_len_va = engine.read_r9()?;

    if info_class == SYSTEM_PROCESS_INFORMATION {
        let records = crate::kernel32::system_process_information(info_va);
        if return_len_va != 0 {
            write_guest_u32(engine, return_len_va, u32::try_from(records.len())?)?;
        }
        if info_va == 0 || info_len < u64::try_from(records.len())? {
            return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
        }
        engine
            .mem_write(info_va, &records)
            .context("failed to write SYSTEM_PROCESS_INFORMATION")?;
        return ctx.finish(STATUS_SUCCESS);
    }
    if info_class != 0 {
        return ctx.finish(STATUS_INVALID_INFO_CLASS);
    }
    if info_va == 0 || info_len < SBI_SIZE {
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }
    // Processors as in GetSystemInfo. 4 GiB physical memory → 0x10_0000 pages.
    let mut buf = [0_u8; 56];
    buf[8..12].copy_from_slice(&PAGE_SIZE.to_le_bytes());
    buf[12..16].copy_from_slice(&0x10_0000_u32.to_le_bytes());
    buf[24..28].copy_from_slice(&ALLOCATION_GRANULARITY.to_le_bytes());
    buf[28..36].copy_from_slice(&MIN_USER_MODE_ADDRESS.to_le_bytes());
    buf[36..44].copy_from_slice(&MAX_USER_MODE_ADDRESS.to_le_bytes());
    buf[44..52].copy_from_slice(&crate::kernel32::processor_mask().to_le_bytes()); // ActiveProcessorsAffinityMask
    buf[52] = u8::try_from(crate::kernel32::processor_count())?; // NumberOfProcessors (CCHAR)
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
    let process = engine.read_rcx()?;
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

    let op = RemoteMemoryOp::Alloc {
        addr: base,
        size: size_usize,
        alloc_type,
        protect,
    };
    if let Some(answer) = in_other_process(ctx, process, op)? {
        write_guest_u64(&mut *ctx.engine, base_ptr, answer.return_value)?;
        return compat::with_status(ctx, answer);
    }
    let engine = &mut *ctx.engine;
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
    let process = engine.read_rcx()?;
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

    let op = RemoteMemoryOp::Free {
        addr: base,
        size: size_usize,
        free_type,
    };
    if let Some(answer) = in_other_process(ctx, process, op)? {
        return compat::with_status(ctx, answer);
    }
    let engine = &mut *ctx.engine;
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
    let process = engine.read_rcx()?;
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

    let op = RemoteMemoryOp::Protect {
        addr: base,
        size: size_usize,
        new_protect,
        old_protect_va: old_protect_ptr,
    };
    if let Some(answer) = in_other_process(ctx, process, op)? {
        return compat::with_status(ctx, answer);
    }
    let engine = &mut *ctx.engine;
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
    let process = engine.read_rcx()?;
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
    let op = RemoteMemoryOp::Query {
        addr: address,
        info_va,
    };
    if let Some(answer) = in_other_process(ctx, process, op)? {
        return compat::with_status(ctx, answer);
    }
    let engine = &mut *ctx.engine;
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

mod compat;
pub(crate) mod env;
pub(crate) use rtl::handle_rtl_nt_status_to_dos_error;

mod files;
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
