//! KERNEL32 handlers: process/thread, console, file I/O, string, and
//! sync APIs plus the fake process/time constants. Submodules split handlers
//! by concern; this file re-exports the shared guest-memory/string helpers.

pub(crate) use crate::guest_memory::{
    checked_address, read_u16, read_u32, read_u64, write_u16 as write_guest_u16,
    write_u32 as write_guest_u32, write_u64 as write_guest_u64,
};
pub(crate) use crate::guest_string::{
    read_ansi_lossy as read_guest_ansi_lossy, read_utf16_lossy as read_guest_utf16_lossy,
    write_utf16_units as write_guest_utf16_units,
};
pub(crate) use crate::{
    FindHandle, FlsSlot, GlobalAtomRecord, InitOnceCallbackRequest, OpenGuestFile, ResourceRecord,
    WinApiState,
};
use crate::{HandlerContext, dll_loader};
pub(crate) use anyhow::{Context, Result};
pub(crate) use std::path::Path;
pub(crate) use std::sync::OnceLock;

pub(crate) const FIXED_SYSTEM_FILETIME: u64 = 133_485_408_000_000_000;
const FIXED_TICK_COUNT: u64 = 12_345;
const FIXED_PERFORMANCE_COUNTER: u64 = 1_000_000;
const FLS_OUT_OF_INDEXES: u64 = 0xffff_ffff;
pub(crate) const STD_INPUT_HANDLE_ID: u32 = 0xffff_fff6;
pub(crate) const STD_OUTPUT_HANDLE_ID: u32 = 0xffff_fff5;
pub(crate) const STD_ERROR_HANDLE_ID: u32 = 0xffff_fff4;

/// Fake console handles returned by `GetStdHandle` (Microsoft Learn std ids).
pub(crate) const FAKE_STDIN_HANDLE: u64 = 0x0000_0000_6000_0001;
pub(crate) const FAKE_STDOUT_HANDLE: u64 = 0x0000_0000_6000_0002;
pub(crate) const FAKE_STDERR_HANDLE: u64 = 0x0000_0000_6000_0003;

const FILE_TYPE_UNKNOWN: u64 = 0x0000;
const FILE_TYPE_DISK: u64 = 0x0001;
const FILE_TYPE_CHAR: u64 = 0x0002;
const FILE_TYPE_PIPE: u64 = 0x0003;

const ANSI_CODE_PAGE: u64 = 1252;
const OEM_CODE_PAGE: u64 = 437;

const CT_CTYPE1: u64 = 1;

const C1_UPPER: u16 = 0x0001;
const C1_LOWER: u16 = 0x0002;
const C1_DIGIT: u16 = 0x0004;
const C1_SPACE: u16 = 0x0008;
const C1_PUNCT: u16 = 0x0010;
const C1_CNTRL: u16 = 0x0020;
const C1_BLANK: u16 = 0x0040;
const C1_XDIGIT: u16 = 0x0080;
const C1_ALPHA: u16 = 0x0100;

const HEAP_SIZE_FAILURE: u64 = u64::MAX;
/// `HEAP_ZERO_MEMORY` (heapapi.h / Microsoft Learn).
const HEAP_ZERO_MEMORY: u64 = 0x0000_0008;

/// `IsProcessorFeaturePresent` feature ids (winnt.h `PF_*`).
///
/// The numbering is the SDK's and is NOT sequential by family: `PF_MMX` is 3 and
/// `PF_3DNOW` is 7, while `PF_SSE3` is 13 and `PF_FASTFAIL_AVAILABLE` is 23. A
/// guest that asks for a feature this table misnumbers gets a true answer for a
/// feature it did not ask about, which is how a CPU check turns into a code path
/// WIE cannot execute.
const PF_FLOATING_POINT_PRECISION_ERRATA: u32 = 0;
const PF_COMPARE_EXCHANGE_DOUBLE: u32 = 2;
const PF_MMX_INSTRUCTIONS_AVAILABLE: u32 = 3;
const PF_XMMI_INSTRUCTIONS_AVAILABLE: u32 = 6;
const PF_3DNOW_INSTRUCTIONS_AVAILABLE: u32 = 7;
const PF_RDTSC_INSTRUCTION_AVAILABLE: u32 = 8;
const PF_PAE_ENABLED: u32 = 9;
const PF_XMMI64_INSTRUCTIONS_AVAILABLE: u32 = 10;
const PF_SSE_DAZ_MODE_AVAILABLE: u32 = 11;
const PF_NX_ENABLED: u32 = 12;
const PF_SSE3_INSTRUCTIONS_AVAILABLE: u32 = 13;
const PF_COMPARE_EXCHANGE128: u32 = 14;
const PF_COMPARE64_EXCHANGE128: u32 = 15;
const PF_CHANNELS_ENABLED: u32 = 16;
const PF_XSAVE_ENABLED: u32 = 17;
const PF_RDWRFSGSBASE_AVAILABLE: u32 = 22;
const PF_FASTFAIL_AVAILABLE: u32 = 23;

const FAKE_KERNEL32_MODULE: u64 = 0x0000_0000_6100_0000;
/// Always loaded too, and a module of its own: a few exports are only here, see
/// `module::KERNELBASE_ONLY`.
const FAKE_KERNELBASE_MODULE: u64 = 0x0000_0000_6148_0000;
const FAKE_USER32_MODULE: u64 = 0x0000_0000_6101_0000;
const FAKE_GDI32_MODULE: u64 = 0x0000_0000_6102_0000;
/// `ntdll.dll` is always loaded on Windows, and Wine's PE modules look it up by
/// name to bootstrap their Unix library (`LdrGetDllHandle`), so it needs a
/// handle even though WIE serves its exports from the host.
const FAKE_NTDLL_MODULE: u64 = 0x0000_0000_6103_0000;
const FAKE_ADVAPI32_MODULE: u64 = 0x0000_0000_6104_0000;
const FAKE_WINMM_MODULE: u64 = 0x0000_0000_6107_0000;
/// `combase.dll`, the Windows Runtime activation host, and the handle its API
/// sets (`api-ms-win-core-winrt-*` → `combase.dll`) resolve to.
const FAKE_COMBASE_MODULE: u64 = 0x0000_0000_613E_0000;

const INVALID_FILE_ATTRIBUTES: u64 = 0xffff_ffff;
/// `FILE_ATTRIBUTE_DIRECTORY` (winnt.h) — the entry is a directory.
const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x0000_0010;
/// `FILE_ATTRIBUTE_ARCHIVE` (winnt.h) — the entry is marked for archiving.
const FILE_ATTRIBUTE_ARCHIVE: u64 = 0x0000_0020;

pub(crate) const INVALID_HANDLE_VALUE: u64 = u64::MAX;
/// Win32 `ERROR_NO_MORE_FILES` — the enumeration is exhausted.
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_BAD_LENGTH: u32 = 24;

/// Win32 `ERROR_INVALID_FUNCTION` — the operation is not supported on this handle.
pub(crate) const ERROR_INVALID_FUNCTION: u32 = 1;
/// Win32 `ERROR_HANDLE_EOF` — the handle reached end-of-file (FindFirstStreamW).
pub(crate) const ERROR_HANDLE_EOF: u32 = 38;
/// `DUPLICATE_CLOSE_SOURCE` (process.h) — DuplicateHandle flag: close the source.
pub(crate) const DUPLICATE_CLOSE_SOURCE: u32 = 0x1;
/// `DUPLICATE_SAME_ACCESS`: ignore `dwDesiredAccess`.
pub(crate) const DUPLICATE_SAME_ACCESS: u64 = 0x2;

const LANG_EN_US: u64 = 0x0409;

/// Win32 `ERROR_INVALID_HANDLE` — the handle is not open (fileapi.h). Also
/// what a double `HeapFree` reports, which the in-guest free stub mirrors.
pub const ERROR_INVALID_HANDLE: u32 = 6;
/// Win32 `ERROR_INVALID_PARAMETER` — an argument is malformed.
pub const ERROR_INVALID_PARAMETER: u32 = 87;
/// Win32 `NORMAL_PRIORITY_CLASS` — the class WIE runs and reports.
pub(crate) const NORMAL_PRIORITY_CLASS: u32 = 0x20;
/// Win32 `ERROR_INSUFFICIENT_BUFFER` — the caller's buffer is too small.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
/// Win32 `ERROR_READ_FAULT` — host console stdin I/O failure.
pub(crate) const ERROR_READ_FAULT: u32 = 30;

const TIME_ZONE_ID_UNKNOWN: u64 = 0;
const TIME_ZONE_ID_INVALID: u64 = 0xffff_ffff;

/// `FILE_BEGIN` — `SetFilePointer` move method: relative to the file start.
const FILE_BEGIN: u64 = 0;
/// `FILE_CURRENT` — `SetFilePointer` move method: relative to the current position.
const FILE_CURRENT: u64 = 1;
/// `FILE_END` — `SetFilePointer` move method: relative to the file end.
const FILE_END: u64 = 2;
/// `INVALID_SET_FILE_POINTER` — the `SetFilePointer` failure sentinel.
const INVALID_SET_FILE_POINTER: u64 = 0xffff_ffff;

/// Win32 `ERROR_FILE_NOT_FOUND` — the named file does not exist.
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// Win32 `ERROR_PATH_NOT_FOUND` — a path component does not exist.
const ERROR_PATH_NOT_FOUND: u32 = 3;
/// Win32 `ERROR_ACCESS_DENIED` — the operation is not permitted.
const ERROR_ACCESS_DENIED: u32 = 5;
/// Win32 `ERROR_SHARING_VIOLATION` — the file is in use by another open. A
/// mapped image's file is held with `FILE_SHARE_READ` only, so every
/// write-access open of a running `.exe`/`.dll` fails with this code.
const ERROR_SHARING_VIOLATION: u32 = 32;
/// Win32 `ERROR_INVALID_DRIVE` — SetCurrentDirectory on an unmapped drive.
const ERROR_INVALID_DRIVE: u32 = 15;
/// CreateFile CREATE_NEW when the file already exists (Microsoft Learn).
const ERROR_FILE_EXISTS: u32 = 80;
/// Win32 `ERROR_MOD_NOT_FOUND` — the requested module is not loaded.
const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_BAD_EXE_FORMAT: u32 = 193;
/// Win32 `ERROR_PROC_NOT_FOUND` — the requested export is not present.
const ERROR_PROC_NOT_FOUND: u32 = 127;
/// Win32 `ERROR_ALREADY_EXISTS` — the object already exists.
const ERROR_ALREADY_EXISTS: u32 = 183;
/// Win32 `ERROR_DIR_NOT_EMPTY` — the directory still holds entries.
const ERROR_DIR_NOT_EMPTY: u32 = 145;
/// Win32 `ERROR_DIRECTORY` — the directory name is invalid, or names a file.
const ERROR_DIRECTORY: u32 = 267;

