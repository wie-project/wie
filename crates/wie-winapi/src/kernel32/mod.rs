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

/// Result of a non-blocking CS enter attempt.
pub(crate) enum EnterCsResult {
    Acquired,
    NeedPark,
}

// Try enter (or re-enter) a guest critical section for `owner_tid`.

// Leave a guest critical section owned by `owner_tid`.
//
// Returns `true` if the CS became fully unlocked (wake one waiter).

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

const FAKE_DISK_GIB: u64 = 1024 * 1024 * 1024;
/// ~100 GiB of 4 KiB clusters (8 sectors × 512).
const FAKE_DISK_CLUSTERS: u32 = 26_214_400;
/// Drive string payload: `C:\` + NUL + final NUL (TCHARs).
const LOGICAL_DRIVE_TCHARS: u32 = 4;

pub mod actctx;
mod apc;
pub mod clock;
pub mod environment;
pub mod file_io;
pub mod file_stages;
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
pub mod process_thread;
pub mod stack_alloc;
pub mod string;
pub mod sync;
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
    "getprocessheaps",
    "getconsolecp",
    "getconsolecursorinfo",
    "getconsolemode",
    "getconsoleoutputcp",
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
    "getlocaleinfoa",
    "getlocaleinfoex",
    "getlocaleinfow",
    "getcurrentactctx",
    "getthreadpreferreduilanguages",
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
    "lstrcatw",
    "lstrcpyw",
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
    "removevectoredexceptionhandler",
    "unlockfile",
    "unlockfileex",
    "unmapviewoffile",
    "flushviewoffile",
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
    "process32firstw",
    "process32nextw",
    "createsymboliclinkw",
    "compareobjecthandles",
    "getvolumepathnamew",
    "lcidtolocalename",
    "getusergeoid",
    "getgeoinfow",
    "getthreadgroupaffinity",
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