// CreateFile disposition values (fileapi.h `CREATE_*` / `OPEN_*`).
/// CreateFile `CREATE_NEW` — fail if the file already exists.
const CREATE_NEW: u64 = 1;
/// CreateFile `CREATE_ALWAYS` — overwrite an existing file.
const CREATE_ALWAYS: u64 = 2;
/// CreateFile `OPEN_EXISTING` — fail if the file does not exist.
const OPEN_EXISTING: u64 = 3;
/// CreateFile `OPEN_ALWAYS` — open, creating when absent.
const OPEN_ALWAYS: u64 = 4;
/// CreateFile `TRUNCATE_EXISTING` — open and truncate to zero length.
const TRUNCATE_EXISTING: u64 = 5;

/// Result returned by a WinAPI handler.
#[derive(Debug, Clone, Copy)]
pub struct WinApiHandlerResult {
    /// Address where emulation should resume.
    pub return_address: u64,

    /// Value written into `RAX`.
    pub return_value: u64,
}

pub(crate) fn low_u32(value: u64, context_name: &str) -> Result<u32> {
    u32::try_from(value & 0xffff_ffff)
        .with_context(|| format!("{context_name} low u32 conversion failed"))
}

// Guest OS identity shared by `GetVersion` / `GetVersionEx*`.
pub(crate) const GUEST_OS_MAJOR: u32 = 10;
pub(crate) const GUEST_OS_MINOR: u32 = 0;
pub(crate) const GUEST_OS_BUILD: u32 = 19045;
const GUEST_OS_PLATFORM_NT: u32 = 2;

// `GetVersion` packs the build into the high word, and a build of 0x8000 or
// more would set the high bit — the Windows 9x marker. No NT build does.
const _: () = assert!(
    GUEST_OS_BUILD < 0x8000,
    "an NT build cannot set the Win9x bit"
);

///
/// `lpModuleName == NULL` returns the main module image base from the PE
/// (`WinApiEnvironment::image_base`), not a hardcoded Lunar Magic address.
///
/// Microsoft Learn: `lpModuleName == NULL` → handle of the calling process's
/// `.exe`. Named module must already be loaded; otherwise returns `NULL`.
pub(crate) fn read_ansi_string_from_cpu(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
    max_len: usize,
) -> Result<String> {
    // Byte-at-a-time: bulk reads of MAX_PATH-sized buffers fail when the string
    // sits near the end of a mapped PE page (common for freestanding micros).
    read_guest_ansi_lossy(engine, address, max_len)
}

/// Read a NUL-terminated wide string from guest memory, strict-UTF-16.
///
/// Shares the page-safe 4 KiB bulk read loop with `read_utf16_lossy`; the
/// strict decode (`from_utf16`) is the KERNEL32 W-string contract — a lone
/// surrogate fails the read instead of becoming U+FFFD.
pub(crate) fn read_wide_string_from_cpu(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
    max_units: usize,
) -> Result<String> {
    crate::guest_string::read_utf16(
        engine,
        address,
        max_units,
        crate::guest_string::Utf16Decode::Strict,
    )
}

/// Record one located resource under a fresh handle and return the handle
/// `FindResource*` hands to the guest.
///
/// `data_ptr` is `image_base + data RVA` — a pointer into the module's mapped
/// image, which is why the loaded handle is the same value: on Win64 the
/// `HGLOBAL` `LoadResource` returns *is* the resource's address (Microsoft
/// Learn), and some callers use it directly as data.
pub(crate) fn register_resource(state: &mut WinApiState, data_ptr: u64, size: u32) -> Result<u64> {
    let handle = state.file_io.next_resource_handle.as_u64();
    state.file_io.next_resource_handle = crate::ResourceHandle::from(
        state
            .file_io
            .next_resource_handle
            .as_u64()
            .checked_add(1)
            .context("resource handle overflow")?,
    );

    state.file_io.resources.push(ResourceRecord {
        handle,
        loaded_handle: data_ptr,
        data_ptr,
        size,
    });

    Ok(handle)
}

pub(crate) fn find_resource_by_handle(state: &WinApiState, handle: u64) -> Option<&ResourceRecord> {
    state
        .file_io
        .resources
        .iter()
        .find(|resource| resource.handle == handle || resource.loaded_handle == handle)
}

// Returns the active guest TID from [`crate::ThreadState`] (primary `0x5678`
// until MT.2 spawns workers).

// Microsoft Learn (`heapapi.h`):
// - success → pointer to allocated block (at least `dwBytes`)
// - failure → `NULL` (does not call `SetLastError`)
// - `HEAP_ZERO_MEMORY` zeros the block
// - `dwBytes == 0` allocates a zero-length item and still returns a valid pointer
//   (same practical behaviour as the Windows process heap / CRT `malloc(0)`)

// Microsoft Learn: `lpMem` may be `NULL` (no-op, success). Double-free /
// unknown pointer fails with a non-zero last-error in this emulator
// (`ERROR_INVALID_HANDLE`) so freestanding tests can detect the failure.

// Microsoft Learn: preserves contents; failure leaves the original block valid
// and returns `NULL`. `dwBytes == 0` is treated as free + `NULL` (common Windows
// process-heap behaviour used by the micro-suite).

//
// Guest `RTL_CRITICAL_SECTION` layout (Win64) written by Initialize*:
// `LockCount` (-1 unlocked), `RecursionCount`, `OwningThread` (guest TID).
//
// Contended path: returns [`crate::WinApiControlSignal::HostPark`] so the
// session drops the shared CPU lock and waits on the CS condvar (MT.3).

// Zeros the CS fields. Calling Delete while owned is undefined on Windows;
// we still clear so a subsequent Initialize can reuse the memory.

// Publish one FLS slot into the guest table used by in-guest `FlsGetValue`.

//
// Lean host path (also fallback for guest SBCS helper). Single-byte code pages
// use zero-extend (matches guest accelerator); others use UTF-8 lossy.

// Zero-extend each byte to UTF-16 (SBCS / Latin-1 identity).

//
// Microsoft Learn: returns character count excluding NUL. If the buffer is too
// small, the path is truncated (NUL-terminated), the return value is `nSize`,
// and last-error is `ERROR_INSUFFICIENT_BUFFER`.

//
// Microsoft Learn: returns the export address, or `NULL` if not found
// (`GetLastError` → `ERROR_PROC_NOT_FOUND`). Does **not** abort the process.

// ─── Soft console / process helpers for real CLI tools (7za) ────────────────

const FIXED_PERFORMANCE_FREQUENCY: u64 = 10_000_000;
// Console mode bits and their defaults now live in `crate::console`, which owns
// the mode words themselves rather than reporting a fixed constant.

/// Half a disk of 100 GiB is free when there is no bottle to ask about.
const FAKE_DISK_GIB: u64 = 1024 * 1024 * 1024;
/// Drive string payload: `C:\` + NUL + final NUL (TCHARs).
const LOGICAL_DRIVE_TCHARS: u32 = 4;

pub mod actctx;
pub(crate) mod apc;
pub mod clock;
mod compat;
pub(crate) use compat::EXPORTS as COMPAT_EXPORTS;
pub(crate) mod context;
pub mod environment;
pub mod file_io;
pub mod format_message;
pub mod heap;
pub mod init_once;
pub mod ipc;
pub mod load_stages;
pub mod locale;
pub mod memory;
pub mod misc;
pub mod module;
pub mod normaliz;
pub mod os_floor;
pub mod probe;
pub mod proc_attributes;
pub(crate) mod process_list;
pub mod process_thread;
pub mod stack_alloc;
pub mod string;
pub mod sync;
pub(crate) mod time_zone;
pub mod waitable_timer;

// The console API surface's owner is `crate::console` (`DllId::Console`), so the
// handlers are imported rather than defined here (ADR-0005 stage 1). A glob
// import, not a module: `dispatch_kernel32`'s arms keep naming
// `handle_write_console_w(&mut ctx.console())` exactly as before, and the one place that can
// reach a console handler is still visible in one line.
pub use crate::console::api::*;
pub use crate::console::cells::*;
pub use crate::console::records::*;

pub use actctx::*;
pub use clock::*;
pub use environment::*;
pub use file_io::*;
pub use format_message::*;
pub use heap::*;
pub use init_once::*;
pub use ipc::*;
pub use locale::*;
pub use memory::*;
pub use misc::*;
pub use module::*;
pub use normaliz::*;
pub use probe::*;
pub use proc_attributes::*;
pub use process_list::*;
pub use process_thread::*;
pub use stack_alloc::*;
pub use string::*;
pub use sync::*;

/// Names `dispatch_kernel32_extra` serves that stay out of [`EXPORTS`] (the
/// census test cannot drive them with empty arguments). Listed so
/// [`crate::is_winapi_implemented`] still reports them, which is what routes an
/// `api-ms-win-*` import (e.g. `api-ms-win-core-processthreads-l1-1-1.dll!
/// OpenProcess`) to `kernel32.dll` instead of stopping on the set's name.
pub(crate) const EXTRA_EXPORTS: &[&str] = &[
    "createprocessa",
    "createprocessw",
    "createremotethread",
    "openprocess",
    "getexitcodeprocess",
    "readdirectorychangesw",
    "findfirstchangenotificationa",
    "findfirstchangenotificationw",
    "findnextchangenotification",
    "findclosechangenotification",
    "getdynamictimezoneinformation",
    "getnamedpipehandlestatew",
    "getpackagefamilyname",
    "getcurrentpackagefamilyname",
    "callbackmayrunlong",
    "disassociatecurrentthreadfromcallback",
    "freelibrarywhencallbackreturns",
    "leavecriticalsectionwhencallbackreturns",
    "releasemutexwhencallbackreturns",
    "releasesemaphorewhencallbackreturns",
    "seteventwhencallbackreturns",
    "waitforthreadpooliocallbacks",
];