pub fn dispatch_kernel32_extra(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let lowercase_name = name.to_ascii_lowercase();
    match lowercase_name.as_str() {
        "virtualalloc" => Ok(Some(handle_virtual_alloc(ctx)?)),
        "virtualfree" => Ok(Some(handle_virtual_free(ctx)?)),
        "virtualprotect" => Ok(Some(handle_virtual_protect(ctx)?)),
        "virtualquery" => Ok(Some(handle_virtual_query(ctx)?)),
        "virtualqueryex" => Ok(Some(handle_virtual_query_ex(ctx)?)),
        "readprocessmemory" => Ok(Some(handle_read_process_memory(ctx)?)),
        // The `Ex` family and `WriteProcessMemory`: each names a process, and a
        // process that is not this session runs against the TARGET's address
        // space through the cross-process path (`crate::xproc_mem`). Chromium's
        // sandbox broker is the caller that matters: it allocates its child's
        // interception buffer with `VirtualAllocEx` and fills it with
        // `WriteProcessMemory` before the child executes an instruction.
        "virtualallocex" => Ok(Some(handle_virtual_alloc_ex(ctx)?)),
        "virtualfreeex" => Ok(Some(handle_virtual_free_ex(ctx)?)),
        "virtualprotectex" => Ok(Some(handle_virtual_protect_ex(ctx)?)),
        "writeprocessmemory" => Ok(Some(handle_write_process_memory(ctx)?)),
        // Advisory: TRUE means "the request was understood", and the ranges
        // fault in like any other guest page.
        "prefetchvirtualmemory" => Ok(Some(handle_prefetch_virtual_memory(ctx)?)),
        // The psapi module surface: Wine's `dbghelp` enumerates the process
        // modules through the `K32*` spellings on `kernelbase.dll`, which
        // `builtin_export_library` routes to the same handlers.
        "enumprocessmodulesex" | "k32enumprocessmodulesex" => {
            Ok(Some(handle_enum_process_modules_ex(ctx)?))
        }
        "getmoduleinformation" | "k32getmoduleinformation" => {
            Ok(Some(handle_get_module_information(ctx)?))
        }
        "getmodulefilenameexw" | "k32getmodulefilenameexw" => {
            Ok(Some(handle_get_module_file_name_ex_w(ctx)?))
        }
        "k32getmodulefilenameexa" => Ok(Some(handle_k32_get_module_file_name_ex_a(ctx)?)),
        "k32enumprocessmodules" => Ok(Some(handle_k32_enum_process_modules(ctx)?)),
        "k32enumprocesses" => Ok(Some(handle_k32_enum_processes(ctx)?)),
        "k32getmodulebasenamea" => Ok(Some(handle_k32_get_module_base_name_a(ctx)?)),
        "k32getmodulebasenamew" => Ok(Some(handle_k32_get_module_base_name_w(ctx)?)),
        "k32getprocessimagefilenamea" => Ok(Some(handle_k32_get_process_image_file_name_a(ctx)?)),
        "k32getprocessimagefilenamew" => Ok(Some(handle_k32_get_process_image_file_name_w(ctx)?)),
        "k32getprocessmemoryinfo" => Ok(Some(handle_k32_get_process_memory_info(ctx)?)),
        "k32getperformanceinfo" => Ok(Some(handle_k32_get_performance_info(ctx)?)),
        "freeresource" => Ok(Some(handle_free_resource(ctx)?)),
        // normaliz.dll — the DLL Wine's PE `kernelbase.dll` forwards to for
        // Unicode normalisation and IDN conversion.
        "normalizestring" => Ok(Some(handle_normalize_string(ctx)?)),
        "isnormalizedstring" => Ok(Some(handle_is_normalized_string(ctx)?)),
        "idntoascii" => Ok(Some(handle_idn_to_ascii(ctx)?)),
        "idntounicode" => Ok(Some(handle_idn_to_unicode(ctx)?)),
        "idntonameprepunicode" => Ok(Some(handle_idn_to_nameprep_unicode(ctx)?)),
        // Profile sections — Wine's `msacm32` / `avifil32` enumerate their
        // driver sections from `DllMain`, and `WritePrivateProfileString` is
        // how a shell layer persists a folder default.
        "getprivateprofilesectionw" => Ok(Some(handle_get_private_profile_section_w(ctx)?)),
        "getprivateprofilesectiona" => Ok(Some(handle_get_private_profile_section_a(ctx)?)),
        "writeprivateprofilestringw" => Ok(Some(handle_write_private_profile_string_w(ctx)?)),
        "copyfilew" => Ok(Some(handle_copy_file_w(ctx)?)),
        "copyfilea" => Ok(Some(handle_copy_file_a(ctx)?)),
        "lstrcmpia" => Ok(Some(handle_lstrcmpi_a(ctx)?)),
        "isbadreadptr" => Ok(Some(handle_is_bad_read_ptr(ctx)?)),
        "systemtimetofiletime" => Ok(Some(handle_system_time_to_file_time(ctx)?)),
        "processidtosessionid" => Ok(Some(handle_process_id_to_session_id(ctx)?)),
        "getnativesysteminfo" => Ok(Some(handle_get_native_system_info(ctx)?)),
        "geterrormode" => Ok(Some(handle_get_error_mode(ctx)?)),
        "switchtothread" => Ok(Some(handle_switch_to_thread(ctx)?)),
        // No fiber API exists here, so no thread was ever converted to one.
        "isthreadafiber" => Ok(Some(ctx.finish(0)?)),
        "k32queryworkingsetex" => Ok(Some(handle_k32_query_working_set_ex(ctx)?)),
        "getprocessiocounters" => Ok(Some(handle_get_process_io_counters(ctx)?)),
        "queryprocesscycletime" | "querythreadcycletime" => Ok(Some(handle_query_cycle_time(ctx)?)),
        "getthreadpriorityboost" => Ok(Some(handle_get_thread_priority_boost(ctx)?)),
        "setthreadpriorityboost"
        | "setprocessinformation"
        | "powersetrequest"
        | "powerclearrequest"
        | "needcurrentdirectoryforexepathw" => Ok(Some(handle_accepted_hint(ctx)?)),
        "powercreaterequest" => Ok(Some(handle_power_create_request(ctx)?)),
        "setfilecompletionnotificationmodes" => {
            Ok(Some(handle_set_file_completion_notification_modes(ctx)?))
        }
        "getnamedpipeclientprocessid" | "getnamedpipeserverprocessid" => {
            Ok(Some(handle_get_named_pipe_process_id(ctx)?))
        }
        "getcurrentpackagefullname" => Ok(Some(handle_get_current_package_family_name(ctx)?)),
        "getpackagesbypackagefamily" => Ok(Some(handle_get_packages_by_package_family(ctx)?)),
        "getpackagepathbyfullname" => Ok(Some(handle_get_package_path_by_full_name(ctx)?)),
        "createtoolhelp32snapshot" => Ok(Some(handle_create_toolhelp32_snapshot(ctx)?)),
        "process32firstw" | "process32nextw" => Ok(Some(handle_process32_next(ctx)?)),
        "createsymboliclinkw" => Ok(Some(handle_create_symbolic_link_w(ctx)?)),
        "compareobjecthandles" => Ok(Some(handle_compare_object_handles(ctx)?)),
        "getvolumepathnamew" => Ok(Some(handle_get_volume_path_name_w(ctx)?)),
        "lcidtolocalename" => Ok(Some(handle_lcid_to_locale_name(ctx)?)),
        "getusergeoid" => Ok(Some(handle_get_user_geo_id(ctx)?)),
        "getgeoinfow" => Ok(Some(handle_get_geo_info_w(ctx)?)),
        "getthreadgroupaffinity" => Ok(Some(handle_get_thread_group_affinity(ctx)?)),
        "registerapplicationrestart" => Ok(Some(handle_register_application_restart(ctx)?)),
        "reopenfile" => Ok(Some(handle_reopen_file(ctx)?)),
        "sleepex" => Ok(Some(apc::handle_sleep_ex(ctx)?)),
        "queueuserapc" => Ok(Some(apc::handle_queue_user_apc(ctx)?)),
        // Host time is already sub-microsecond; the precise variant only
        // differs on Windows, where the plain one ticks at ~15 ms.
        "getsystemtimepreciseasfiletime" => Ok(Some(handle_get_system_time_as_file_time(ctx)?)),
        "queryunbiasedinterrupttime" | "queryunbiasedinterrupttimeprecise" => {
            Ok(Some(handle_query_unbiased_interrupt_time(ctx)?))
        }
        "virtuallock" => Ok(Some(handle_virtual_lock(ctx)?)),
        "virtualunlock" => Ok(Some(handle_virtual_unlock(ctx)?)),
        "arefileapisansi" => Ok(Some(handle_are_file_apis_ansi(ctx)?)),
        "checkremotedebuggerpresent" => Ok(Some(handle_check_remote_debugger_present(ctx)?)),
        "rtlcapturestackbacktrace" => Ok(Some(handle_rtl_capture_stack_back_trace(ctx)?)),
        "getpriorityclass" => Ok(Some(handle_get_priority_class(ctx)?)),
        "setpriorityclass" => Ok(Some(handle_set_priority_class(ctx)?)),
        "getprocesshandlecount" => Ok(Some(handle_get_process_handle_count(ctx)?)),
        "getprocessinformation" => Ok(Some(handle_get_process_information(ctx)?)),
        "getprocessmitigationpolicy" => Ok(Some(handle_get_process_mitigation_policy(ctx)?)),
        // Package identity: WIE runs unpackaged binaries, so the honest answer
        // is APPMODEL_ERROR_NO_PACKAGE. Chromium and Electron probe these to
        // decide whether they are packaged.
        "getdynamictimezoneinformation" => Ok(Some(handle_get_dynamic_time_zone_information(ctx)?)),
        "getpackagefamilyname" => Ok(Some(handle_get_package_family_name(ctx)?)),
        "getcurrentpackagefamilyname" => Ok(Some(handle_get_current_package_family_name(ctx)?)),
        "getproductinfo" => Ok(Some(handle_get_product_info(ctx)?)),
        "getsystemtimeadjustment" => Ok(Some(handle_get_system_time_adjustment(ctx)?)),
        "getcurrentprocessornumber" => Ok(Some(handle_get_current_processor_number(ctx)?)),
        "getactiveprocessorcount" | "getmaximumprocessorcount" => {
            Ok(Some(process_thread::handle_get_processor_count(ctx)?))
        }
        "getactiveprocessorgroupcount" | "getmaximumprocessorgroupcount" => {
            Ok(Some(process_thread::handle_get_processor_group_count(ctx)?))
        }
        "flushprocesswritebuffers" => Ok(Some(handle_flush_process_write_buffers(ctx)?)),
        "initializesrwlock" => Ok(Some(handle_initialize_srw_lock(ctx)?)),
        "acquiresrwlockexclusive" => Ok(Some(handle_acquire_srw_lock_exclusive(ctx)?)),
        "tryacquiresrwlockexclusive" => Ok(Some(handle_try_acquire_srw_lock_exclusive(ctx)?)),
        "releasesrwlockexclusive" => Ok(Some(handle_release_srw_lock_exclusive(ctx)?)),
        "acquiresrwlockshared" => Ok(Some(handle_acquire_srw_lock_shared(ctx)?)),
        "tryacquiresrwlockshared" => Ok(Some(handle_try_acquire_srw_lock_shared(ctx)?)),
        "releasesrwlockshared" => Ok(Some(handle_release_srw_lock_shared(ctx)?)),
        "initializeconditionvariable" => Ok(Some(handle_initialize_condition_variable(ctx)?)),
        "wakeallconditionvariable" => Ok(Some(handle_wake_all_condition_variable(ctx)?)),
        "sleepconditionvariablecs" => Ok(Some(handle_sleep_condition_variable_cs(ctx)?)),
        "sleepconditionvariablesrw" => Ok(Some(handle_sleep_condition_variable_srw(ctx)?)),
        "wakeconditionvariable" => Ok(Some(handle_wake_condition_variable(ctx)?)),
        "waitonaddress" => Ok(Some(handle_wait_on_address(ctx)?)),
        "wakebyaddresssingle" => Ok(Some(handle_wake_by_address_single(ctx)?)),
        "wakebyaddressall" => Ok(Some(handle_wake_by_address_all(ctx)?)),
        "flushinstructioncache" => Ok(Some(handle_flush_instruction_cache(ctx)?)),
        "initonceinitialize" => Ok(Some(handle_init_once_initialize(ctx)?)),
        "initoncebegininitialize" => Ok(Some(handle_init_once_begin_initialize(ctx)?)),
        "initoncecomplete" => Ok(Some(handle_init_once_complete(ctx)?)),
        "initonceexecuteonce" => Ok(Some(handle_init_once_execute_once(ctx)?)),
        "tlssetvalue" => Ok(Some(handle_tls_set_value(ctx)?)),
        "tlsalloc" => Ok(Some(handle_tls_alloc(ctx)?)),
        "tlsfree" => Ok(Some(handle_tls_free(ctx)?)),
        // MT.2 / MT.3
        "createthread" => Ok(Some(handle_create_thread(ctx)?)),
        "createremotethread" => Ok(Some(handle_create_remote_thread(ctx)?)),
        "exitthread" => Ok(Some(handle_exit_thread(ctx)?)),
        "getexitcodethread" => Ok(Some(handle_get_exit_code_thread(ctx)?)),
        "waitforsingleobject" => Ok(Some(handle_wait_for_single_object(ctx)?)),
        "createeventw" => Ok(Some(ipc::handle_create_event_w(ctx)?)),
        "createeventa" => Ok(Some(ipc::handle_create_event_a(ctx)?)),
        "setevent" => Ok(Some(handle_set_event(ctx)?)),
        "resetevent" => Ok(Some(handle_reset_event(ctx)?)),
        "getcurrentthread" => Ok(Some(handle_get_current_thread(ctx)?)),
        // MT.4 Interlocked* (host atomics on soft-translated guest memory)
        "interlockedincrement" => Ok(Some(handle_interlocked_increment(ctx)?)),
        "interlockeddecrement" => Ok(Some(handle_interlocked_decrement(ctx)?)),
        "interlockedexchange" => Ok(Some(handle_interlocked_exchange(ctx)?)),
        "interlockedcompareexchange" => Ok(Some(handle_interlocked_compare_exchange(ctx)?)),
        "interlockedexchangeadd" => Ok(Some(handle_interlocked_exchange_add(ctx)?)),
        "interlockedincrement64" => Ok(Some(handle_interlocked_increment64(ctx)?)),
        "interlockeddecrement64" => Ok(Some(handle_interlocked_decrement64(ctx)?)),
        "interlockedexchange64" => Ok(Some(handle_interlocked_exchange64(ctx)?)),
        "interlockedcompareexchange64" => Ok(Some(handle_interlocked_compare_exchange64(ctx)?)),
        "interlockedexchangeadd64" => Ok(Some(handle_interlocked_exchange_add64(ctx)?)),
        // Real-tool surface (7z / CRT-linked PE)
        "getversion" => Ok(Some(handle_get_version(ctx)?)),
        "getmodulehandlew" => Ok(Some(handle_get_module_handle_w(ctx)?)),
        "lstrlenw" => Ok(Some(handle_lstrlen_w(ctx)?)),
        "lstrcpyw" => Ok(Some(handle_lstrcpy_w(ctx)?)),
        "lstrcatw" => Ok(Some(handle_lstrcat_w(ctx)?)),
        // Console / process identity
        "allocconsole" => Ok(Some(handle_alloc_console(&mut ctx.console())?)),
        "attachconsole" => Ok(Some(handle_attach_console(&mut ctx.console())?)),
        "createconsolescreenbuffer" => Ok(Some(handle_create_console_screen_buffer(
            &mut ctx.console(),
        )?)),
        "fillconsoleoutputattribute" => Ok(Some(handle_fill_console_output_attribute(
            &mut ctx.console(),
        )?)),
        "fillconsoleoutputcharactera" => Ok(Some(handle_fill_console_output_character_a(
            &mut ctx.console(),
        )?)),
        "fillconsoleoutputcharacterw" => Ok(Some(handle_fill_console_output_character_w(
            &mut ctx.console(),
        )?)),
        "flushconsoleinputbuffer" => {
            Ok(Some(handle_flush_console_input_buffer(&mut ctx.console())?))
        }
        "freeconsole" => Ok(Some(handle_free_console(&mut ctx.console())?)),
        "getconsolecp" => Ok(Some(handle_get_console_cp(&mut ctx.console())?)),
        "getconsolecursorinfo" => Ok(Some(handle_get_console_cursor_info(&mut ctx.console())?)),
        "getconsoleoutputcp" => Ok(Some(handle_get_console_output_cp(&mut ctx.console())?)),
        "getconsolescreenbufferinfo" => Ok(Some(handle_get_console_screen_buffer_info(
            &mut ctx.console(),
        )?)),
        "getconsoletitlea" => Ok(Some(handle_get_console_title_a(&mut ctx.console())?)),
        "getconsoletitlew" => Ok(Some(handle_get_console_title_w(&mut ctx.console())?)),
        "getconsolewindow" => Ok(Some(handle_get_console_window(&mut ctx.console())?)),
        "getlargestconsolewindowsize" => Ok(Some(handle_get_largest_console_window_size(
            &mut ctx.console(),
        )?)),
        "getnumberofconsoleinputevents" => Ok(Some(handle_get_number_of_console_input_events(
            &mut ctx.console(),
        )?)),
        "getnumberofconsolemousebuttons" => Ok(Some(handle_get_number_of_console_mouse_buttons(
            &mut ctx.console(),
        )?)),
        "peekconsoleinputa" => Ok(Some(handle_peek_console_input_a(&mut ctx.console())?)),
        "readconsoleinputa" => Ok(Some(handle_read_console_input_a(&mut ctx.console())?)),
        "peekconsoleinputw" => Ok(Some(handle_peek_console_input_w(&mut ctx.console())?)),
        "readconsoleinputw" => Ok(Some(handle_read_console_input_w(&mut ctx.console())?)),
        "readconsolew" => Ok(Some(handle_read_console_w(&mut ctx.console())?)),
        "readconsolea" => Ok(Some(handle_read_console_a(&mut ctx.console())?)),
        "scrollconsolescreenbufferw" => Ok(Some(handle_scroll_console_screen_buffer_w(
            &mut ctx.console(),
        )?)),
        "setconsoleactivescreenbuffer" => Ok(Some(handle_set_console_active_screen_buffer(
            &mut ctx.console(),
        )?)),
        "setconsolecp" => Ok(Some(handle_set_console_cp(&mut ctx.console())?)),
        "setconsolecursorinfo" => Ok(Some(handle_set_console_cursor_info(&mut ctx.console())?)),
        "setconsolemode" => Ok(Some(handle_set_console_mode(&mut ctx.console())?)),
        "getconsolemode" => Ok(Some(handle_get_console_mode(&mut ctx.console())?)),
        "setconsoleoutputcp" => Ok(Some(handle_set_console_output_cp(&mut ctx.console())?)),
        "setconsolescreenbuffersize" => Ok(Some(handle_set_console_screen_buffer_size(
            &mut ctx.console(),
        )?)),
        "setconsolecursorposition" => Ok(Some(handle_set_console_cursor_position(
            &mut ctx.console(),
        )?)),
        "setconsolectrlhandler" => Ok(Some(handle_set_console_ctrl_handler(&mut ctx.console())?)),
        "setconsoletitlea" => Ok(Some(handle_set_console_title_a(&mut ctx.console())?)),
        "setconsoletitlew" => Ok(Some(handle_set_console_title_w(&mut ctx.console())?)),
        "setconsolewindowinfo" => Ok(Some(handle_set_console_window_info(&mut ctx.console())?)),
        "writeconsolew" => Ok(Some(handle_write_console_w(&mut ctx.console())?)),
        "writeconsolea" => Ok(Some(handle_write_console_a(&mut ctx.console())?)),
        "writeconsoleoutputcharactera" => Ok(Some(handle_write_console_output_character_a(
            &mut ctx.console(),
        )?)),
        "writeconsoleoutputcharacterw" => Ok(Some(handle_write_console_output_character_w(
            &mut ctx.console(),
        )?)),
        "writeconsoleoutputattribute" => Ok(Some(handle_write_console_output_attribute(
            &mut ctx.console(),
        )?)),
        "gettickcount64" => Ok(Some(handle_get_tick_count_64(ctx)?)),
        "getenvironmentvariablew" => Ok(Some(handle_get_environment_variable_w(ctx)?)),
        "getenvironmentvariablea" => Ok(Some(handle_get_environment_variable_a(ctx)?)),
        "setenvironmentvariablew" => Ok(Some(handle_set_environment_variable_w(ctx)?)),
        "setenvironmentvariablea" => Ok(Some(handle_set_environment_variable_a(ctx)?)),
        "expandenvironmentstringsw" => Ok(Some(handle_expand_environment_strings_w(ctx)?)),
        "expandenvironmentstringsa" => Ok(Some(handle_expand_environment_strings_a(ctx)?)),
        "setfileapistooem" => Ok(Some(handle_set_file_apis_to_oem(ctx)?)),
        "queryperformancefrequency" => Ok(Some(handle_query_performance_frequency(ctx)?)),
        "getsysteminfo" => Ok(Some(handle_get_system_info(ctx)?)),
        "getlogicalprocessorinformation" => {
            Ok(Some(handle_get_logical_processor_information(ctx)?))
        }
        "getlogicalprocessorinformationex" => {
            Ok(Some(handle_get_logical_processor_information_ex(ctx)?))
        }
        "isprocessorfeaturepresent" => Ok(Some(handle_is_processor_feature_present(ctx)?)),
        "searchpathw" => Ok(Some(handle_search_path_w(ctx)?)),
        "searchpatha" => Ok(Some(handle_search_path_a(ctx)?)),
        "iswow64process" => Ok(Some(handle_is_wow64_process(ctx)?)),
        "iswow64process2" => Ok(Some(handle_is_wow64_process2(ctx)?)),
        "comparestringordinal" => Ok(Some(handle_compare_string_ordinal(ctx)?)),
        "lstrcmpiw" => Ok(Some(handle_lstrcmpi_w(ctx)?)),
        "lstrcmpw" => Ok(Some(handle_lstrcmp_w(ctx)?)),
        "addatomw" => Ok(Some(handle_add_atom_w(ctx)?)),
        "addvectoredexceptionhandler" => Ok(Some(handle_add_vectored_exception_handler(ctx)?)),
        "deleteatom" | "deleteatomw" => Ok(Some(handle_global_delete_atom(ctx)?)),
        "globaladdatomw" => Ok(Some(handle_global_add_atom_w(ctx)?)),
        "getatomnamew" => Ok(Some(handle_get_atom_name_w(ctx)?)),
        "globalmemorystatusex" => Ok(Some(handle_global_memory_status_ex(ctx)?)),
        "getprocesstimes" => Ok(Some(handle_get_process_times(ctx)?)),
        "getlargepageminimum" => Ok(Some(handle_get_large_page_minimum(ctx)?)),
        "getprocessaffinitymask" => Ok(Some(handle_get_process_affinity_mask(ctx)?)),
        "setprocessaffinitymask" => Ok(Some(handle_set_process_affinity_mask(ctx)?)),
        "setprocessshutdownparameters" => Ok(Some(handle_set_process_shutdown_parameters(ctx)?)),
        "setthreadaffinitymask" => Ok(Some(handle_set_thread_affinity_mask(ctx)?)),
        "comparefiletime" => Ok(Some(handle_compare_file_time(ctx)?)),
        "localfiletimetofiletime" => Ok(Some(handle_local_file_time_to_file_time(ctx)?)),
        "filetimetodosdatetime" => Ok(Some(handle_file_time_to_dos_date_time(ctx)?)),
        "dosdatetimetofiletime" => Ok(Some(handle_dos_date_time_to_file_time(ctx)?)),
        "getdiskfreespaceexw" => Ok(Some(handle_get_disk_free_space_ex_w(ctx)?)),
        "getdiskfreespacew" => Ok(Some(handle_get_disk_free_space_w(ctx)?)),
        "getlogicaldrivestringsw" => Ok(Some(handle_get_logical_drive_strings_w(ctx)?)),
        "setfileattributesw" => Ok(Some(handle_set_file_attributes_w(ctx)?)),
        "getfileinformationbyhandleex" => Ok(Some(handle_get_file_information_by_handle_ex(ctx)?)),
        "setfileinformationbyhandle" => Ok(Some(handle_set_file_information_by_handle(ctx)?)),
        "setfiletime" => Ok(Some(handle_set_file_time(ctx)?)),
        "formatmessagea" => Ok(Some(handle_format_message_a(ctx)?)),
        "formatmessagew" => Ok(Some(handle_format_message_w(ctx)?)),
        "resumethread" => Ok(Some(handle_resume_thread(ctx)?)),
        "resolvedelayloadedapi" => Ok(Some(handle_resolve_delay_loaded_api(ctx)?)),
        "createsemaphorew" => Ok(Some(ipc::handle_create_semaphore_w(ctx)?)),
        "createsemaphorea" => Ok(Some(ipc::handle_create_semaphore_a(ctx)?)),
        "opensemaphorew" => Ok(Some(ipc::handle_open_semaphore_w(ctx)?)),
        "opensemaphorea" => Ok(Some(ipc::handle_open_semaphore_a(ctx)?)),
        "createpipe" => Ok(Some(ipc::handle_create_pipe(ctx)?)),
        "sethandleinformation" => Ok(Some(ipc::handle_set_handle_information(ctx)?)),
        "gethandleinformation" => Ok(Some(ipc::handle_get_handle_information(ctx)?)),
        "releasesemaphore" => Ok(Some(handle_release_semaphore(ctx)?)),
        "openeventw" => Ok(Some(ipc::handle_open_event_w(ctx)?)),
        "openeventa" => Ok(Some(ipc::handle_open_event_a(ctx)?)),
        "openmutexw" => Ok(Some(ipc::handle_open_mutex_w(ctx)?)),
        "openmutexa" => Ok(Some(ipc::handle_open_mutex_a(ctx)?)),
        "waitformultipleobjects" => Ok(Some(handle_wait_for_multiple_objects(ctx)?)),
        "movefilewithprogressw" => Ok(Some(handle_move_file_with_progress_w(ctx)?)),
        "createhardlinkw" => Ok(Some(handle_create_hard_link_w(ctx)?)),
        "duplicatehandle" => Ok(Some(handle_duplicate_handle(ctx)?)),
        "getthreadid" => Ok(Some(handle_get_thread_id(ctx)?)),
        "getthreadpriority" => Ok(Some(handle_get_thread_priority(ctx)?)),
        "getthreadtimes" => Ok(Some(handle_get_thread_times(ctx)?)),
        "raiseexception" => Ok(Some(handle_raise_exception(ctx)?)),
        "rtlcapturecontext" => Ok(Some(handle_rtl_capture_context(ctx)?)),
        "rtlunwindex" => Ok(Some(handle_rtl_unwind_ex(ctx)?)),
        "findfirststreamw" => Ok(Some(handle_find_first_stream_w(ctx)?)),
        "findnextstreamw" => Ok(Some(handle_find_next_stream_w(ctx)?)),
        "deviceiocontrol" => Ok(Some(handle_device_io_control(ctx)?)),
        "discardvirtualmemory" => Ok(Some(handle_discard_virtual_memory(ctx)?)),
        "mapviewoffile" => Ok(Some(handle_map_view_of_file(ctx)?)),
        "mapviewoffileex" => Ok(Some(handle_map_view_of_file_ex(ctx)?)),
        "unmapviewoffile" => Ok(Some(handle_unmap_view_of_file(ctx)?)),
        "flushviewoffile" => Ok(Some(handle_flush_view_of_file(ctx)?)),
        "createfilemappingw" => Ok(Some(handle_create_file_mapping_w(ctx)?)),
        "openfilemappingw" => Ok(Some(ipc::handle_open_file_mapping_w(ctx)?)),
        "openfilemappinga" => Ok(Some(ipc::handle_open_file_mapping_a(ctx)?)),
        // Mock-data stubs
        "heapdestroy" => Ok(Some(handle_heap_destroy(ctx)?)),
        "heapcompact" => Ok(Some(handle_heap_compact(ctx)?)),
        "heaplock" => Ok(Some(handle_heap_lock(ctx)?)),
        "heapqueryinformation" => Ok(Some(handle_heap_query_information(ctx)?)),
        "heapunlock" => Ok(Some(handle_heap_unlock(ctx)?)),
        "heapvalidate" => Ok(Some(handle_heap_validate(ctx)?)),
        "heapwalk" => Ok(Some(handle_heap_walk(ctx)?)),
        "isdebuggerpresent" => Ok(Some(handle_is_debugger_present(ctx)?)),
        "debugbreak" => Ok(Some(handle_debug_break(ctx)?)),
        "outputdebugstringa" => Ok(Some(handle_output_debug_string_a(ctx)?)),
        "outputdebugstringw" => Ok(Some(handle_output_debug_string_w(ctx)?)),
        "seterrormode" => Ok(Some(handle_set_error_mode(ctx)?)),
        "setdefaultdlldirectories" => Ok(Some(handle_set_default_dll_directories(ctx)?)),
        "setprocessmitigationpolicy" => Ok(Some(handle_set_process_mitigation_policy(ctx)?)),
        "setthreaderrormode" => Ok(Some(handle_set_thread_error_mode(ctx)?)),
        "getcompressedfilesizea" => Ok(Some(handle_get_compressed_file_size_a(ctx)?)),
        "getcompressedfilesizew" => Ok(Some(handle_get_compressed_file_size_w(ctx)?)),
        "getvolumeinformationw" => Ok(Some(handle_get_volume_information_w(ctx)?)),
        "getvolumeinformationa" => Ok(Some(handle_get_volume_information_a(ctx)?)),
        "lockfile" => Ok(Some(handle_lock_file(ctx)?)),
        "unlockfile" => Ok(Some(handle_unlock_file(ctx)?)),
        "lockfileex" => Ok(Some(handle_lock_file_ex(ctx)?)),
        "unlockfileex" => Ok(Some(handle_unlock_file_ex(ctx)?)),
        "getfinalpathnamebyhandlew" => Ok(Some(handle_get_final_path_name_by_handle_w(ctx)?)),
        "replacefilew" => Ok(Some(handle_replace_file_w(ctx)?)),
        "replacefilea" => Ok(Some(handle_replace_file_a(ctx)?)),
        "setfilevaliddata" => Ok(Some(handle_set_file_valid_data(ctx)?)),
        "getlongpathnamew" => Ok(Some(handle_get_long_path_name_w(ctx)?)),
        "getlongpathnamea" => Ok(Some(handle_get_long_path_name_a(ctx)?)),
        "getshortpathnamew" => Ok(Some(handle_get_short_path_name_w(ctx)?)),
        "getshortpathnamea" => Ok(Some(handle_get_short_path_name_a(ctx)?)),
        "getcomputernamew" => Ok(Some(handle_get_computer_name_w(ctx)?)),
        "getcomputernamea" => Ok(Some(handle_get_computer_name_a(ctx)?)),
        "getcomputernameexw" => Ok(Some(handle_get_computer_name_ex_w(ctx)?)),
        "getprivateprofilestringw" => Ok(Some(handle_get_private_profile_string_w(ctx)?)),
        "getprocessheaps" => Ok(Some(handle_get_process_heaps(ctx)?)),
        "getprivateprofilestringa" => Ok(Some(handle_get_private_profile_string_a(ctx)?)),
        "getusernamew" => Ok(Some(handle_get_user_name_w(ctx)?)),
        "getusernamea" => Ok(Some(handle_get_user_name_a(ctx)?)),
        "getuserprofiledirectoryw" => Ok(Some(handle_get_user_profile_directory_w(ctx)?)),
        "getuserprofiledirectorya" => Ok(Some(handle_get_user_profile_directory_a(ctx)?)),
        "openthread" => Ok(Some(handle_open_thread(ctx)?)),
        "queryfullprocessimagenamew" => Ok(Some(handle_query_full_process_image_name_w(ctx)?)),
        "queryfullprocessimagenamea" => Ok(Some(handle_query_full_process_image_name_a(ctx)?)),
        "createjobobjectw" => Ok(Some(handle_create_job_object_w(ctx)?)),
        "createjobobjecta" => Ok(Some(handle_create_job_object_a(ctx)?)),
        "assignprocesstojobobject" => Ok(Some(handle_assign_process_to_job_object(ctx)?)),
        "terminateprocess" => Ok(Some(handle_terminate_process(ctx)?)),
        "terminatethread" => Ok(Some(handle_terminate_thread(ctx)?)),
        "suspendthread" => Ok(Some(handle_suspend_thread(ctx)?)),
        "getfileattributesexw" => Ok(Some(handle_get_file_attributes_ex_w(ctx)?)),
        "getfileattributesexa" => Ok(Some(handle_get_file_attributes_ex_a(ctx)?)),
        "signalobjectandwait" => Ok(Some(handle_signal_object_and_wait(ctx)?)),
        "backupread" => Ok(Some(handle_backup_read(ctx)?)),
        "backupseek" => Ok(Some(handle_backup_seek(ctx)?)),
        "backupwrite" => Ok(Some(handle_backup_write(ctx)?)),
        // Directory change notifications (FindFirst/Next/CloseChangeNotification,
        // ReadDirectoryChangesW — see kernel32/file_io/watch.rs).
        "findfirstchangenotificationw" => Ok(Some(handle_find_first_change_notification_w(ctx)?)),
        "findfirstchangenotificationa" => Ok(Some(handle_find_first_change_notification_a(ctx)?)),
        "findnextchangenotification" => Ok(Some(handle_find_next_change_notification(ctx)?)),
        "findclosechangenotification" => Ok(Some(handle_find_close_change_notification(ctx)?)),
        "readdirectorychangesw" => Ok(Some(handle_read_directory_changes_w(ctx)?)),
        // CreateProcess + process-wait surface (child guest sessions).
        // Process/thread attribute lists: the only consumer is
        // `CreateProcessW`'s `STARTUPINFOEXW` (kernel32/proc_attributes.rs).
        "initializeprocthreadattributelist" => {
            Ok(Some(handle_initialize_proc_thread_attribute_list(ctx)?))
        }
        "updateprocthreadattribute" => Ok(Some(handle_update_proc_thread_attribute(ctx)?)),
        "deleteprocthreadattributelist" => Ok(Some(handle_delete_proc_thread_attribute_list(ctx)?)),
        "createprocessw" => Ok(Some(handle_create_process_w(ctx)?)),
        "createprocessa" => Ok(Some(handle_create_process_a(ctx)?)),
        "getexitcodeprocess" => Ok(Some(handle_get_exit_code_process(ctx)?)),
        "openprocess" => Ok(Some(handle_open_process(ctx)?)),
        // Phase-2 stub wave: boot-surface names for DOOM Retro / SDL2.
        "initializecriticalsectionex" => Ok(Some(handle_initialize_critical_section_ex(ctx)?)),
        "tryentercriticalsection" => Ok(Some(handle_try_enter_critical_section(ctx)?)),
        "createmutexw" => Ok(Some(ipc::handle_create_mutex_w(ctx)?)),
        "createmutexa" => Ok(Some(ipc::handle_create_mutex_a(ctx)?)),
        "releasemutex" => Ok(Some(handle_release_mutex(ctx)?)),
        "initializeslisthead" => Ok(Some(handle_initialize_slist_head(ctx)?)),
        "interlockedflushslist" => Ok(Some(handle_interlocked_flush_slist(ctx)?)),
        "interlockedpushentryslist" => Ok(Some(handle_interlocked_push_entry_slist(ctx)?)),
        "interlockedpopentryslist" => Ok(Some(handle_interlocked_pop_entry_slist(ctx)?)),
        "querydepthslist" => Ok(Some(handle_query_depth_slist(ctx)?)),
        "waitforsingleobjectex" => Ok(Some(handle_wait_for_single_object_ex(ctx)?)),
        "getmodulehandleexa" => Ok(Some(handle_get_module_handle_ex_a(ctx)?)),
        "getmodulehandleexw" => Ok(Some(handle_get_module_handle_ex_w(ctx)?)),
        "getprocessid" => Ok(Some(handle_get_process_id(ctx)?)),
        "rtlpctofileheader" => Ok(Some(handle_rtl_pc_to_file_header(ctx)?)),
        "rtladdfunctiontable" => Ok(Some(handle_rtl_add_function_table(ctx)?)),
        "rtldeletefunctiontable" => Ok(Some(handle_rtl_delete_function_table(ctx)?)),
        "rtllookupfunctionentry" => Ok(Some(handle_rtl_lookup_function_entry(ctx)?)),
        "rtlunwind" => Ok(Some(handle_rtl_unwind(ctx)?)),
        "rtlvirtualunwind" => Ok(Some(handle_rtl_virtual_unwind(ctx)?)),
        "comparestringa" => Ok(Some(handle_compare_string_a(ctx)?)),
        "comparestringw" => Ok(Some(handle_compare_string_w(ctx)?)),
        "findfirstfileexw" => Ok(Some(handle_find_first_file_ex_w(ctx)?)),
        "movefileexw" => Ok(Some(handle_move_file_ex_w(ctx)?)),
        "peeknamedpipe" => Ok(Some(os_floor::handle_peek_named_pipe(ctx)?)),
        "setnamedpipehandlestate" => Ok(Some(os_floor::handle_set_named_pipe_handle_state(ctx)?)),
        "getoverlappedresult" => Ok(Some(os_floor::handle_get_overlapped_result(ctx)?)),
        "cancelio" => Ok(Some(handle_cancel_io(ctx)?)),
        "cancelsynchronousio" => Ok(Some(ipc::handle_cancel_synchronous_io(ctx)?)),
        "getsystempowerstatus" => Ok(Some(handle_get_system_power_status(ctx)?)),
        "setthreadexecutionstate" => Ok(Some(handle_set_thread_execution_state(ctx)?)),
        "setthreadinformation" => Ok(Some(handle_set_thread_information(ctx)?)),
        "setthreaddescription" => Ok(Some(handle_set_thread_description(ctx)?)),
        "getthreaddescription" => Ok(Some(handle_get_thread_description(ctx)?)),
        "setthreadpriority" => Ok(Some(handle_set_thread_priority(ctx)?)),
        "setthreadstackguarantee" => Ok(Some(handle_set_thread_stack_guarantee(ctx)?)),
        "setstdhandle" => Ok(Some(handle_set_std_handle(ctx)?)),
        "unhandledexceptionfilter" => Ok(Some(handle_unhandled_exception_filter(ctx)?)),
        "removevectoredexceptionhandler" => {
            Ok(Some(handle_remove_vectored_exception_handler(ctx)?))
        }
        "systemtimetotzspecificlocaltime" => {
            Ok(Some(handle_system_time_to_tz_specific_local_time(ctx)?))
        }
        "getlocaleinfoa" => Ok(Some(handle_get_locale_info_a(ctx)?)),
        "getlocaleinfoex" => Ok(Some(handle_get_locale_info_ex(ctx)?)),
        "isbadstringptra" => Ok(Some(handle_is_bad_string_ptr_a(ctx)?)),
        "isbadstringptrw" => Ok(Some(handle_is_bad_string_ptr_w(ctx)?)),
        "localenametolcid" => Ok(Some(handle_locale_name_to_lcid(ctx)?)),
        "getversionexw" => Ok(Some(handle_get_version_ex_w(ctx)?)),
        "getenvironmentstringsa" => Ok(Some(handle_get_environment_strings_a(ctx)?)),
        "freeenvironmentstringsa" => Ok(Some(handle_free_environment_strings_a(ctx)?)),
        "verifyconsoleiohandle" => Ok(Some(handle_verify_console_io_handle(ctx)?)),
        "disablethreadlibrarycalls" => Ok(Some(handle_disable_thread_library_calls(ctx)?)),
        "freelibraryandexitthread" => Ok(Some(handle_free_library_and_exit_thread(ctx)?)),
        // Called only by the DLL notification routine.
        "__wie_dll_thread_attach" => Ok(Some(crate::dll_lifecycle::handle_thread_notification(
            ctx, true,
        )?)),
        "__wie_dll_thread_detach" => Ok(Some(crate::dll_lifecycle::handle_thread_notification(
            ctx, false,
        )?)),
        "__wie_dll_process_detach" => Ok(Some(crate::dll_lifecycle::handle_process_detach(ctx)?)),
        "__wie_dll_pthread_finish" => Ok(Some(crate::pthread::finish_after_detach(
            ctx.engine, ctx.state,
        )?)),
        "__wie_dll_loaded" => Ok(Some(crate::dll_lifecycle::handle_loaded(ctx)?)),
        "__wie_dll_load_failed" => Ok(Some(crate::dll_lifecycle::handle_load_failed(ctx)?)),
        // One UI language: the thread, user and system lists are the same list.
        "getthreadpreferreduilanguages"
        | "getuserpreferreduilanguages"
        | "getsystempreferreduilanguages" => {
            Ok(Some(handle_get_thread_preferred_ui_languages(ctx)?))
        }
        "createwaitabletimerw" => Ok(Some(waitable_timer::handle_create_waitable_timer_w(ctx)?)),
        "createwaitabletimerexw" => Ok(Some(waitable_timer::handle_create_waitable_timer_ex_w(
            ctx,
        )?)),
        "setwaitabletimer" | "setwaitabletimerex" => {
            Ok(Some(waitable_timer::handle_set_waitable_timer(ctx)?))
        }
        "cancelwaitabletimer" => Ok(Some(waitable_timer::handle_cancel_waitable_timer(ctx)?)),
        "getuserdefaultlocalename" => Ok(Some(handle_get_user_default_locale_name(ctx)?)),
        "getuserdefaultlcid"
        | "getsystemdefaultlcid"
        | "getthreadlocale"
        | "getuserdefaultlangid"
        | "getsystemdefaultlangid"
        | "getuserdefaultuilanguage"
        | "getsystemdefaultuilanguage" => Ok(Some(handle_fixed_locale_id(ctx)?)),
        "versetconditionmask" => Ok(Some(handle_ver_set_condition_mask(ctx)?)),
        "verifyversioninfow" => Ok(Some(handle_verify_version_info_w(ctx)?)),
        "enumresourcenamesw" => Ok(Some(handle_enum_resource_names_w(ctx)?)),
        // Activation contexts. Wine's PE DLLs register the manifest they were
        // linked against from `DllMain`; `comdlg32` is the first that does so on
        // a path WIE reaches. See `kernel32/actctx.rs` for why one fake handle
        // carries the whole surface.
        "createactctxw" => Ok(Some(handle_create_act_ctx_w(ctx)?)),
        "createactctxa" => Ok(Some(handle_create_act_ctx_a(ctx)?)),
        "activateactctx" => Ok(Some(handle_activate_act_ctx(ctx)?)),
        "deactivateactctx" => Ok(Some(handle_deactivate_act_ctx(ctx)?)),
        "releaseactctx" => Ok(Some(handle_release_act_ctx(ctx)?)),
        "addrefactctx" => Ok(Some(handle_add_ref_act_ctx(ctx)?)),
        "getcurrentactctx" => Ok(Some(handle_get_current_act_ctx(ctx)?)),
        "findactctxsectionguid" => Ok(Some(handle_find_act_ctx_section_guid(ctx)?)),
        "findactctxsectionstringa" => Ok(Some(handle_find_act_ctx_section_string_a(ctx)?)),
        "findactctxsectionstringw" => Ok(Some(handle_find_act_ctx_section_string_w(ctx)?)),
        "delayloadfailurehook" => Ok(Some(handle_delay_load_failure_hook(ctx)?)),
        // The rest of the `comdlg32` boundary wave: the missing siblings of
        // handlers that already existed for the A or W spelling.
        "findresourcew" => Ok(Some(handle_find_resource_w(ctx)?)),
        "lstrcmpa" => Ok(Some(handle_lstrcmp_a(ctx)?)),
        "globalflags" => Ok(Some(handle_global_flags(ctx)?)),
        "globalrealloc" => Ok(Some(handle_global_realloc(ctx)?)),
        "getlocaleinfow" => Ok(Some(handle_get_locale_info_w(ctx)?)),
        // Host OS floor hardening: IOCP, named pipes, Vista+ threadpool, job objects.
        "createiocompletionport" => Ok(Some(os_floor::handle_create_io_completion_port(ctx)?)),
        "postqueuedcompletionstatus" => {
            Ok(Some(os_floor::handle_post_queued_completion_status(ctx)?))
        }
        "getqueuedcompletionstatus" => {
            Ok(Some(os_floor::handle_get_queued_completion_status(ctx)?))
        }
        "getqueuedcompletionstatusex" => {
            Ok(Some(os_floor::handle_get_queued_completion_status_ex(ctx)?))
        }
        "cancelioex" => Ok(Some(os_floor::handle_cancel_io(ctx)?)),
        "getoverlappedresultex" => Ok(Some(os_floor::handle_get_overlapped_result(ctx)?)),
        "createnamedpipew" => Ok(Some(os_floor::handle_create_named_pipe_w(ctx)?)),
        "createnamedpipea" => Ok(Some(os_floor::handle_create_named_pipe_a(ctx)?)),
        "connectnamedpipe" => Ok(Some(os_floor::handle_connect_named_pipe(ctx)?)),
        "disconnectnamedpipe" => Ok(Some(os_floor::handle_disconnect_named_pipe(ctx)?)),
        "waitnamedpipew" => Ok(Some(os_floor::handle_wait_named_pipe_w(ctx)?)),
        "waitnamedpipea" => Ok(Some(os_floor::handle_wait_named_pipe_a(ctx)?)),
        "getnamedpipeinfo" => Ok(Some(os_floor::handle_get_named_pipe_info(ctx)?)),
        "getnamedpipehandlestatew" => {
            Ok(Some(os_floor::handle_get_named_pipe_handle_state_w(ctx)?))
        }
        "transactnamedpipe" => Ok(Some(os_floor::handle_transact_named_pipe(ctx)?)),
        "callnamedpipew" => Ok(Some(os_floor::handle_call_named_pipe_w(ctx)?)),
        "callnamedpipea" => Ok(Some(os_floor::handle_call_named_pipe_a(ctx)?)),
        // Vista+ threadpool. The `Tp*` functions are the documented ones; the
        // older `CreateThreadpool*` spellings allocate the same objects and
        // return them directly instead of through an out-pointer.
        "tpallocwork" => Ok(Some(os_floor::handle_tp_alloc_work(ctx)?)),
        "createthreadpoolwork" => Ok(Some(os_floor::handle_create_threadpool_work(ctx)?)),
        "tppostwork" | "submitthreadpoolwork" => Ok(Some(os_floor::handle_tp_post_work(ctx)?)),
        "tpreleasework" | "closethreadpoolwork" => Ok(Some(os_floor::handle_tp_release_work(ctx)?)),
        "tpwaitforworkcallbacks" | "waitforthreadpoolworkcallbacks" => {
            Ok(Some(os_floor::handle_tp_wait_for_work_callbacks(ctx)?))
        }
        "tpalloctimer" => Ok(Some(os_floor::handle_tp_alloc_timer(ctx)?)),
        "createthreadpooltimer" => Ok(Some(os_floor::handle_create_threadpool_timer(ctx)?)),
        "tpsettimer" | "setthreadpooltimer" => Ok(Some(os_floor::handle_tp_set_timer(ctx)?)),
        "tpistimerset" | "isthreadpooltimerset" => Ok(Some(os_floor::handle_tp_is_timer_set(ctx)?)),
        "tpreleasetimer" | "closethreadpooltimer" => {
            Ok(Some(os_floor::handle_tp_release_timer(ctx)?))
        }
        "tpwaitfortimercallbacks" | "waitforthreadpooltimercallbacks" => {
            Ok(Some(os_floor::handle_tp_wait_for_timer_callbacks(ctx)?))
        }
        "tpallocwait" => Ok(Some(os_floor::handle_tp_alloc_wait(ctx)?)),
        "createthreadpoolwait" => Ok(Some(os_floor::handle_create_threadpool_wait(ctx)?)),
        "tpsetwait" | "setthreadpoolwait" => Ok(Some(os_floor::handle_tp_set_wait(ctx)?)),
        "tpreleasewait" | "closethreadpoolwait" => Ok(Some(os_floor::handle_tp_release_wait(ctx)?)),
        "tpwaitforwaitcallbacks" | "waitforthreadpoolwaitcallbacks" => {
            Ok(Some(os_floor::handle_tp_wait_for_wait_callbacks(ctx)?))
        }
        "tpsimpletrypost" | "trysubmitthreadpoolcallback" => {
            Ok(Some(os_floor::handle_tp_simple_try_post(ctx)?))
        }
        "queueuserworkitem" => Ok(Some(os_floor::handle_queue_user_work_item(ctx)?)),
        "registerwaitforsingleobject" => {
            Ok(Some(os_floor::handle_register_wait_for_single_object(ctx)?))
        }
        "unregisterwait" => Ok(Some(os_floor::handle_unregister_wait(ctx, false)?)),
        "unregisterwaitex" => Ok(Some(os_floor::handle_unregister_wait(ctx, true)?)),
        "createthreadpool" | "createthreadpoolcleanupgroup" => {
            Ok(Some(os_floor::handle_tp_create_pool(ctx)?))
        }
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
        | "freelibrarywhencallbackreturns" => Ok(Some(os_floor::handle_tp_noop_void(ctx)?)),
        "setthreadpoolthreadmaximum"
        | "setthreadpoolthreadminimum"
        | "callbackmayrunlong"
        | "setthreadpoolcallbackpersistent" => Ok(Some(os_floor::handle_tp_noop_true(ctx)?)),
        // Threadpool I/O completion lives on the IOCP surface, so the five
        // `…ThreadpoolIo` entry points are accepted and inert.
        "createthreadpoolio" | "closethreadpoolio" | "waitforthreadpooliocallbacks" => {
            Ok(Some(os_floor::handle_tp_close(ctx)?))
        }
        "openjobobjectw" => Ok(Some(os_floor::handle_open_job_object_w(ctx)?)),
        "openjobobjecta" => Ok(Some(os_floor::handle_open_job_object_a(ctx)?)),
        "setinformationjobobject" => Ok(Some(os_floor::handle_set_information_job_object(ctx)?)),
        "queryinformationjobobject" => {
            Ok(Some(os_floor::handle_query_information_job_object(ctx)?))
        }
        "terminatejobobject" => Ok(Some(os_floor::handle_terminate_job_object(ctx)?)),
        "isprocessinjob" => Ok(Some(os_floor::handle_is_process_in_job(ctx)?)),
        // Console surface: the hot calls have their own arms above; the rest
        // live in `console` so this match does not grow a fourth screenful.
        _ => {
            crate::console::api::dispatch_console_extra(&mut ctx.console(), lowercase_name.as_str())
        }
    }
}

// Windows x64 CALL/thread entry frame: 0x20 home space + 0x8 return address.
const THREAD_ENTRY_HOME_AND_RET: usize = 0x28;

pub(crate) const CREATE_SUSPENDED: u32 = 0x4;
/// `lpEnvironment` is UTF-16; without it the block is ANSI, in `CreateProcessW`
/// too.
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
/// `CreateThread`'s `dwCreationFlags` bit: `dwStackSize` is the whole
/// reservation rather than only the initial commit.
const STACK_SIZE_PARAM_IS_A_RESERVATION: u32 = 0x0001_0000;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const PAGE_READWRITE: u32 = 0x04;

// Default max guest worker threads (`CreateThread`), overridable by env.
const DEFAULT_MT_MAX_THREADS: u32 = 64;

/// Win32 `ERROR_NOT_ENOUGH_MEMORY` — the allocation failed.
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
/// `ERROR_NOT_SUPPORTED` — used when `WIE_MT=0` refuses `CreateThread`.
const ERROR_NOT_SUPPORTED_MT: u32 = 50;
/// `ERROR_TOO_MANY_POSTS` — semaphore release would exceed maximum.
const ERROR_TOO_MANY_POSTS: u32 = 298;