/// The `kernel32.dll` soft export census — the single list behind
/// [`crate::is_winapi_implemented`] and `names::SOFT_EXPORT_CENSUS`.
///
/// Declared beside the arms it describes, so a name is added in one file.
/// `dispatch_table::census_tests` proves every row here has a dispatch arm.
///
/// Not table-driven: `dispatch_kernel32_extra` also accepts process APIs
/// (`createprocessa/w`, `openprocess`, `getexitcodeprocess`,
/// `readdirectorychangesw`, the change-notification family), which are not
/// censused.
pub(crate) const EXPORTS: &[&str] = &[
    "activateactctx",
    "addatomw",
    "addvectoredexceptionhandler",
    "addrefactctx",
    "allocconsole",
    "assignprocesstojobobject",
    "attachconsole",
    "backupread",
    "backupseek",
    "backupwrite",
    "cancelio",
    "cancelsynchronousio",
    "comparefiletime",
    "comparestringordinal",
    "comparestringex",
    "createeventexw",
    "createmutexexw",
    "createsemaphoreexw",
    "enumsystemlocalesex",
    "enumsystemlocalesa",
    "enumsystemlocalesw",
    "getdiskfreespacea",
    "getvolumenameforvolumemountpointw",
    "getvolumepathnamesforvolumenamew",
    "isvalidlocale",
    "lcmapstringex",
    "tzspecificlocaltimetosystemtime",
    "waitformultipleobjectsex",
    "wtsgetactiveconsolesessionid",
    "comparestringa",
    "comparestringw",
    "createactctxa",
    "createactctxw",
    "createconsolescreenbuffer",
    "createeventa",
    "createeventw",
    "createfilemappingw",
    "createhardlinkw",
    "createjobobjecta",
    "createjobobjectw",
    "createmutexa",
    "createmutexw",
    "createsemaphorea",
    "createsemaphorew",
    "createpipe",
    "createpseudoconsole",
    "closepseudoconsole",
    "resizepseudoconsole",
    "createthread",
    "deactivateactctx",
    "debugbreak",
    "delayloadfailurehook",
    "deleteatom",
    "deleteatomw",
    "deviceiocontrol",
    "discardvirtualmemory",
    "disablethreadlibrarycalls",
    "dosdatetimetofiletime",
    "duplicatehandle",
    "enumresourcelanguagesa",
    "enumresourcelanguagesw",
    "enumresourcenamesa",
    "enumresourcenamesw",
    "exitthread",
    "enumprocessmodulesex",
    "expandenvironmentstringsa",
    "expandenvironmentstringsw",
    "filetimetodosdatetime",
    "fillconsoleoutputattribute",
    "fillconsoleoutputcharactera",
    "fillconsoleoutputcharacterw",
    "findactctxsectionguid",
    "findactctxsectionstringa",
    "findactctxsectionstringw",
    "findfirstfileexw",
    "findresourceexw",
    "findresourcew",
    "findfirststreamw",
    "findnextstreamw",
    "flushconsoleinputbuffer",
    "flushinstructioncache",
    "formatmessagea",
    "formatmessagew",
    "freeconsole",
    "freeenvironmentstringsa",
    "freelibraryandexitthread",
    "getatomnamew",
    "getcompressedfilesizea",
    "getenvironmentstringsa",
    "getcompressedfilesizew",
    "getcomputernamea",
    "getcomputernameexw",
    "getcomputernamew",
    "getprivateprofilestringa",
    "getprivateprofilestringw",
    "getprofilestringa",
    "getprofilestringw",
    "getprocessheaps",
    "getconsolecp",
    "getconsolecursorinfo",
    "getconsolemode",
    "getconsoleoutputcp",
    "getconsoleprocesslist",
    "getconsolescreenbufferinfo",
    "getconsoletitlea",
    "getconsoletitlew",
    "getconsolewindow",
    "getcurrentthread",
    "getdiskfreespaceexw",
    "getdiskfreespacew",
    "getenvironmentvariablea",
    "getenvironmentvariablew",
    "getexitcodethread",
    "getfileattributesexa",
    "getfileattributesexw",
    "getfinalpathnamebyhandlew",
    "getlargepageminimum",
    "getlargestconsolewindowsize",
    "getdateformata",
    "getdateformatex",
    "gettimeformata",
    "gettimeformatex",
    "setthreadlocale",
    "getlocaleinfoa",
    "getlocaleinfoex",
    "getlocaleinfow",
    "getnumberformatex",
    "getnumberformatw",
    "getcurrentactctx",
    "getthreadpreferreduilanguages",
    "setthreadpreferreduilanguages",
    "getthreaduilanguage",
    "getuserpreferreduilanguages",
    "createwaitabletimerw",
    "createwaitabletimerexw",
    "setwaitabletimer",
    "setwaitabletimerex",
    "cancelwaitabletimer",
    "getsystempreferreduilanguages",
    "getuserdefaultlangid",
    "getuserdefaultlcid",
    "getuserdefaultlocalename",
    "getuserdefaultuilanguage",
    "getsystemdefaultlangid",
    "getsystemdefaultlcid",
    "getsystemdefaultuilanguage",
    "getthreadlocale",
    "getversionexw",
    "isbadstringptra",
    "isbadstringptrw",
    "localenametolcid",
    "getlogicaldrivestringsw",
    "getlongpathnamea",
    "getlongpathnamew",
    "getmodulefilenameexw",
    "getmodulehandleexa",
    "getmodulehandleexw",
    "getmodulehandlew",
    "getmoduleinformation",
    "getnumberofconsoleinputevents",
    "getnumberofconsolemousebuttons",
    "getoverlappedresult",
    "getprocessaffinitymask",
    "getprocessid",
    "getprocesstimes",
    "getlogicalprocessorinformation",
    "getlogicalprocessorinformationex",
    "getshortpathnamea",
    "getshortpathnamew",
    "getsysteminfo",
    "getsystempowerstatus",
    "getthreaddescription",
    "getthreadid",
    "getthreadpriority",
    "getthreadtimes",
    "gethandleinformation",
    "gettickcount64",
    "getusernamea",
    "getusernamew",
    "getuserprofiledirectorya",
    "getuserprofiledirectoryw",
    "getversion",
    "getvolumeinformationa",
    "getvolumeinformationw",
    "globaladdatomw",
    "globalflags",
    "globalrealloc",
    "globalmemorystatusex",
    "initializecriticalsectionex",
    "initializeprocthreadattributelist",
    "initializeslisthead",
    "initializesrwlock",
    "initoncebegininitialize",
    "initoncecomplete",
    "initonceexecuteonce",
    "initonceinitialize",
    "interlockedcompareexchange",
    "interlockedcompareexchange64",
    "interlockeddecrement",
    "interlockeddecrement64",
    "interlockedexchange",
    "interlockedexchange64",
    "interlockedexchangeadd",
    "interlockedexchangeadd64",
    "interlockedflushslist",
    "interlockedpopentryslist",
    "interlockedpushentryslist",
    "interlockedincrement",
    "interlockedincrement64",
    "heapcompact",
    "heapdestroy",
    "heaplock",
    "heapqueryinformation",
    "heapunlock",
    "heapvalidate",
    "heapwalk",
    "isdebuggerpresent",
    "isprocessorfeaturepresent",
    "iswow64process",
    "iswow64process2",
    "k32enumprocessmodulesex",
    "k32getmodulefilenameexw",
    "k32getmoduleinformation",
    "localfiletimetofiletime",
    "lockfile",
    "lockfileex",
    "lstrcmpa",
    "lstrcmpiw",
    "lstrcmpw",
    "lstrcata",
    "lstrcatw",
    "lstrcpya",
    "lstrcpyna",
    "lstrcpynw",
    "lstrcpyw",
    "lstrlena",
    "lstrlenw",
    "mapviewoffile",
    "mapviewoffileex",
    "movefileexw",
    "movefilewithprogressw",
    "openeventa",
    "openeventw",
    "openfilemappinga",
    "openfilemappingw",
    "openmutexa",
    "openmutexw",
    "opensemaphorea",
    "opensemaphorew",
    "openthread",
    "outputdebugstringa",
    "outputdebugstringw",
    "peekconsoleinputa",
    "peekconsoleinputw",
    "peeknamedpipe",
    "querydepthslist",
    "queryfullprocessimagenamea",
    "queryfullprocessimagenamew",
    "queryperformancefrequency",
    "raiseexception",
    "readconsolea",
    "readprocessmemory",
    "readconsoleinputa",
    "readconsoleinputw",
    "readconsolew",
    "releasemutex",
    "releasesemaphore",
    "resetevent",
    "releaseactctx",
    "resolvedelayloadedapi",
    "resumethread",
    "replacefilew",
    "replacefilea",
    "rtladdfunctiontable",
    "rtlcapturecontext",
    "rtldeletefunctiontable",
    "rtllookupfunctionentry",
    "rtlpctofileheader",
    "rtlunwind",
    "rtlunwindex",
    "rtlvirtualunwind",
    "scrollconsolescreenbufferw",
    "setconsoleactivescreenbuffer",
    "setconsolecp",
    "setconsolectrlhandler",
    "setconsolecursorinfo",
    "setconsolecursorposition",
    "setconsolemode",
    "setconsoleoutputcp",
    "setconsolescreenbuffersize",
    "setconsoletitlea",
    "setconsoletitlew",
    "setconsolewindowinfo",
    "setenvironmentvariablea",
    "setenvironmentvariablew",
    "setdefaultdlldirectories",
    "setdlldirectoryw",
    "setsystemtime",
    "setprocessmitigationpolicy",
    "seterrormode",
    "searchpatha",
    "searchpathw",
    "setevent",
    "setfileapistooem",
    "setfileattributesw",
    "getfileinformationbyhandleex",
    "setfileinformationbyhandle",
    "setfiletime",
    "setfilevaliddata",
    "setnamedpipehandlestate",
    "setprocessaffinitymask",
    "setprocessshutdownparameters",
    "setstdhandle",
    "sethandleinformation",
    "setthreadaffinitymask",
    "setthreaderrormode",
    "setthreadexecutionstate",
    "setthreaddescription",
    "deleteprocthreadattributelist",
    "updateprocthreadattribute",
    "setthreadinformation",
    "setthreadpriority",
    "setthreadstackguarantee",
    "signalobjectandwait",
    "suspendthread",
    "systemtimetotzspecificlocaltime",
    "terminateprocess",
    "terminatethread",
    "tlsalloc",
    "tlsfree",
    "tlssetvalue",
    "tryentercriticalsection",
    "unhandledexceptionfilter",
    "addvectoredcontinuehandler",
    "removevectoredcontinuehandler",
    "removevectoredexceptionhandler",
    "unlockfile",
    "unlockfileex",
    "unmapviewoffile",
    "flushviewoffile",
    "verlanguagenamea",
    "verlanguagenamew",
    "versetconditionmask",
    "verifyversioninfow",
    "prefetchvirtualmemory",
    "virtualalloc",
    "virtualallocex",
    "virtualfree",
    "virtualfreeex",
    "virtualprotect",
    "virtualprotectex",
    "virtualquery",
    "virtualqueryex",
    "writeprocessmemory",
    "waitformultipleobjects",
    "waitforsingleobject",
    "waitforsingleobjectex",
    "waitonaddress",
    "wakebyaddressall",
    "wakebyaddresssingle",
    "writeconsolea",
    "writeconsoleoutputattribute",
    "writeconsoleoutputcharactera",
    "verifyconsoleiohandle",
    "writeconsoleoutputcharacterw",
    "writeconsolew",
    // The Tier 1 + Tier 2 Wine 11.0 guest DLL wave: profile sections (msacm32,
    // avifil32 DllMain), the psapi `K32*` spellings, normaliz/IDN
    // (normaliz.dll forwarders), the SYSTEMTIME→FILETIME inverse, the SRW and
    // condition-variable sync pair, CopyFile and the remaining stragglers.
    "acquiresrwlockexclusive",
    "acquiresrwlockshared",
    "arefileapisansi",
    "checkremotedebuggerpresent",
    "rtlcapturestackbacktrace",
    "copyfilea",
    "copyfilew",
    "flushprocesswritebuffers",
    "freeresource",
    "getprivateprofilesectiona",
    "getprivateprofilesectionw",
    "geterrormode",
    "getnativesysteminfo",
    "getpriorityclass",
    "getprocessmitigationpolicy",
    "getprocesshandlecount",
    "getprocessinformation",
    "getproductinfo",
    "getsystemtimeadjustment",
    "setpriorityclass",
    "switchtothread",
    "isthreadafiber",
    "k32queryworkingsetex",
    "getprocessiocounters",
    "queryprocesscycletime",
    "querythreadcycletime",
    "getthreadpriorityboost",
    "getthreadiopendingflag",
    "setthreadpriorityboost",
    "setprocessinformation",
    "powersetrequest",
    "powerclearrequest",
    "powercreaterequest",
    "setfilecompletionnotificationmodes",
    "getnamedpipeclientprocessid",
    "getnamedpipeserverprocessid",
    "getcurrentpackagefullname",
    "getpackagesbypackagefamily",
    "getpackagepathbyfullname",
    "createtoolhelp32snapshot",
    "module32firstw",
    "module32nextw",
    "adddlldirectory",
    "removedlldirectory",
    "movefileexa",
    "isdbcsleadbyte",
    "isdbcsleadbyteex",
    "setthreadidealprocessor",
    "__c_specific_handler",
    "getsystemwow64directoryw",
    "getsystemwindowsdirectoryw",
    "openprocesstoken",
    "openthreadtoken",
    "process32first",
    "process32firstw",
    "process32next",
    "process32nextw",
    "createsymboliclinkw",
    "compareobjecthandles",
    "getvolumepathnamew",
    "lcidtolocalename",
    "convertdefaultlocale",
    "getusergeoid",
    "getgeoinfow",
    "getthreadgroupaffinity",
    "getprocessgroupaffinity",
    "getcurrentprocessornumberex",
    "getsystemtimes",
    "getcpinfoexw",
    "getcurrentconsolefontex",
    "resolvelocalename",
    "getcalendarinfoex",
    "enumcalendarinfoexex",
    "enumcalendarinfow",
    "enumtimeformatsex",
    "findnlsstringex",
    "findstringordinal",
    "localrealloc",
    "copyfileexw",
    "getprocessworkingsetsize",
    "getprocessworkingsetsizeex",
    "setprocessworkingsetsizeex",
    "getprocesspriorityboost",
    "setprocesspriorityboost",
    "beep",
    "getnumahighestnodenumber",
    "getnumanodeprocessormaskex",
    "getnumaprocessornodeex",
    "setthreadgroupaffinity",
    "getthreadidealprocessorex",
    "setthreadidealprocessorex",
    "creatememoryresourcenotification",
    "virtualallocexnuma",
    "raisefailfastexception",
    "createfilemappinga",
    "getenabledxstatefeatures",
    "initializecontext",
    "copycontext",
    "locatexstatefeature",
    "setxstatefeaturesmask",
    "getthreadcontext",
    "setthreadcontext",
    "rtlrestorecontext",
    "rtlinstallfunctiontablecallback",
    "wergetflags",
    "werregisterruntimeexceptionmodule",
    "wersetflags",
    "registerapplicationrestart",
    "reopenfile",
    "sleepex",
    "needcurrentdirectoryforexepathw",
    "getsystemtimepreciseasfiletime",
    "queryunbiasedinterrupttime",
    "queryunbiasedinterrupttimeprecise",
    "virtualunlock",
    "virtuallock",
    "getcurrentprocessornumber",
    "getactiveprocessorcount",
    "getmaximumprocessorcount",
    "getactiveprocessorgroupcount",
    "getmaximumprocessorgroupcount",
    "idntoascii",
    "idntonameprepunicode",
    "idntounicode",
    "initializeconditionvariable",
    "isbadreadptr",
    "isnormalizedstring",
    "k32enumprocesses",
    "k32enumprocessmodules",
    "k32getmodulebasenamea",
    "k32getmodulebasenamew",
    "k32getmodulefilenameexa",
    "k32getperformanceinfo",
    "k32getprocessimagefilenamea",
    "k32getprocessimagefilenamew",
    "k32getprocessmemoryinfo",
    "lstrcmpia",
    "normalizestring",
    "processidtosessionid",
    "releasesrwlockexclusive",
    "releasesrwlockshared",
    "sleepconditionvariablecs",
    "sleepconditionvariablesrw",
    "systemtimetofiletime",
    "tryacquiresrwlockexclusive",
    "tryacquiresrwlockshared",
    "wakeallconditionvariable",
    "wakeconditionvariable",
    "writeprivateprofilestringw",
    // Host OS floor hardening: IOCP, named pipes, Vista+ threadpool, job objects.
    "callnamedpipea",
    "callnamedpipew",
    "cancelioex",
    "cancelthreadpoolio",
    "closethreadpool",
    "closethreadpoolcleanupgroup",
    "closethreadpoolcleanupgroupmembers",
    "closethreadpoolio",
    "closethreadpooltimer",
    "closethreadpoolwait",
    "closethreadpoolwork",
    "changetimerqueuetimer",
    "connectnamedpipe",
    "createiocompletionport",
    "createnamedpipea",
    "createnamedpipew",
    "createthreadpool",
    "createthreadpoolcleanupgroup",
    "createthreadpoolio",
    "createthreadpooltimer",
    "createthreadpoolwait",
    "createthreadpoolwork",
    "createtimerqueue",
    "createtimerqueuetimer",
    "deletetimerqueue",
    "deletetimerqueueex",
    "deletetimerqueuetimer",
    "disconnectnamedpipe",
    "getnamedpipeinfo",
    "getoverlappedresultex",
    "getqueuedcompletionstatus",
    "getqueuedcompletionstatusex",
    "isprocessinjob",
    "isthreadpooltimerset",
    "openjobobjecta",
    "openjobobjectw",
    "postqueuedcompletionstatus",
    "pathalloccombine",
    "setvolumelabelw",
    "getbinarytypew",
    "wow64disablewow64fsredirection",
    "wow64revertwow64fsredirection",
    "queryinformationjobobject",
    "queueuserapc",
    "queueuserworkitem",
    "registerwaitforsingleobject",
    "setinformationjobobject",
    "setthreadpoolthreadmaximum",
    "setthreadpoolthreadminimum",
    "setthreadpooltimer",
    "setthreadpoolwait",
    "startthreadpoolio",
    "submitthreadpoolwork",
    "trysubmitthreadpoolcallback",
    "terminatejobobject",
    "transactnamedpipe",
    "unregisterwait",
    "unregisterwaitex",
    "waitforthreadpooltimercallbacks",
    "waitforthreadpoolwaitcallbacks",
    "waitforthreadpoolworkcallbacks",
    "waitnamedpipea",
    "waitnamedpipew",
];

pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        "virtualqueryex" => handle_virtual_query_ex,

        "readprocessmemory" => handle_read_process_memory,

        // The `Ex` family and `WriteProcessMemory`: each names a process, and a
        // process that is not this session runs against the TARGET's address
        // space through the cross-process path (`crate::xproc_mem`). Chromium's
        // sandbox broker is the caller that matters: it allocates its child's
        // interception buffer with `VirtualAllocEx` and fills it with
        // `WriteProcessMemory` before the child executes an instruction.
        "virtualallocex" => handle_virtual_alloc_ex,

        "virtualfreeex" => handle_virtual_free_ex,

        "virtualprotectex" => handle_virtual_protect_ex,

        "writeprocessmemory" => handle_write_process_memory,

        // Advisory: TRUE means "the request was understood", and the ranges
        // fault in like any other guest page.
        "prefetchvirtualmemory" => handle_prefetch_virtual_memory,

        // The psapi module surface: Wine's `dbghelp` enumerates the process
        // modules through the `K32*` spellings on `kernelbase.dll`, which
        // `builtin_export_library` routes to the same handlers.
        "enumprocessmodulesex" | "k32enumprocessmodulesex" => handle_enum_process_modules_ex,

        "getmoduleinformation" | "k32getmoduleinformation" => handle_get_module_information,

        "getmodulefilenameexw" | "k32getmodulefilenameexw" => handle_get_module_file_name_ex_w,

        "k32getmodulefilenameexa" => handle_k32_get_module_file_name_ex_a,

        "k32enumprocessmodules" => handle_k32_enum_process_modules,

        "k32enumprocesses" => handle_k32_enum_processes,

        "k32getmodulebasenamea" => handle_k32_get_module_base_name_a,

        "k32getmodulebasenamew" => handle_k32_get_module_base_name_w,

        "k32getprocessimagefilenamea" => handle_k32_get_process_image_file_name_a,

        "k32getprocessimagefilenamew" => handle_k32_get_process_image_file_name_w,

        "k32getprocessmemoryinfo" => handle_k32_get_process_memory_info,

        "k32getperformanceinfo" => handle_k32_get_performance_info,

        "freeresource" => handle_free_resource,

        // normaliz.dll — the DLL Wine's PE `kernelbase.dll` forwards to for
        // Unicode normalisation and IDN conversion.
        "normalizestring" => handle_normalize_string,

        "isnormalizedstring" => handle_is_normalized_string,

        "idntoascii" => handle_idn_to_ascii,

        "idntounicode" => handle_idn_to_unicode,

        "idntonameprepunicode" => handle_idn_to_nameprep_unicode,

        // Profile sections — Wine's `msacm32` / `avifil32` enumerate their
        // driver sections from `DllMain`, and `WritePrivateProfileString` is
        // how a shell layer persists a folder default.
        "getprivateprofilesectionw" => handle_get_private_profile_section_w,

        "getprivateprofilesectiona" => handle_get_private_profile_section_a,

        "writeprivateprofilestringw" => handle_write_private_profile_string_w,

        "copyfilew" => handle_copy_file_w,

        "copyfilea" => handle_copy_file_a,

        "lstrcmpia" => handle_lstrcmpi_a,

        "isbadreadptr" => handle_is_bad_read_ptr,

        "systemtimetofiletime" => handle_system_time_to_file_time,

        "processidtosessionid" => handle_process_id_to_session_id,

        "getnativesysteminfo" => handle_get_native_system_info,

        "geterrormode" => handle_get_error_mode,

        "switchtothread" => handle_switch_to_thread,

        // No fiber API exists here, so no thread was ever converted to one.
        "isthreadafiber" => |ctx| ctx.finish(0),

        "k32queryworkingsetex" => handle_k32_query_working_set_ex,

        "getprocessiocounters" => handle_get_process_io_counters,

        "queryprocesscycletime" | "querythreadcycletime" => handle_query_cycle_time,

        "getthreadpriorityboost" | "getprocesspriorityboost" | "getthreadiopendingflag" => {
            handle_get_thread_flag
        }

        "setthreadpriorityboost"
        | "setprocessinformation"
        | "powersetrequest"
        | "powerclearrequest"
        | "needcurrentdirectoryforexepathw" => handle_accepted_hint,

        "powercreaterequest" => handle_power_create_request,

        "setfilecompletionnotificationmodes" => handle_set_file_completion_notification_modes,

        "getnamedpipeclientprocessid" | "getnamedpipeserverprocessid" => {
            handle_get_named_pipe_process_id
        }

        "getcurrentpackagefullname" => handle_get_current_package_family_name,

        "getpackagesbypackagefamily" => handle_get_packages_by_package_family,

        "getpackagepathbyfullname" => handle_get_package_path_by_full_name,

        // KERNEL32 exports the token calls of ADVAPI32 too; .NET asks here.
        "openprocesstoken" => crate::advapi32::handle_open_process_token,

        "openthreadtoken" => crate::advapi32::security::handle_open_thread_token,

        "getsystemwindowsdirectoryw" => handle_get_windows_directory_w,
        "getsystemwow64directoryw" => handle_get_system_wow64_directory_w,

        "module32firstw" => |ctx| handle_module32_w(ctx, true),

        "module32nextw" => |ctx| handle_module32_w(ctx, false),

        "adddlldirectory" => handle_add_dll_directory,

        "removedlldirectory" => handle_remove_dll_directory,

        "movefileexa" => handle_move_file_ex_a,

        // No code page WIE serves has lead bytes, and every thread runs on the
        // one processor its caller sees as ideal: both answer 0.
        "isdbcsleadbyte" | "isdbcsleadbyteex" | "setthreadidealprocessor" => |ctx| ctx.finish(0),

        // The unwinder reads the scope tables itself and never calls this;
        // 1 is `ExceptionContinueSearch`.
        "__c_specific_handler" => |ctx| ctx.finish(1),

        "createtoolhelp32snapshot" => handle_create_toolhelp32_snapshot,

        "process32first" => |ctx| handle_process32_first(ctx, false),

        "process32firstw" => |ctx| handle_process32_first(ctx, true),

        "process32next" => |ctx| handle_process32_next(ctx, false),

        "process32nextw" => |ctx| handle_process32_next(ctx, true),

        "createsymboliclinkw" => handle_create_symbolic_link_w,

        "compareobjecthandles" => handle_compare_object_handles,

        "getvolumepathnamew" => handle_get_volume_path_name_w,

        "lcidtolocalename" => handle_lcid_to_locale_name,
        "convertdefaultlocale" => handle_convert_default_locale,

        "getusergeoid" => handle_get_user_geo_id,

        "getgeoinfow" => handle_get_geo_info_w,

        "getthreadgroupaffinity" => handle_get_thread_group_affinity,

        "getprocessgroupaffinity" => handle_get_process_group_affinity,

        "getsystemtimes" => handle_get_system_times,
        "getcpinfoexw" => handle_get_cp_info_ex_w,
        "getcurrentconsolefontex" => |ctx| handle_get_current_console_font_ex(&mut ctx.console()),
        "resolvelocalename" => handle_resolve_locale_name,
        "getcalendarinfoex" => handle_get_calendar_info_ex,
        "enumcalendarinfoexex" | "enumcalendarinfow" | "enumtimeformatsex" => {
            handle_enumerate_no_formats
        }
        "findnlsstringex" => handle_find_nls_string_ex,
        "findstringordinal" => handle_find_string_ordinal,
        "localrealloc" => handle_global_realloc,
        "copyfileexw" => handle_copy_file_ex_w,
        "getprocessworkingsetsize" => handle_get_process_working_set_size_plain,

        "getprocessworkingsetsizeex" => handle_get_process_working_set_size,
        "setprocessworkingsetsizeex" | "setprocesspriorityboost" | "beep" => handle_accepted_hint,
        "getcurrentprocessornumberex" => handle_get_current_processor_number_ex,

        "getnumahighestnodenumber" => handle_get_numa_highest_node_number,

        "getnumanodeprocessormaskex" => handle_get_numa_node_processor_mask_ex,

        "getnumaprocessornodeex" => handle_get_numa_processor_node_ex,

        "setthreadgroupaffinity" => handle_set_thread_group_affinity,

        "getthreadidealprocessorex" => |ctx| {
            let number_va = ctx.engine.read_rdx()?;
            handle_thread_ideal_processor_ex(ctx, number_va)
        },

        "setthreadidealprocessorex" => |ctx| {
            let previous_va = ctx.engine.read_r8()?;
            handle_thread_ideal_processor_ex(ctx, previous_va)
        },

        "creatememoryresourcenotification" => handle_create_memory_resource_notification,

        "virtualallocexnuma" => handle_virtual_alloc_ex,

        "raisefailfastexception" => handle_raise_fail_fast_exception,

        "createfilemappinga" => handle_create_file_mapping_a,

        "getenabledxstatefeatures" => context::handle_get_enabled_xstate_features,

        "initializecontext" => context::handle_initialize_context,

        "copycontext" => context::handle_copy_context,

        "locatexstatefeature" => context::handle_locate_xstate_feature,

        "setxstatefeaturesmask" => context::handle_set_xstate_features_mask,

        "getthreadcontext" => context::handle_get_thread_context,

        "setthreadcontext" => context::handle_set_thread_context,

        "rtlrestorecontext" => context::handle_rtl_restore_context,

        "rtlinstallfunctiontablecallback" => context::handle_rtl_install_function_table_callback,

        "werregisterruntimeexceptionmodule" => handle_wer_hint,

        "wergetflags" => handle_wer_get_flags,

        "wersetflags" => handle_wer_hint,

        "registerapplicationrestart" => handle_register_application_restart,

        "reopenfile" => handle_reopen_file,

        "sleepex" => apc::handle_sleep_ex,

        "queueuserapc" => apc::handle_queue_user_apc,

        // Host time is already sub-microsecond; the precise variant only
        // differs on Windows, where the plain one ticks at ~15 ms.
        "getsystemtimepreciseasfiletime" => handle_get_system_time_as_file_time,

        "queryunbiasedinterrupttime" | "queryunbiasedinterrupttimeprecise" => {
            handle_query_unbiased_interrupt_time
        }

        "virtuallock" => handle_virtual_lock,

        "virtualunlock" => handle_virtual_unlock,

        "arefileapisansi" => handle_are_file_apis_ansi,

        "checkremotedebuggerpresent" => handle_check_remote_debugger_present,

        "rtlcapturestackbacktrace" => handle_rtl_capture_stack_back_trace,

        "getpriorityclass" => handle_get_priority_class,

        "setpriorityclass" => handle_set_priority_class,

        "getprocesshandlecount" => handle_get_process_handle_count,

        "getprocessinformation" => handle_get_process_information,

        "getprocessmitigationpolicy" => handle_get_process_mitigation_policy,

        // Package identity: WIE runs unpackaged binaries, so the honest answer
        // is APPMODEL_ERROR_NO_PACKAGE. Chromium and Electron probe these to
        // decide whether they are packaged.
        "getdynamictimezoneinformation" => handle_get_dynamic_time_zone_information,

        "getpackagefamilyname" => handle_get_package_family_name,

        "getcurrentpackagefamilyname" => handle_get_current_package_family_name,

        "getproductinfo" => handle_get_product_info,

        "getsystemtimeadjustment" => handle_get_system_time_adjustment,

        "getcurrentprocessornumber" => handle_get_current_processor_number,

        "getactiveprocessorcount" | "getmaximumprocessorcount" => {
            process_thread::handle_get_processor_count
        }

        "getactiveprocessorgroupcount" | "getmaximumprocessorgroupcount" => {
            process_thread::handle_get_processor_group_count
        }

        "flushprocesswritebuffers" => handle_flush_process_write_buffers,

        "initializesrwlock" => handle_initialize_srw_lock,

        "acquiresrwlockexclusive" => handle_acquire_srw_lock_exclusive,

        "tryacquiresrwlockexclusive" => handle_try_acquire_srw_lock_exclusive,

        "releasesrwlockexclusive" => handle_release_srw_lock_exclusive,

        "acquiresrwlockshared" => handle_acquire_srw_lock_shared,

        "tryacquiresrwlockshared" => handle_try_acquire_srw_lock_shared,

        "releasesrwlockshared" => handle_release_srw_lock_shared,

        "initializeconditionvariable" => handle_initialize_condition_variable,

        "wakeallconditionvariable" => handle_wake_all_condition_variable,

        "sleepconditionvariablecs" => handle_sleep_condition_variable_cs,

        "sleepconditionvariablesrw" => handle_sleep_condition_variable_srw,

        "wakeconditionvariable" => handle_wake_condition_variable,

        "waitonaddress" => handle_wait_on_address,

        "wakebyaddresssingle" => handle_wake_by_address_single,

        "wakebyaddressall" => handle_wake_by_address_all,

        "flushinstructioncache" => handle_flush_instruction_cache,

        "initonceinitialize" => handle_init_once_initialize,

        "initoncebegininitialize" => handle_init_once_begin_initialize,

        "initoncecomplete" => handle_init_once_complete,

        "initonceexecuteonce" => handle_init_once_execute_once,

        "tlssetvalue" => handle_tls_set_value,

        "tlsalloc" => handle_tls_alloc,

        "tlsfree" => handle_tls_free,

        // MT.2 / MT.3
        "createthread" => handle_create_thread,

        "createremotethread" => handle_create_remote_thread,

        "exitthread" => handle_exit_thread,

        "getexitcodethread" => handle_get_exit_code_thread,

        "waitforsingleobject" => handle_wait_for_single_object,

        "createeventw" => ipc::handle_create_event_w,

        "createeventa" => ipc::handle_create_event_a,

        "setevent" => handle_set_event,

        "resetevent" => handle_reset_event,

        "getcurrentthread" => handle_get_current_thread,

        // MT.4 Interlocked* (host atomics on soft-translated guest memory)
        "interlockedincrement" => handle_interlocked_increment,

        "interlockeddecrement" => handle_interlocked_decrement,

        "interlockedexchange" => handle_interlocked_exchange,

        "interlockedcompareexchange" => handle_interlocked_compare_exchange,

        "interlockedexchangeadd" => handle_interlocked_exchange_add,

        "interlockedincrement64" => handle_interlocked_increment64,

        "interlockeddecrement64" => handle_interlocked_decrement64,

        "interlockedexchange64" => handle_interlocked_exchange64,

        "interlockedcompareexchange64" => handle_interlocked_compare_exchange64,

        "interlockedexchangeadd64" => handle_interlocked_exchange_add64,

        // Real-tool surface (7z / CRT-linked PE)
        "getversion" => handle_get_version,

        "getmodulehandlew" => handle_get_module_handle_w,

        "lstrlenw" => handle_lstrlen_w,

        "lstrlena" => handle_lstrlen_a,

        "lstrcpya" => handle_lstrcpy_a,

        "lstrcata" => handle_lstrcat_a,

        "lstrcpyna" => handle_lstrcpyn_a,

        "lstrcpynw" => handle_lstrcpyn_w,

        "lstrcpyw" => handle_lstrcpy_w,

        "lstrcatw" => handle_lstrcat_w,

        // Console / process identity
        "allocconsole" => |ctx| handle_alloc_console(&mut ctx.console()),

        "attachconsole" => crate::console::pty::handle_attach_console,

        "closepseudoconsole" => crate::console::pty::handle_close_pseudo_console,

        "createpseudoconsole" => crate::console::pty::handle_create_pseudo_console,

        "createconsolescreenbuffer" => {
            |ctx| handle_create_console_screen_buffer(&mut ctx.console())
        }

        "fillconsoleoutputattribute" => {
            |ctx| handle_fill_console_output_attribute(&mut ctx.console())
        }

        "fillconsoleoutputcharactera" => {
            |ctx| handle_fill_console_output_character_a(&mut ctx.console())
        }

        "fillconsoleoutputcharacterw" => {
            |ctx| handle_fill_console_output_character_w(&mut ctx.console())
        }

        "flushconsoleinputbuffer" => |ctx| handle_flush_console_input_buffer(&mut ctx.console()),

        "freeconsole" => crate::console::pty::handle_free_console,

        "getconsolecp" => |ctx| handle_get_console_cp(&mut ctx.console()),

        "getconsolecursorinfo" => |ctx| handle_get_console_cursor_info(&mut ctx.console()),

        "getconsoleprocesslist" => crate::console::pty::handle_get_console_process_list,

        "getconsoleoutputcp" => |ctx| handle_get_console_output_cp(&mut ctx.console()),

        "getconsolescreenbufferinfo" => {
            |ctx| handle_get_console_screen_buffer_info(&mut ctx.console())
        }

        "getconsoletitlea" => |ctx| handle_get_console_title_a(&mut ctx.console()),

        "getconsoletitlew" => |ctx| handle_get_console_title_w(&mut ctx.console()),

        "getconsolewindow" => |ctx| handle_get_console_window(&mut ctx.console()),

        "getlargestconsolewindowsize" => {
            |ctx| handle_get_largest_console_window_size(&mut ctx.console())
        }

        "getnumberofconsoleinputevents" => {
            |ctx| handle_get_number_of_console_input_events(&mut ctx.console())
        }

        "getnumberofconsolemousebuttons" => {
            |ctx| handle_get_number_of_console_mouse_buttons(&mut ctx.console())
        }

        "peekconsoleinputa" => |ctx| handle_peek_console_input_a(&mut ctx.console()),

        "readconsoleinputa" => |ctx| {
            crate::console::stdin::wait_for_records(ctx, |ctx| {
                handle_read_console_input_a(&mut ctx.console())
            })
        },

        "peekconsoleinputw" => |ctx| handle_peek_console_input_w(&mut ctx.console()),

        "readconsoleinputw" => |ctx| {
            crate::console::stdin::wait_for_records(ctx, |ctx| {
                handle_read_console_input_w(&mut ctx.console())
            })
        },

        "readconsolew" => handle_read_console_w,

        "readconsolea" => handle_read_console_a,

        "scrollconsolescreenbufferw" => {
            |ctx| handle_scroll_console_screen_buffer_w(&mut ctx.console())
        }

        "setconsoleactivescreenbuffer" => {
            |ctx| handle_set_console_active_screen_buffer(&mut ctx.console())
        }

        "setconsolecp" => |ctx| handle_set_console_cp(&mut ctx.console()),

        "setconsolecursorinfo" => |ctx| handle_set_console_cursor_info(&mut ctx.console()),

        "setconsolemode" => |ctx| handle_set_console_mode(&mut ctx.console()),

        "getconsolemode" => |ctx| handle_get_console_mode(&mut ctx.console()),

        "setconsoleoutputcp" => |ctx| handle_set_console_output_cp(&mut ctx.console()),

        "setconsolescreenbuffersize" => {
            |ctx| handle_set_console_screen_buffer_size(&mut ctx.console())
        }

        "setconsolecursorposition" => |ctx| handle_set_console_cursor_position(&mut ctx.console()),

        "setconsolectrlhandler" => crate::console::ctrl::handle_set_console_ctrl_handler,

        "setconsoletitlea" => |ctx| handle_set_console_title_a(&mut ctx.console()),

        "setconsoletitlew" => |ctx| handle_set_console_title_w(&mut ctx.console()),

        "setconsolewindowinfo" => |ctx| handle_set_console_window_info(&mut ctx.console()),

        "writeconsolew" => |ctx| handle_write_console_w(&mut ctx.console()),

        "writeconsolea" => |ctx| handle_write_console_a(&mut ctx.console()),

        "writeconsoleoutputcharactera" => {
            |ctx| handle_write_console_output_character_a(&mut ctx.console())
        }

        "writeconsoleoutputcharacterw" => {
            |ctx| handle_write_console_output_character_w(&mut ctx.console())
        }

        "writeconsoleoutputattribute" => {
            |ctx| handle_write_console_output_attribute(&mut ctx.console())
        }

        "gettickcount64" => handle_get_tick_count_64,

        "getenvironmentvariablew" => handle_get_environment_variable_w,

        "getenvironmentvariablea" => handle_get_environment_variable_a,

        "setenvironmentvariablew" => handle_set_environment_variable_w,

        "setenvironmentvariablea" => handle_set_environment_variable_a,

        "expandenvironmentstringsw" => handle_expand_environment_strings_w,

        "expandenvironmentstringsa" => handle_expand_environment_strings_a,

        "setfileapistooem" => handle_set_file_apis_to_oem,

        "queryperformancefrequency" => handle_query_performance_frequency,

        "getsysteminfo" => handle_get_system_info,

        "getlogicalprocessorinformation" => handle_get_logical_processor_information,

        "getlogicalprocessorinformationex" => handle_get_logical_processor_information_ex,

        "isprocessorfeaturepresent" => handle_is_processor_feature_present,

        "searchpathw" => handle_search_path_w,

        "searchpatha" => handle_search_path_a,

        "iswow64process" => handle_is_wow64_process,

        "iswow64process2" => handle_is_wow64_process2,

        "comparestringordinal" => handle_compare_string_ordinal,

        "lstrcmpiw" => handle_lstrcmpi_w,

        "lstrcmpw" => handle_lstrcmp_w,

        "addatomw" => handle_add_atom_w,

        "addvectoredexceptionhandler" | "addvectoredcontinuehandler" => {
            handle_add_vectored_exception_handler
        }

        "removevectoredcontinuehandler" => handle_remove_vectored_exception_handler,

        "deleteatom" | "deleteatomw" => handle_global_delete_atom,

        "globaladdatomw" => handle_global_add_atom_w,

        "getatomnamew" => handle_get_atom_name_w,

        "globalmemorystatusex" => handle_global_memory_status_ex,

        "getprocesstimes" => handle_get_process_times,

        "getlargepageminimum" => handle_get_large_page_minimum,

        "getprocessaffinitymask" => handle_get_process_affinity_mask,

        "setprocessaffinitymask" => handle_set_process_affinity_mask,

        "setprocessshutdownparameters" => handle_set_process_shutdown_parameters,

        "setthreadaffinitymask" => handle_set_thread_affinity_mask,

        "comparefiletime" => handle_compare_file_time,

        "localfiletimetofiletime" => handle_local_file_time_to_file_time,

        "filetimetodosdatetime" => handle_file_time_to_dos_date_time,

        "dosdatetimetofiletime" => handle_dos_date_time_to_file_time,

        "getdiskfreespaceexw" => handle_get_disk_free_space_ex_w,

        "getdiskfreespacew" | "getdiskfreespacea" => handle_get_disk_free_space_w,

        "getlogicaldrivestringsw" => handle_get_logical_drive_strings_w,

        "setfileattributesw" => handle_set_file_attributes_w,

        "getfileinformationbyhandleex" => handle_get_file_information_by_handle_ex,

        "setfileinformationbyhandle" => handle_set_file_information_by_handle,

        "setfiletime" => handle_set_file_time,

        "formatmessagea" => handle_format_message_a,

        "formatmessagew" => handle_format_message_w,

        "resizepseudoconsole" => crate::console::pty::handle_resize_pseudo_console,

        "resumethread" => handle_resume_thread,

        "resolvedelayloadedapi" => handle_resolve_delay_loaded_api,

        // The flags of the `Ex` form are reserved.
        "createsemaphorew" | "createsemaphoreexw" => ipc::handle_create_semaphore_w,

        "createsemaphorea" => ipc::handle_create_semaphore_a,

        "opensemaphorew" => ipc::handle_open_semaphore_w,

        "opensemaphorea" => ipc::handle_open_semaphore_a,

        "createpipe" => ipc::handle_create_pipe,

        "sethandleinformation" => ipc::handle_set_handle_information,

        "gethandleinformation" => ipc::handle_get_handle_information,

        "releasesemaphore" => handle_release_semaphore,

        "openeventw" => ipc::handle_open_event_w,

        "openeventa" => ipc::handle_open_event_a,

        "openmutexw" => ipc::handle_open_mutex_w,

        "openmutexa" => ipc::handle_open_mutex_a,

        "waitformultipleobjects" => handle_wait_for_multiple_objects,

        "movefilewithprogressw" => handle_move_file_with_progress_w,

        "createhardlinkw" => handle_create_hard_link_w,

        "duplicatehandle" => handle_duplicate_handle,

        "getthreadid" => handle_get_thread_id,

        "getthreadpriority" => handle_get_thread_priority,

        "getthreadtimes" => handle_get_thread_times,

        "raiseexception" => handle_raise_exception,

        "rtlcapturecontext" => context::handle_rtl_capture_context,

        "rtlunwindex" => handle_rtl_unwind_ex,

        "findfirststreamw" => handle_find_first_stream_w,

        "findnextstreamw" => handle_find_next_stream_w,

        "deviceiocontrol" => handle_device_io_control,

        "mapviewoffile" => handle_map_view_of_file,

        "mapviewoffileex" => handle_map_view_of_file_ex,

        "unmapviewoffile" => handle_unmap_view_of_file,

        "flushviewoffile" => handle_flush_view_of_file,

        "createfilemappingw" => handle_create_file_mapping_w,

        "openfilemappingw" => ipc::handle_open_file_mapping_w,

        "openfilemappinga" => ipc::handle_open_file_mapping_a,

        // Mock-data stubs
        "heapdestroy" => handle_heap_destroy,

        "heapcompact" => handle_heap_compact,

        "heaplock" => handle_heap_lock,

        "heapqueryinformation" => handle_heap_query_information,

        "heapunlock" => handle_heap_unlock,

        "heapvalidate" => handle_heap_validate,

        "heapwalk" => handle_heap_walk,

        "isdebuggerpresent" => handle_is_debugger_present,

        "debugbreak" => handle_debug_break,

        "outputdebugstringa" => handle_output_debug_string_a,

        "outputdebugstringw" => handle_output_debug_string_w,

        "seterrormode" => handle_set_error_mode,

        "setdefaultdlldirectories" => handle_set_default_dll_directories,

        "setdlldirectoryw" => handle_set_dll_directory_w,

        "setsystemtime" => handle_set_system_time,

        "setprocessmitigationpolicy" => handle_set_process_mitigation_policy,

        "setthreaderrormode" => handle_set_thread_error_mode,

        "getcompressedfilesizea" => handle_get_compressed_file_size_a,

        "getcompressedfilesizew" => handle_get_compressed_file_size_w,

        "getvolumeinformationw" => handle_get_volume_information_w,

        "getvolumeinformationa" => handle_get_volume_information_a,

        "setvolumelabelw" => handle_set_volume_label_w,

        "getbinarytypew" => handle_get_binary_type_w,

        "wow64disablewow64fsredirection" | "wow64revertwow64fsredirection" => {
            handle_wow64_fs_redirection
        }

        "pathalloccombine" => handle_path_alloc_combine,

        "lockfile" => handle_lock_file,

        "unlockfile" => handle_unlock_file,

        "lockfileex" => handle_lock_file_ex,

        "unlockfileex" => handle_unlock_file_ex,

        "getfinalpathnamebyhandlew" => handle_get_final_path_name_by_handle_w,

        "replacefilew" => handle_replace_file_w,

        "replacefilea" => handle_replace_file_a,

        "setfilevaliddata" => handle_set_file_valid_data,

        "getlongpathnamew" => handle_get_long_path_name_w,

        "getlongpathnamea" => handle_get_long_path_name_a,

        "getshortpathnamew" => handle_get_short_path_name_w,

        "getshortpathnamea" => handle_get_short_path_name_a,

        "getcomputernamew" => handle_get_computer_name_w,

        "getcomputernamea" => handle_get_computer_name_a,

        "getcomputernameexw" => handle_get_computer_name_ex_w,

        "getprivateprofilestringw" => handle_get_private_profile_string_w,

        "getprofilestringa" => handle_get_profile_string_a,

        "getprofilestringw" => handle_get_profile_string_w,

        "getprocessheaps" => handle_get_process_heaps,

        "getprivateprofilestringa" => handle_get_private_profile_string_a,

        "getusernamew" => handle_get_user_name_w,

        "getusernamea" => handle_get_user_name_a,

        "getuserprofiledirectoryw" => handle_get_user_profile_directory_w,

        "getuserprofiledirectorya" => handle_get_user_profile_directory_a,

        "openthread" => handle_open_thread,

        "queryfullprocessimagenamew" => handle_query_full_process_image_name_w,

        "queryfullprocessimagenamea" => handle_query_full_process_image_name_a,

        "createjobobjectw" => handle_create_job_object_w,

        "createjobobjecta" => handle_create_job_object_a,

        "assignprocesstojobobject" => handle_assign_process_to_job_object,

        "terminateprocess" => handle_terminate_process,

        "terminatethread" => handle_terminate_thread,

        "suspendthread" => handle_suspend_thread,

        "getfileattributesexw" => handle_get_file_attributes_ex_w,

        "getfileattributesexa" => handle_get_file_attributes_ex_a,

        "signalobjectandwait" => handle_signal_object_and_wait,

        "backupread" => handle_backup_read,

        "backupseek" => handle_backup_seek,

        "backupwrite" => handle_backup_write,

        // Directory change notifications (FindFirst/Next/CloseChangeNotification,
        // ReadDirectoryChangesW — see kernel32/file_io/watch.rs).
        "findfirstchangenotificationw" => handle_find_first_change_notification_w,

        "findfirstchangenotificationa" => handle_find_first_change_notification_a,

        "findnextchangenotification" => handle_find_next_change_notification,

        "findclosechangenotification" => handle_find_close_change_notification,

        "readdirectorychangesw" => handle_read_directory_changes_w,

        // CreateProcess + process-wait surface (child guest sessions).
        // Process/thread attribute lists: the only consumer is
        // `CreateProcessW`'s `STARTUPINFOEXW` (kernel32/proc_attributes.rs).
        "initializeprocthreadattributelist" => handle_initialize_proc_thread_attribute_list,

        "updateprocthreadattribute" => handle_update_proc_thread_attribute,

        "deleteprocthreadattributelist" => handle_delete_proc_thread_attribute_list,

        "createprocessw" => handle_create_process_w,

        "createprocessa" => handle_create_process_a,

        "getexitcodeprocess" => handle_get_exit_code_process,

        "openprocess" => handle_open_process,

        // Phase-2 stub wave: boot-surface names for DOOM Retro / SDL2.
        "initializecriticalsectionex" => handle_initialize_critical_section_ex,

        "tryentercriticalsection" => handle_try_enter_critical_section,

        "createmutexw" => ipc::handle_create_mutex_w,

        "createmutexa" => ipc::handle_create_mutex_a,

        "releasemutex" => handle_release_mutex,

        "initializeslisthead" => handle_initialize_slist_head,

        "interlockedflushslist" => handle_interlocked_flush_slist,

        "interlockedpushentryslist" => handle_interlocked_push_entry_slist,

        "interlockedpopentryslist" => handle_interlocked_pop_entry_slist,

        "querydepthslist" => handle_query_depth_slist,

        "waitforsingleobjectex" => handle_wait_for_single_object_ex,

        "getmodulehandleexa" => handle_get_module_handle_ex_a,

        "getmodulehandleexw" => handle_get_module_handle_ex_w,

        "getprocessid" => handle_get_process_id,

        "rtlpctofileheader" => handle_rtl_pc_to_file_header,

        "rtladdfunctiontable" => handle_rtl_add_function_table,

        "rtldeletefunctiontable" => handle_rtl_delete_function_table,

        "rtllookupfunctionentry" => handle_rtl_lookup_function_entry,

        "rtlunwind" => handle_rtl_unwind,

        "rtlvirtualunwind" => context::handle_rtl_virtual_unwind,

        "comparestringa" => handle_compare_string_a,

        // The `Ex` forms take a locale name where these take an id; WIE has one
        // locale, so neither is looked at.
        "comparestringw" | "comparestringex" => handle_compare_string_w,

        "lcmapstringex" => handle_lc_map_string_w,

        "isvalidlocale" | "enumsystemlocalesa" | "enumsystemlocalesw" | "enumsystemlocalesex" => {
            handle_accepted_locale
        }

        "waitformultipleobjectsex" => |ctx| {
            if crate::win64_args::arg(&mut *ctx.engine, 4)? & 0xffff_ffff != 0
                && let Some(result) = apc::drain_ready_apcs(ctx)?
            {
                return Ok(result);
            }
            handle_wait_for_multiple_objects(ctx)
        },

        "createeventexw" => ipc::handle_create_event_ex_w,

        "createmutexexw" => ipc::handle_create_mutex_ex_w,

        "wtsgetactiveconsolesessionid" => handle_wts_get_active_console_session_id,

        "getvolumenameforvolumemountpointw" => handle_get_volume_name_for_volume_mount_point_w,

        "getvolumepathnamesforvolumenamew" => handle_get_volume_path_names_for_volume_name_w,

        "findfirstfileexw" => handle_find_first_file_ex_w,

        "movefileexw" => handle_move_file_ex_w,

        "peeknamedpipe" => os_floor::handle_peek_named_pipe,

        "setnamedpipehandlestate" => os_floor::handle_set_named_pipe_handle_state,

        "getoverlappedresult" => os_floor::handle_get_overlapped_result,

        "cancelio" => handle_cancel_io,

        "cancelsynchronousio" => ipc::handle_cancel_synchronous_io,

        "getsystempowerstatus" => handle_get_system_power_status,

        "setthreadexecutionstate" => handle_set_thread_execution_state,

        "setthreadinformation" => handle_set_thread_information,

        "setthreaddescription" => handle_set_thread_description,

        "getthreaddescription" => handle_get_thread_description,

        "setthreadpriority" => handle_set_thread_priority,

        "setthreadstackguarantee" => handle_set_thread_stack_guarantee,

        "setstdhandle" => handle_set_std_handle,

        "unhandledexceptionfilter" => handle_unhandled_exception_filter,

        "removevectoredexceptionhandler" => handle_remove_vectored_exception_handler,

        "systemtimetotzspecificlocaltime" => handle_system_time_to_tz_specific_local_time,

        "tzspecificlocaltimetosystemtime" => handle_tz_specific_local_time_to_system_time,

        "getlocaleinfoa" => handle_get_locale_info_a,

        "getdateformata" => handle_get_date_format_a,

        "getdateformatex" => handle_get_date_format_ex,

        "gettimeformata" => handle_get_time_format_a,

        "gettimeformatex" => handle_get_time_format_ex,

        "setthreadlocale" => handle_set_thread_locale,

        "getlocaleinfoex" => handle_get_locale_info_ex,

        "isbadstringptra" => handle_is_bad_string_ptr_a,

        "isbadstringptrw" => handle_is_bad_string_ptr_w,

        "localenametolcid" => handle_locale_name_to_lcid,

        "isvalidlocalename" => handle_is_valid_locale_name,

        "getversionexw" => handle_get_version_ex_w,

        "getenvironmentstringsa" => handle_get_environment_strings_a,

        "freeenvironmentstringsa" => handle_free_environment_strings_a,

        "verifyconsoleiohandle" => handle_verify_console_io_handle,

        "disablethreadlibrarycalls" => handle_disable_thread_library_calls,

        "freelibraryandexitthread" => handle_free_library_and_exit_thread,

        // Called only by the DLL notification routine.
        "__wie_dll_thread_attach" => {
            |ctx| crate::dll_lifecycle::handle_thread_notification(ctx, true)
        }

        "__wie_dll_thread_detach" => {
            |ctx| crate::dll_lifecycle::handle_thread_notification(ctx, false)
        }

        "__wie_dll_process_detach" => crate::dll_lifecycle::handle_process_detach,

        "__wie_dll_pthread_finish" => {
            |ctx| crate::pthread::finish_after_detach(ctx.engine, ctx.state)
        }

        "__wie_dll_loaded" => crate::dll_lifecycle::handle_loaded,

        "__wie_dll_load_failed" => crate::dll_lifecycle::handle_load_failed,

        // One UI language: the thread, user and system lists are the same list.
        "getthreadpreferreduilanguages"
        | "getuserpreferreduilanguages"
        | "getsystempreferreduilanguages" => handle_get_thread_preferred_ui_languages,

        "setthreadpreferreduilanguages" => handle_set_thread_preferred_ui_languages,

        "createwaitabletimerw" => waitable_timer::handle_create_waitable_timer_w,

        "createwaitabletimerexw" => waitable_timer::handle_create_waitable_timer_ex_w,

        "setwaitabletimer" | "setwaitabletimerex" => waitable_timer::handle_set_waitable_timer,

        "cancelwaitabletimer" => waitable_timer::handle_cancel_waitable_timer,

        "getuserdefaultlocalename" => handle_get_user_default_locale_name,

        "getuserdefaultlcid"
        | "getsystemdefaultlcid"
        | "getthreadlocale"
        | "getthreaduilanguage"
        | "getuserdefaultlangid"
        | "getsystemdefaultlangid"
        | "getuserdefaultuilanguage"
        | "getsystemdefaultuilanguage" => handle_fixed_locale_id,

        "verlanguagenamea" => crate::version::handle_ver_language_name_a,
        "verlanguagenamew" => crate::version::handle_ver_language_name_w,
        "versetconditionmask" => handle_ver_set_condition_mask,

        "verifyversioninfow" => handle_verify_version_info_w,

        "enumresourcenamesw"
        | "enumresourcenamesa"
        | "enumresourcelanguagesa"
        | "enumresourcelanguagesw" => handle_enum_resource_names_w,

        // Activation contexts. Wine's PE DLLs register the manifest they were
        // linked against from `DllMain`; `comdlg32` is the first that does so on
        // a path WIE reaches. See `kernel32/actctx.rs` for why one fake handle
        // carries the whole surface.
        "createactctxw" => handle_create_act_ctx_w,

        "createactctxa" => handle_create_act_ctx_a,

        "activateactctx" => handle_activate_act_ctx,

        "deactivateactctx" => handle_deactivate_act_ctx,

        "releaseactctx" => handle_release_act_ctx,

        "addrefactctx" => handle_add_ref_act_ctx,

        "getcurrentactctx" => handle_get_current_act_ctx,

        "findactctxsectionguid" => handle_find_act_ctx_section_guid,

        "findactctxsectionstringa" => handle_find_act_ctx_section_string_a,

        "findactctxsectionstringw" => handle_find_act_ctx_section_string_w,

        "delayloadfailurehook" => handle_delay_load_failure_hook,

        // The rest of the `comdlg32` boundary wave: the missing siblings of
        // handlers that already existed for the A or W spelling.
        "findresourceexw" => handle_find_resource_ex_w,
        "findresourcew" => handle_find_resource_w,

        "lstrcmpa" => handle_lstrcmp_a,

        "globalflags" => handle_global_flags,

        "globalrealloc" => handle_global_realloc,

        "getlocaleinfow" => handle_get_locale_info_w,

        "getnumberformatw" | "getnumberformatex" => handle_get_number_format,

        // Host OS floor hardening: IOCP, named pipes, Vista+ threadpool, job objects.
        "createiocompletionport" => os_floor::handle_create_io_completion_port,

        "postqueuedcompletionstatus" => os_floor::handle_post_queued_completion_status,

        "getqueuedcompletionstatus" => os_floor::handle_get_queued_completion_status,

        "getqueuedcompletionstatusex" => os_floor::handle_get_queued_completion_status_ex,

        "cancelioex" => os_floor::handle_cancel_io_ex,

        "getoverlappedresultex" => os_floor::handle_get_overlapped_result,

        "createnamedpipew" => os_floor::handle_create_named_pipe_w,

        "createnamedpipea" => os_floor::handle_create_named_pipe_a,

        "connectnamedpipe" => os_floor::handle_connect_named_pipe,

        "disconnectnamedpipe" => os_floor::handle_disconnect_named_pipe,

        "waitnamedpipew" => os_floor::handle_wait_named_pipe_w,

        "waitnamedpipea" => os_floor::handle_wait_named_pipe_a,

        "getnamedpipeinfo" => os_floor::handle_get_named_pipe_info,

        "getnamedpipehandlestatew" => os_floor::handle_get_named_pipe_handle_state_w,

        "transactnamedpipe" => os_floor::handle_transact_named_pipe,

        "callnamedpipew" => os_floor::handle_call_named_pipe_w,

        "callnamedpipea" => os_floor::handle_call_named_pipe_a,

        // Vista+ threadpool. The `Tp*` functions are the documented ones; the
        // older `CreateThreadpool*` spellings allocate the same objects and
        // return them directly instead of through an out-pointer.
        "tpallocwork" => os_floor::handle_tp_alloc_work,

        "createthreadpoolwork" => os_floor::handle_create_threadpool_work,

        "tppostwork" | "submitthreadpoolwork" => os_floor::handle_tp_post_work,

        "tpreleasework" | "closethreadpoolwork" => os_floor::handle_tp_release_work,

        "tpwaitforworkcallbacks" | "waitforthreadpoolworkcallbacks" => {
            os_floor::handle_tp_wait_for_work_callbacks
        }

        "tpalloctimer" => os_floor::handle_tp_alloc_timer,

        "createthreadpooltimer" => os_floor::handle_create_threadpool_timer,

        "tpsettimer" | "setthreadpooltimer" => os_floor::handle_tp_set_timer,

        "tpistimerset" | "isthreadpooltimerset" => os_floor::handle_tp_is_timer_set,

        "tpreleasetimer" | "closethreadpooltimer" => os_floor::handle_tp_release_timer,

        "tpwaitfortimercallbacks" | "waitforthreadpooltimercallbacks" => {
            os_floor::handle_tp_wait_for_timer_callbacks
        }

        "tpallocwait" => os_floor::handle_tp_alloc_wait,

        "createthreadpoolwait" => os_floor::handle_create_threadpool_wait,

        "tpsetwait" | "setthreadpoolwait" => os_floor::handle_tp_set_wait,

        "tpreleasewait" | "closethreadpoolwait" => os_floor::handle_tp_release_wait,

        "tpwaitforwaitcallbacks" | "waitforthreadpoolwaitcallbacks" => {
            os_floor::handle_tp_wait_for_wait_callbacks
        }

        "tpsimpletrypost" | "trysubmitthreadpoolcallback" => os_floor::handle_tp_simple_try_post,

        "queueuserworkitem" => os_floor::handle_queue_user_work_item,

        "registerwaitforsingleobject" => os_floor::handle_register_wait_for_single_object,

        "createtimerqueue" => os_floor::timer_queue::handle_create_timer_queue,

        "createtimerqueuetimer" => os_floor::timer_queue::handle_create_timer_queue_timer,

        "changetimerqueuetimer" => os_floor::timer_queue::handle_change_timer_queue_timer,

        "deletetimerqueuetimer" => os_floor::timer_queue::handle_delete_timer_queue_timer,

        "deletetimerqueue" => |ctx| os_floor::timer_queue::handle_delete_timer_queue(ctx, false),

        "deletetimerqueueex" => |ctx| os_floor::timer_queue::handle_delete_timer_queue(ctx, true),

        "unregisterwait" => |ctx| os_floor::handle_unregister_wait(ctx, false),

        "unregisterwaitex" => |ctx| os_floor::handle_unregister_wait(ctx, true),

        "createthreadpool" | "createthreadpoolcleanupgroup" => os_floor::handle_tp_create_pool,

        "closethreadpool"
        | "closethreadpoolcleanupgroup"
        | "closethreadpoolcleanupgroupmembers"
        | "startthreadpoolio"
        | "cancelthreadpoolio"
        | "setthreadpoolcallbackpool"
        | "setthreadpoolcallbacklibrary"
        | "setthreadpoolcallbackrunslong"
        | "setthreadpoolcallbackpriority"
        | "disassociatecurrentthreadfromcallback"
        | "seteventwhencallbackreturns"
        | "releasesemaphorewhencallbackreturns"
        | "releasemutexwhencallbackreturns"
        | "leavecriticalsectionwhencallbackreturns"
        | "freelibrarywhencallbackreturns" => os_floor::handle_tp_noop_void,

        "setthreadpoolthreadmaximum"
        | "setthreadpoolthreadminimum"
        | "callbackmayrunlong"
        | "setthreadpoolcallbackpersistent" => os_floor::handle_tp_noop_true,

        // Threadpool I/O completion lives on the IOCP surface, so the five
        // `…ThreadpoolIo` entry points are accepted and inert.
        "createthreadpoolio" | "closethreadpoolio" | "waitforthreadpooliocallbacks" => {
            os_floor::handle_tp_close
        }

        "openjobobjectw" => os_floor::handle_open_job_object_w,

        "openjobobjecta" => os_floor::handle_open_job_object_a,

        "setinformationjobobject" => os_floor::handle_set_information_job_object,

        "queryinformationjobobject" => os_floor::handle_query_information_job_object,

        "terminatejobobject" => os_floor::handle_terminate_job_object,

        "isprocessinjob" => os_floor::handle_is_process_in_job,

        _ => return crate::soft_dispatch::find(compat::DISPATCH, name),
    };
    Some(handler)
}

#[cfg(test)]
pub fn dispatch_kernel32_extra(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::run(ctx, soft_handler(name))
}

// Windows x64 CALL/thread entry frame: 0x20 home space + 0x8 return address.
const THREAD_ENTRY_HOME_AND_RET: usize = 0x28;

pub(crate) const CREATE_SUSPENDED: u32 = 0x4;
/// `DETACHED_PROCESS | CREATE_NEW_CONSOLE | CREATE_NO_WINDOW`: the child does not
/// get its parent's console.
pub(crate) const OTHER_CONSOLE: u32 = 0x8 | 0x10 | 0x0800_0000;
/// The child starts out ignoring Ctrl+C.
pub(crate) const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
/// `lpEnvironment` is UTF-16; without it the block is ANSI, in `CreateProcessW`
/// too.
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
/// `CreateThread`'s `dwCreationFlags` bit: `dwStackSize` is the whole
/// reservation rather than only the initial commit.
const STACK_SIZE_PARAM_IS_A_RESERVATION: u32 = 0x0001_0000;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const PAGE_READWRITE: u32 = 0x04;

/// Win32 `ERROR_NOT_ENOUGH_MEMORY` — the allocation failed.
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
/// `ERROR_NOT_SUPPORTED` — used when `WIE_MT=0` refuses `CreateThread`.
const ERROR_NOT_SUPPORTED_MT: u32 = 50;
/// `ERROR_TOO_MANY_POSTS` — semaphore release would exceed maximum.
const ERROR_TOO_MANY_POSTS: u32 = 298;
