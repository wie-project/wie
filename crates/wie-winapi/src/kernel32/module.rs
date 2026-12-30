use super::{
    Context, ERROR_BAD_EXE_FORMAT, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER,
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_MOD_NOT_FOUND, ERROR_PROC_NOT_FOUND,
    FAKE_ADVAPI32_MODULE, FAKE_COMBASE_MODULE, FAKE_GDI32_MODULE, FAKE_KERNEL32_MODULE,
    FAKE_KERNELBASE_MODULE, FAKE_NTDLL_MODULE, FAKE_USER32_MODULE, FAKE_WINMM_MODULE,
    HandlerContext, INVALID_FILE_ATTRIBUTES, Result, WinApiHandlerResult, WinApiState,
    copy_path_a_to_guest_buffer, copy_path_w_to_guest_buffer, dll_loader, find_resource_by_handle,
    guest_basename, low_u32, paths_match_guest, read_ansi_string_from_cpu, read_guest_ansi_lossy,
    read_guest_utf16_lossy, read_wide_string_from_cpu, register_resource, write_guest_u32,
    write_guest_u64,
};
use crate::win64_args::arg;
use wie_pe::resources::{ResourceKey, ResourceLocation, ResourceMissing, ResourceSection, find};

/// Win32 `MAX_PATH` (260 chars incl. NUL) — the longest module/name buffer
/// WIE reads from the guest.
const MAX_PATH: usize = 260;

/// Shared body of `GetModuleHandleA` / `GetModuleHandleW`.
///
/// `NULL` returns the main module image base; a named module must already be
/// loaded, otherwise the handle is NULL with `ERROR_MOD_NOT_FOUND`.
fn get_module_handle(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let module_name_va = engine
        .read_rcx()
        .context("failed to read RCX for GetModuleHandle")?;

    // The A path decodes UTF-8-first/cp1252; the W path is lossy UTF-16 —
    // each keeps its historical reader.
    let return_value = if module_name_va == 0 {
        state.process.last_error = 0;
        environment.image_base
    } else {
        let module_name = if wide {
            read_guest_utf16_lossy(engine, module_name_va, MAX_PATH)?
        } else {
            read_ansi_string_from_cpu(engine, module_name_va, MAX_PATH)?
        };
        let handle = resolve_loaded_module_handle(&module_name, environment.image_base, state);
        tracing::debug!(
            target: "wie_modules",
            library = %module_name,
            handle = format_args!("{handle:#x}"),
            ok = handle != 0,
            "GetModuleHandle"
        );
        if handle == 0 {
            state.process.last_error = ERROR_MOD_NOT_FOUND;
        } else {
            state.process.last_error = 0;
        }
        handle
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetModuleHandleA`.
pub fn handle_get_module_handle_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_module_handle(ctx, false)
}
/// Handles `KERNEL32.dll!GetModuleHandleW`.
pub fn handle_get_module_handle_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_module_handle(ctx, true)
}
pub(crate) fn normalize_module_name(name: &str) -> String {
    name.trim()
        .trim_matches('"')
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}
pub(crate) fn is_main_module_name(state: &WinApiState, name: &str) -> bool {
    let norm = normalize_module_name(name);
    if norm.is_empty() {
        return true;
    }
    let main = normalize_module_name(&state.process.main_module_file_name);
    norm == main || paths_match_guest(name, &state.process.main_module_path)
}
pub(crate) fn is_main_module_path(state: &WinApiState, path: &str) -> bool {
    paths_match_guest(path, &state.process.main_module_path)
        || guest_basename(path).eq_ignore_ascii_case(&state.process.main_module_file_name)
}
/// Whether `path` names an image this process has mapped: the main module or a
/// loaded guest DLL.
///
/// Windows keeps every mapped image's file open for read and execute only
/// (`FILE_SHARE_READ`), which is why opening a running `.exe`/`.dll` for write
/// fails with `ERROR_SHARING_VIOLATION` instead of truncating it, and why the
/// loader's file cannot be resized at all. WIE loads images into guest memory
/// and never opens the file, so nothing else carries that rule — without this
/// predicate a truncating `CreateFileW` / `SetEndOfFile` from the guest reaches
/// the real host file and zeroes a running binary on disk.
///
/// DLLs match on the guest path they were loaded from, not on the file name: a
/// program that installs or rewrites some *other* `version.dll` must not be
/// refused because one is loaded from `C:\Windows\System32`.
pub(crate) fn is_loaded_image_path(state: &WinApiState, path: &str) -> bool {
    is_main_module_path(state, path)
        || state
            .module_state
            .loaded_modules
            .values()
            .any(|module| paths_match_guest(path, &module.guest_path))
}
pub(crate) fn resolve_loaded_module_handle(
    name: &str,
    main_image_base: u64,
    state: &WinApiState,
) -> u64 {
    if is_main_module_name(state, name) {
        return main_image_base;
    }
    // `.dll` is only the default extension: node-pty asks for `conpty.node`.
    let modules = &state.module_state.loaded_modules;
    if let Some(module) = crate::dll_lifecycle::loaded_key(state, name)
        .and_then(|key| modules.get(&key))
        .or_else(|| modules.get(&normalize_module_name(name)))
    {
        return module.handle;
    }
    match normalize_module_name(name).as_str() {
        "kernel32.dll" => FAKE_KERNEL32_MODULE,
        "ntdll.dll" => FAKE_NTDLL_MODULE,
        "user32.dll" => FAKE_USER32_MODULE,
        "gdi32.dll" => FAKE_GDI32_MODULE,
        "advapi32.dll" => FAKE_ADVAPI32_MODULE,
        "winmm.dll" => FAKE_WINMM_MODULE,
        _ => {
            // A host-served DLL the guest has LOADED: it has no image, so it is
            // not in `loaded_modules`, and the load count above is the only
            // record that this process has the module. Not pre-loaded modules
            // stay absent, because `GetModuleHandle` answers a module only
            // after `LoadLibrary` put it there.
            let handle = builtin_fake_handle_for_name(name).unwrap_or(0);
            if handle == FAKE_KERNELBASE_MODULE {
                return handle;
            }
            if handle == 0 || state.module_state.lifecycle.builtin_load_count(handle) == 0 {
                return 0;
            }
            handle
        }
    }
}
/// Fake module handles for `BuiltinOnly` host DLLs loaded via `LoadLibrary`.
///
/// All sit in `0x6100_0000..=0x6148_0000`, `0x1_0000` apart (below
/// `REAL_MODULE_HANDLE_BASE`, and below the resource region at `0x6400_0000`),
/// so each one has room for a real PE image with an export directory — a handle
/// is the base of a mapped image, and Windows images publish their exports.
const BUILTIN_FAKE_HANDLES: &[(&str, u64)] = &[
    ("kernel32.dll", FAKE_KERNEL32_MODULE),
    ("kernelbase.dll", FAKE_KERNELBASE_MODULE),
    ("ntdll.dll", FAKE_NTDLL_MODULE),
    ("user32.dll", FAKE_USER32_MODULE),
    ("gdi32.dll", FAKE_GDI32_MODULE),
    ("advapi32.dll", FAKE_ADVAPI32_MODULE),
    ("winmm.dll", FAKE_WINMM_MODULE),
    ("ws2_32.dll", 0x6108_0000),
    ("wininet.dll", 0x6109_0000),
    ("winhttp.dll", 0x610A_0000),
    ("imm32.dll", 0x610B_0000),
    ("dinput8.dll", 0x610C_0000),
    ("cfgmgr32.dll", 0x610D_0000),
    ("iphlpapi.dll", 0x610E_0000),
    ("nsi.dll", 0x610F_0000),
    ("icmp.dll", 0x6110_0000),
    ("dnsapi.dll", 0x6111_0000),
    ("secur32.dll", 0x6112_0000),
    ("sspicli.dll", 0x6113_0000),
    ("schannel.dll", 0x6114_0000),
    ("netapi32.dll", 0x6115_0000),
    ("bcrypt.dll", 0x6116_0000),
    ("bcryptprimitives.dll", 0x6117_0000),
    ("avrt.dll", 0x6118_0000),
    ("mmdevapi.dll", 0x6119_0000),
    ("audioses.dll", 0x611A_0000),
    ("dsound.dll", 0x611B_0000),
    ("winspool.drv", 0x611C_0000),
    ("winspool.dll", 0x611C_0000),
    ("wlanapi.dll", 0x611D_0000),
    ("bluetoothapis.dll", 0x611E_0000),
    ("winscard.dll", 0x611F_0000),
    ("odbc32.dll", 0x6120_0000),
    ("opengl32.dll", 0x6121_0000),
    ("d3d9.dll", 0x6122_0000),
    // The D3D10/11/12 and D2D runtimes are host-served like `d3d9.dll`, but a
    // guest usually reaches them by name rather than through its own import
    // table: ANGLE tests a runtime by loading `d3d11.dll` and resolving
    // `D3D11CreateDevice`. These names are `BuiltinOnly`, so a missing row
    // answers `ERROR_MOD_NOT_FOUND` without ever probing the disk — and
    // `d3d11.dll` was missing, which made every `eglInitialize` fail.
    ("d3d11.dll", 0x613F_0000),
    ("d3d10.dll", 0x6140_0000),
    ("d3d10_1.dll", 0x6141_0000),
    ("d3d10core.dll", 0x6142_0000),
    ("d3d12.dll", 0x6143_0000),
    ("d3d12core.dll", 0x6144_0000),
    ("d2d1.dll", 0x6145_0000),
    ("ctapi32.dll", 0x6123_0000),
    ("conpty.dll", 0x6146_0000),
    ("dxcore.dll", 0x6124_0000),
    ("msv1_0.dll", 0x6125_0000),
    ("kerberos.dll", 0x6126_0000),
    ("qcap.dll", 0x6127_0000),
    ("graphicscapture.dll", 0x6128_0000),
    ("localspl.dll", 0x6129_0000),
    ("wpcap.dll", 0x612A_0000),
    ("dcomp.dll", 0x612B_0000),
    ("opencl.dll", 0x612C_0000),
    ("mapi32.dll", 0x613C_0000),
    ("d3dcompiler_33.dll", 0x612D_0000),
    ("d3dcompiler_34.dll", 0x612D_0000),
    ("d3dcompiler_35.dll", 0x612D_0000),
    ("d3dcompiler_36.dll", 0x612D_0000),
    ("d3dcompiler_37.dll", 0x612D_0000),
    ("d3dcompiler_38.dll", 0x612D_0000),
    ("d3dcompiler_39.dll", 0x612D_0000),
    ("d3dcompiler_40.dll", 0x612D_0000),
    ("d3dcompiler_41.dll", 0x612D_0000),
    ("d3dcompiler_42.dll", 0x612D_0000),
    ("d3dcompiler_43.dll", 0x612D_0000),
    ("d3dcompiler_46.dll", 0x612D_0000),
    ("d3dcompiler_47.dll", 0x612D_0000),
    ("dxgi.dll", 0x612E_0000),
    ("dwrite.dll", 0x612F_0000),
    ("xaudio2_0.dll", 0x6130_0000),
    ("xaudio2_1.dll", 0x6130_0000),
    ("xaudio2_2.dll", 0x6130_0000),
    ("xaudio2_3.dll", 0x6130_0000),
    ("xaudio2_4.dll", 0x6130_0000),
    ("xaudio2_5.dll", 0x6130_0000),
    ("xaudio2_6.dll", 0x6130_0000),
    ("xaudio2_7.dll", 0x6130_0000),
    ("xaudio2_8.dll", 0x6130_0000),
    ("xaudio2_9.dll", 0x6130_0000),
    ("x3daudio1_0.dll", 0x6131_0000),
    ("x3daudio1_1.dll", 0x6131_0000),
    ("x3daudio1_2.dll", 0x6131_0000),
    ("x3daudio1_3.dll", 0x6131_0000),
    ("x3daudio1_4.dll", 0x6131_0000),
    ("x3daudio1_5.dll", 0x6131_0000),
    ("x3daudio1_6.dll", 0x6131_0000),
    ("x3daudio1_7.dll", 0x6131_0000),
    ("xapofx1_1.dll", 0x6132_0000),
    ("xapofx1_2.dll", 0x6132_0000),
    ("xapofx1_3.dll", 0x6132_0000),
    ("xapofx1_4.dll", 0x6132_0000),
    ("xapofx1_5.dll", 0x6132_0000),
    ("mfplat.dll", 0x6133_0000),
    ("mf.dll", 0x6134_0000),
    ("mfreadwrite.dll", 0x6135_0000),
    ("mfplay.dll", 0x6136_0000),
    ("evr.dll", 0x6137_0000),
    ("dxva2.dll", 0x6138_0000),
    ("winedmo.dll", 0x6139_0000),
    ("winegstreamer.dll", 0x613A_0000),
    ("vulkan-1.dll", 0x613B_0000),
    ("winevulkan.dll", 0x613B_0000),
    ("webview2loader.dll", 0x613D_0000),
    ("embeddedbrowserwebview.dll", 0x6149_0000),
    ("httpapi.dll", 0x614A_0000),
    ("directmanipulation.dll", 0x6147_0000),
    ("combase.dll", FAKE_COMBASE_MODULE),
];

/// The fake module handle of a host-served builtin DLL named `name`, following
/// the API-set alias.
///
/// The alias half matters because an API set is a *forwarder*, not a module: on
/// Windows `api-ms-win-core-winrt-l1-1-0.dll` is `combase.dll`, and a guest that
/// `LoadLibrary`s the API set — Chromium's delay-load helper does, for
/// `RoGetActivationFactory` — must get the handle its imports would get, so the
/// `GetProcAddress` that follows resolves against the module that serves it.
fn builtin_fake_handle_for_name(name: &str) -> Option<u64> {
    let norm = dll_loader::normalize_dll_name(name);
    let lookup = |library: &str| {
        BUILTIN_FAKE_HANDLES
            .iter()
            .find(|(lib, _)| *lib == library)
            .map(|(_, h)| *h)
    };
    lookup(&norm).or_else(|| lookup(host_api_set_target(&norm)?))
}

/// Record the main image's static imports of host-served DLLs as loads.
///
/// On Windows a statically imported DLL is in the process from the start, so
/// `GetModuleHandle` finds it without a `LoadLibrary`. A host-served DLL has no
/// image in `loaded_modules`, so the load count is its only record: libuv reads
/// `GetModuleHandle("ws2_32.dll")` to find `GetHostNameW`, and a NULL there
/// turns node's `os.hostname()` into `ENOSYS`. One reference per DLL, held for
/// the life of the process like the image that imports it.
pub fn note_static_builtin_imports<'a>(
    state: &mut WinApiState,
    libraries: impl IntoIterator<Item = &'a str>,
) {
    let mut noted = Vec::new();
    for library in libraries {
        let Some(handle) = builtin_fake_handle_for_name(library) else {
            continue;
        };
        if !noted.contains(&handle) {
            noted.push(handle);
            state.module_state.lifecycle.note_builtin_load(handle);
        }
    }
}

/// The module an API set forwards to. The `core` sets without an alias of their
/// own are `kernelbase.dll`.
fn host_api_set_target(norm: &str) -> Option<&'static str> {
    dll_loader::crt_alias_target(norm).or_else(|| {
        let sets = [
            ("api-ms-win-core-", "kernelbase.dll"),
            ("api-ms-win-eventing-", "advapi32.dll"),
            ("api-ms-win-security-", "advapi32.dll"),
            ("api-ms-win-service-", "advapi32.dll"),
        ];
        sets.iter()
            .find(|(set, _module)| norm.starts_with(set))
            .map(|(_set, module)| *module)
    })
}

/// True when `name` is an API set that forwards to a host-served builtin.
///
/// [`builtin_fake_handle_for_name`] answers such a name through its alias, so
/// the load policy has to agree that the name is host-served rather than a guest
/// module to search the disk for.
pub(crate) fn is_host_builtin_api_set(name: &str) -> bool {
    host_api_set_target(&dll_loader::normalize_dll_name(name))
        .is_some_and(|alias| builtin_fake_handle_for_name(alias).is_some())
}

/// Exports of `kernelbase.dll` that `kernel32.dll` does not have. VLC takes
/// another road when it finds them there, one Windows never sends it down.
const KERNELBASE_ONLY: &[&str] = &["WaitOnAddress", "WakeByAddressAll", "WakeByAddressSingle"];

fn is_kernelbase_only(name: &str) -> bool {
    KERNELBASE_ONLY
        .iter()
        .any(|only| only.eq_ignore_ascii_case(name))
}

fn builtin_library_for_fake_handle(handle: u64) -> Option<&'static str> {
    BUILTIN_FAKE_HANDLES
        .iter()
        .find(|(_, h)| *h == handle)
        .map(|(lib, _)| *lib)
}

// ── Synthetic PE images for host-served modules ────────────────────────
//
// A host-served DLL has no image in guest memory, but its fake handle is a
// guest `HMODULE`, and Windows guarantees that every `HMODULE` is the base of a
// *mapped, readable* image. Guests lean on that: Chromium reads `[h+0x3c]` for
// `e_lfanew` and header fields off it for every module it enumerates
// (kernel32, ntdll, user32 …) to find data directories, `/GUARD:CF` flags and
// section geometry.
//
// It also walks the *export directory* itself. Chromium's sandbox resolves the
// `Nt*` functions it hooks by hand — `GetModuleHandleW(L"ntdll.dll")`, then the
// `IMAGE_EXPORT_DIRECTORY` at `DataDirectory[0]`, a binary search over
// `AddressOfNames` and a lookup in `AddressOfFunctions` — and CHECKs the result
// non-null, so an empty data directory is an `int3` (VSCodium: `main_exe`
// +0x138d83f, with `r8 = base + 0x108` and `rdi = 0`, the state that says
// `DataDirectory[0].VirtualAddress == 0`).
//
// Each builtin handle therefore gets a `BUILTIN_IMAGE_SIZE` PE32+ image holding:
//
//   * DOS header, NT headers with 16 data directories, and a section table;
//   * a real `IMAGE_EXPORT_DIRECTORY` — sorted names, `AddressOfFunctions`,
//     `AddressOfNames`, `AddressOfNameOrdinals`, ordinal base 1 — listing every
//     export WIE serves for that module;
//   * one 16-byte thunk per export, `jmp qword ptr [rip+0]` followed by the
//     fake API VA, so a guest that *calls* a resolved export still lands on
//     WIE's handler and a guest that only copies the bytes (`WriteProcessMemory`
//     into a child) sees a normal 6+8 indirect jump.
//
// The name spelling is Windows spelling, not WIE's lookup spelling: the tables
// underneath answer case-insensitively, but a header walk is not a lookup —
// it is a `strcmp` binary search over bytes, so `NtOpenThread` only resolves if
// the image spells it that way. `builtin_export_names` is therefore the one
// place that has to carry canonical spellings, and the modules whose export
// lists are still lowercase there are listed where that function decides.
//
// `builtin_module_images_are_readable_pe_headers` walks every handle and
// `builtin_export_directory_resolves_every_name` re-runs Chromium's own lookup
// shape over the image.

/// Size of one synthetic builtin module image, and the stride between two
/// handles.
///
/// One page was enough for the headers alone; an export directory with a thunk
/// per export is not, so the handles were renumbered `0x1_0000` apart (the
/// `0x6100_0000` band is otherwise unused up to the resource region at
/// `0x6400_0000`). `SectionAlignment == FileAlignment == 0x200` keeps the image
/// legal inside the allocation.
pub(crate) const BUILTIN_HANDLE_STRIDE: usize = 0x1_0000;

/// Size of one synthetic builtin module image: exactly the stride, because an
/// image must never reach its neighbour's base.
pub(crate) const BUILTIN_IMAGE_SIZE: usize = BUILTIN_HANDLE_STRIDE;

/// `e_lfanew` — the offset of the NT headers, and the first field of a PE walk.
const BUILTIN_NT_HEADERS: usize = 0x80;

/// `IMAGE_FILE_HEADER.SizeOfOptionalHeader` for a PE32+ image.
const BUILTIN_OPTIONAL_HEADER_SIZE: usize = 0xF0;

/// Number of sections in every synthetic image: `.rdata` then `.text`.
const BUILTIN_SECTIONS: u16 = 2;

/// First byte of the section table: NT headers + signature + file header +
/// optional header.
const BUILTIN_SECTION_TABLE: usize = BUILTIN_NT_HEADERS + 4 + 20 + BUILTIN_OPTIONAL_HEADER_SIZE;

/// Bytes of the image the section table calls headers (`SizeOfHeaders`).
const BUILTIN_IMAGE_HEADERS: u32 = 0x400;

/// Section and file alignment of every synthetic image.
const BUILTIN_ALIGNMENT: usize = 0x200;

/// RVA of the export directory and of the tables that follow it.
const BUILTIN_EXPORT_DIRECTORY: usize = BUILTIN_IMAGE_HEADERS as usize;

/// `IMAGE_EXPORT_DIRECTORY` size.
const BUILTIN_EXPORT_DIRECTORY_SIZE: usize = 40;

/// One export thunk: `jmp qword ptr [rip+0]` (6 bytes), the target (8), pad.
///
/// The stride is what keeps a thunk 16-byte aligned so a guest that patches one
/// in place (`WriteProcessMemory` of a 14-byte stub) does not straddle two.
const BUILTIN_EXPORT_THUNK_SIZE: usize = 16;

/// Bytes of one export thunk that are the jump itself.
const BUILTIN_EXPORT_JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];

/// `TimeDateStamp` of every synthetic image.
///
/// Fixed, because WIE freezes the guest clock and two runs of the same program
/// should produce the same crash report, and a plausible 2020 build time because
/// guests print this value and some treat the DOS epoch as "not a real image".
const BUILTIN_IMAGE_TIMESTAMP: u32 = 0x5F00_0000;

/// Ordinal of the first entry in every synthetic export table.
///
/// Windows numbers exports from 1, and the guests that walk the table compute
/// `AddressOfFunctions[ordinal - Base]`; a zero base would make the first export
/// ordinal 0, which no real image has.
const BUILTIN_EXPORT_BASE: u32 = 1;

/// Bytes of one `ntdll` service stub, and the stride of `ntdll`'s thunk slots.
///
/// `ntdll`'s service stubs are the Windows 10 1511+ shape, and they are 24
/// bytes long — longer than the 16-byte slot a `jmp` thunk needs — so that one
/// module gets wider slots. A resolver reads 32 bytes from the export, so the
/// stride is the read size.
///
/// 32 rather than 24 also keeps the slot 16-byte aligned, which is what lets a
/// guest patch one in place without straddling two.
const BUILTIN_SERVICE_STUB_SIZE: usize = 32;

/// Slot size of one export thunk in `module_name`'s image.
///
/// `ntdll` publishes service stubs (26 bytes, and a resolver reads 32), so that
/// one module gets the wider slot; everything else keeps the 16-byte jump.
fn builtin_thunk_stride(module_name: &str) -> usize {
    if module_name.eq_ignore_ascii_case("ntdll.dll") {
        BUILTIN_SERVICE_STUB_SIZE
    } else {
        BUILTIN_EXPORT_THUNK_SIZE
    }
}

/// Bytes of one `ntdll` service stub: `mov r10, rcx; mov eax, ssn;
/// test byte ptr [7ffe0308h], 1; jne +3; syscall; ret; int 2eh; ret`.
///
/// The pattern is not an imitation, it is the thing a sandbox resolver
/// *recognises*: `sandbox/win/src/service_resolver_64.cc` (Chromium, and so
/// Electron and VSCodium) accepts exactly three shapes, and
/// `IsServiceWithInt2E` compares these bytes field by field —
/// `4c 8b d1 b8 <ssn>` , `f6 04`, `25`, `75 03`, `0f 05`, `c3`, `cd 2e` and a
/// final `c3`. It ignores the `[7ffe0308]` operand and the SSN's value, so the
/// only thing the *runtime* has to get right is that
/// `KUSER_SHARED_DATA.SystemCall` (guest `0x7ffe0308`) reads 0: the `jne`
/// then falls through to the `syscall` instead of the `int 2eh` fallback.
///
/// The tail is `int3`, so a guest that disassembles past the stub stops at a
/// breakpoint rather than in the next export's `mov`.
fn builtin_service_stub(ssn: u16) -> [u8; BUILTIN_SERVICE_STUB_SIZE] {
    let mut stub = [0xCC_u8; BUILTIN_SERVICE_STUB_SIZE];
    let mut at: usize = 0;
    let mut put = |bytes: &[u8]| {
        if let Some(slot) = stub.get_mut(at..at.saturating_add(bytes.len())) {
            slot.copy_from_slice(bytes);
        }
        at = at.saturating_add(bytes.len());
    };
    put(&[0x4C, 0x8B, 0xD1]); // mov r10, rcx
    put(&[0xB8]); // mov eax, imm32
    put(&u32::from(ssn).to_le_bytes());
    // test byte ptr [KUSER_SHARED_DATA.SystemCall], 1
    put(&[0xF6, 0x04, 0x25]);
    let system_call =
        u32::try_from(wie_cpu::guest_layout::KUSER_SHARED_DATA_SYSTEM_CALL).unwrap_or(u32::MAX);
    put(&system_call.to_le_bytes());
    put(&[0x01]);
    put(&[0x75, 0x03]); // jne  int 2eh
    put(&[0x0F, 0x05]); // syscall
    put(&[0xC3]); // ret
    put(&[0xCD, 0x2E]); // int 2eh
    put(&[0xC3]); // ret
    stub
}

/// The `ntdll` exports that publish a real service stub, with their SSN.
///
/// One sorted list of the `Nt*` names the synthetic image publishes, so an SSN
/// is a property of the name rather than of a session: the image writer and the
/// session's dispatch table are handed the same rows, and a guest that reads an
/// SSN out of a stub lands on the export that stub belongs to.
///
/// SSNs up to [`wie_cpu::syscall::SYSCALL_SLOT_COUNT`] are addressable by the
/// slot encoding; `ntdll` publishes tens of `Nt*` names, so the bound cannot
/// bite, but a name past it keeps its `jmp` thunk rather than getting an SSN
/// that would truncate onto someone else's slot.
#[must_use]
pub fn ntdll_syscall_exports() -> Vec<(&'static str, u16)> {
    let mut names: Vec<&'static str> = crate::dispatch_table::builtin_export_names("ntdll.dll")
        .into_iter()
        .filter(|name| name.starts_with("Nt"))
        .collect();
    names.sort_unstable_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    names.dedup();
    names
        .into_iter()
        .enumerate()
        .filter_map(|(index, name)| {
            let ssn = u16::try_from(index).ok()?;
            (ssn < wie_cpu::syscall::SYSCALL_SLOT_COUNT).then_some((name, ssn))
        })
        .collect()
}

/// The `ntdll` export SSN `ssn` names, as `(library, export)`.
///
/// A guest `syscall` names its service by number, so the session turns the
/// number back into the export whose stub carried it and dispatches the handler
/// that export's own fake VA resolves to.
#[must_use]
pub fn ntdll_syscall_export(ssn: u16) -> Option<(&'static str, &'static str)> {
    ntdll_syscall_exports()
        .into_iter()
        .find(|(_, row)| *row == ssn)
        .map(|(name, _)| ("ntdll.dll", name))
}

/// The SSN `name` publishes in `ntdll`'s image, or `None` when it is not one of
/// the syscall exports (every `Rtl*`, `Ldr*` …).
fn ntdll_syscall_ssn(rows: &[(&'static str, u16)], name: &str) -> Option<u16> {
    rows.iter()
        .find(|(export, _)| *export == name)
        .map(|(_, ssn)| *ssn)
}

/// Write `bytes` at `offset` in `page`.
///
/// An out-of-range offset is dropped rather than panicking (this crate denies
/// `unwrap`/`expect`/`panic` outside tests); every call site is a fixed offset
/// the `const _: ()` gates below keep inside the page, or an offset the layout
/// function proved fits.
fn put_bytes(page: &mut [u8], offset: usize, bytes: &[u8]) {
    let Some(end) = offset.checked_add(bytes.len()) else {
        return;
    };
    if let Some(slot) = page.get_mut(offset..end) {
        slot.copy_from_slice(bytes);
    }
}

fn put_u8(page: &mut [u8], offset: usize, value: u8) {
    put_bytes(page, offset, &[value]);
}

fn put_u16(page: &mut [u8], offset: usize, value: u16) {
    put_bytes(page, offset, &value.to_le_bytes());
}

fn put_u32(page: &mut [u8], offset: usize, value: u32) {
    put_bytes(page, offset, &value.to_le_bytes());
}

fn put_u64(page: &mut [u8], offset: usize, value: u64) {
    put_bytes(page, offset, &value.to_le_bytes());
}

/// `value` rounded up to `BUILTIN_ALIGNMENT`.
fn align_section(value: usize) -> usize {
    value
        .saturating_add(BUILTIN_ALIGNMENT - 1)
        .wrapping_div(BUILTIN_ALIGNMENT)
        .saturating_mul(BUILTIN_ALIGNMENT)
}

/// Where each part of an image's export data lives.
///
/// Every field is an RVA (`image base + field` is the guest address), computed
/// once so the writer and the tests agree on one layout.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BuiltinExportLayout {
    /// `IMAGE_EXPORT_DIRECTORY.AddressOfFunctions`.
    pub(crate) functions: u32,
    /// `IMAGE_EXPORT_DIRECTORY.AddressOfNames`.
    pub(crate) names: u32,
    /// `IMAGE_EXPORT_DIRECTORY.AddressOfNameOrdinals`.
    pub(crate) ordinals: u32,
    /// First export name string.
    pub(crate) strings: u32,
    /// First export thunk (section-aligned, so `.text` can start here).
    pub(crate) thunks: u32,
    /// End of the `.rdata` section: export directory, tables and name strings.
    pub(crate) rdata_end: u32,
    /// End of the `.text` section: one thunk per export.
    pub(crate) text_end: u32,
}

/// Lay out the export data of an image carrying `exports`.
///
/// `stride` is the size of one thunk slot: [`BUILTIN_EXPORT_THUNK_SIZE`] for a
/// `jmp` thunk, [`BUILTIN_SERVICE_STUB_SIZE`] for `ntdll`'s service stubs.
///
/// `None` when the result does not fit inside [`BUILTIN_IMAGE_SIZE`]: a module
/// with more exports than the handle's image can hold has to be noticed at
/// session init (where the caller can name it) rather than by a guest reading
/// past the mapping.
pub(crate) fn builtin_export_layout(
    exports: &[(&str, u64)],
    module_name: &str,
    stride: usize,
) -> Option<BuiltinExportLayout> {
    let count = exports.len();
    let functions = BUILTIN_EXPORT_DIRECTORY.saturating_add(BUILTIN_EXPORT_DIRECTORY_SIZE);
    let names = functions.saturating_add(count.saturating_mul(4));
    let ordinals = names.saturating_add(count.saturating_mul(4));
    let mut cursor = ordinals.saturating_add(count.saturating_mul(2));
    for (name, _) in exports {
        cursor = cursor.saturating_add(name.len().saturating_add(1));
    }
    // The export directory also names the module it belongs to.
    cursor = cursor.saturating_add(module_name.len().saturating_add(1));
    let rdata_end = align_section(cursor);
    let thunks = rdata_end;
    let text_end = align_section(thunks.saturating_add(count.saturating_mul(stride)));
    if text_end > BUILTIN_IMAGE_SIZE {
        return None;
    }
    Some(BuiltinExportLayout {
        functions: u32::try_from(functions).ok()?,
        names: u32::try_from(names).ok()?,
        ordinals: u32::try_from(ordinals).ok()?,
        strings: u32::try_from(ordinals.saturating_add(count.saturating_mul(2))).ok()?,
        thunks: u32::try_from(thunks).ok()?,
        rdata_end: u32::try_from(rdata_end).ok()?,
        text_end: u32::try_from(text_end).ok()?,
    })
}

/// An image holding the headers, the export directory of `exports` and one
/// thunk per export, or `None` when `exports` does not fit.
///
/// `exports` is `(name, target)`: the name as the image spells it (Windows
/// spelling — a header walk is a byte compare, see the block comment) and the
/// fake API VA the thunk jumps to. The caller sorts and dedupes; the writer
/// takes the order as the image's name order, which must be ascending by byte
/// for a guest's binary search to find anything.
///
/// `ntdll`'s `Nt*` exports are the exception: each one is a real service stub
/// carrying its SSN (see [`builtin_service_stub`]) instead of a jump to the
/// fake VA, because a sandbox resolver has to read a service stub out of the
/// child to hook it. Every other export, and every non-syscall `ntdll` export,
/// keeps the `jmp [rip]` thunk onto the fake API, so calling one still stops at
/// its handler.
pub(crate) fn builtin_image_page(
    image_base: u64,
    module_name: &str,
    exports: &[(&str, u64)],
) -> Option<Vec<u8>> {
    let stride = builtin_thunk_stride(module_name);
    let layout = builtin_export_layout(exports, module_name, stride)?;
    let ssns = if module_name.eq_ignore_ascii_case("ntdll.dll") {
        ntdll_syscall_exports()
    } else {
        Vec::new()
    };
    let mut page = vec![0_u8; BUILTIN_IMAGE_SIZE];

    put_bytes(&mut page, 0, b"MZ");
    put_u32(
        &mut page,
        0x3c,
        u32::try_from(BUILTIN_NT_HEADERS).unwrap_or(0),
    ); // e_lfanew
    put_bytes(&mut page, BUILTIN_NT_HEADERS, b"PE\0\0");

    // IMAGE_FILE_HEADER
    let file = BUILTIN_NT_HEADERS + 4;
    put_u16(&mut page, file, 0x8664); // IMAGE_FILE_MACHINE_AMD64
    put_u16(&mut page, file + 2, BUILTIN_SECTIONS);
    put_u32(&mut page, file + 4, BUILTIN_IMAGE_TIMESTAMP);
    put_u16(
        &mut page,
        file + 16,
        u16::try_from(BUILTIN_OPTIONAL_HEADER_SIZE).unwrap_or(0),
    );
    // IMAGE_FILE_EXECUTABLE_IMAGE | IMAGE_FILE_LARGE_ADDRESS_AWARE | IMAGE_FILE_DLL
    put_u16(&mut page, file + 18, 0x2022);

    // IMAGE_OPTIONAL_HEADER64
    let opt = file + 20;
    put_u16(&mut page, opt, 0x020B); // PE32+ magic
    put_u8(&mut page, opt + 2, 14); // MajorLinkerVersion
    put_u32(&mut page, opt + 4, layout.text_end); // SizeOfCode
    put_u32(&mut page, opt + 8, layout.rdata_end); // SizeOfInitializedData
    put_u32(&mut page, opt + 20, layout.thunks); // BaseOfCode
    put_u64(&mut page, opt + 24, image_base); // ImageBase == the handle
    put_u32(
        &mut page,
        opt + 32,
        u32::try_from(BUILTIN_ALIGNMENT).unwrap_or(0),
    ); // SectionAlignment
    put_u32(
        &mut page,
        opt + 36,
        u32::try_from(BUILTIN_ALIGNMENT).unwrap_or(0),
    ); // FileAlignment
    put_u16(&mut page, opt + 40, 10); // MajorOperatingSystemVersion
    put_u16(&mut page, opt + 48, 10); // MajorSubsystemVersion
    put_u32(
        &mut page,
        opt + 56,
        u32::try_from(BUILTIN_IMAGE_SIZE).unwrap_or(0),
    ); // SizeOfImage
    put_u32(&mut page, opt + 60, BUILTIN_IMAGE_HEADERS); // SizeOfHeaders
    put_u16(&mut page, opt + 68, 3); // IMAGE_SUBSYSTEM_WINDOWS_CUI
    // HIGH_ENTROPY_VA | DYNAMIC_BASE | NX_COMPAT | TERMINAL_SERVER_AWARE.
    // IMAGE_DLLCHARACTERISTICS_GUARD_CF stays clear: declaring CFG would make a
    // guest read the load config that a header-only image cannot carry.
    put_u16(&mut page, opt + 70, 0x8160);
    put_u64(&mut page, opt + 72, 0x10_0000); // SizeOfStackReserve
    put_u64(&mut page, opt + 80, 0x1000); // SizeOfStackCommit
    put_u64(&mut page, opt + 88, 0x10_0000); // SizeOfHeapReserve
    put_u64(&mut page, opt + 96, 0x1000); // SizeOfHeapCommit
    put_u32(&mut page, opt + 108, 16); // NumberOfRvaAndSizes
    // IMAGE_DIRECTORY_ENTRY_EXPORT: the whole reason the image is bigger than a
    // page. Size covers the tables and the name strings, so a guest that range
    // checks a resolved address against `[dir, dir + size)` (Chromium's walk
    // does, to spot forwarded exports) sees the thunks outside it.
    put_u32(
        &mut page,
        opt + 112,
        u32::try_from(BUILTIN_EXPORT_DIRECTORY).unwrap_or(0),
    );
    put_u32(
        &mut page,
        opt + 116,
        layout
            .rdata_end
            .saturating_sub(u32::try_from(BUILTIN_EXPORT_DIRECTORY).unwrap_or(u32::MAX)),
    );

    // Section table: `.rdata` (export data) then `.text` (one thunk per export).
    let rdata = BUILTIN_SECTION_TABLE;
    put_bytes(&mut page, rdata, b".rdata\0\0");
    put_u32(
        &mut page,
        rdata + 8,
        layout
            .rdata_end
            .saturating_sub(u32::from(BUILTIN_IMAGE_HEADERS)),
    ); // VirtualSize
    put_u32(&mut page, rdata + 12, BUILTIN_IMAGE_HEADERS); // VirtualAddress
    put_u32(
        &mut page,
        rdata + 16,
        layout
            .rdata_end
            .saturating_sub(u32::from(BUILTIN_IMAGE_HEADERS)),
    ); // SizeOfRawData
    put_u32(&mut page, rdata + 20, BUILTIN_IMAGE_HEADERS); // PointerToRawData
    // IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ
    put_u32(&mut page, rdata + 36, 0x4000_0040);

    let text = rdata + 40;
    put_bytes(&mut page, text, b".text\0\0\0");
    put_u32(
        &mut page,
        text + 8,
        layout.text_end.saturating_sub(layout.thunks),
    ); // VirtualSize
    put_u32(&mut page, text + 12, layout.thunks); // VirtualAddress
    put_u32(
        &mut page,
        text + 16,
        layout.text_end.saturating_sub(layout.thunks),
    ); // SizeOfRawData
    put_u32(&mut page, text + 20, layout.thunks); // PointerToRawData
    // IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ
    put_u32(&mut page, text + 36, 0x6000_0020);

    // IMAGE_EXPORT_DIRECTORY, with its own module name in `Name`.
    let dir = BUILTIN_EXPORT_DIRECTORY;
    put_u32(&mut page, dir, 0); // Characteristics
    put_u32(&mut page, dir + 4, BUILTIN_IMAGE_TIMESTAMP); // TimeDateStamp
    put_u32(&mut page, dir + 12, layout.strings);
    put_u32(&mut page, dir + 16, BUILTIN_EXPORT_BASE);
    let count = u32::try_from(exports.len()).unwrap_or(0);
    put_u32(&mut page, dir + 20, count); // NumberOfFunctions
    put_u32(&mut page, dir + 24, count); // NumberOfNames
    put_u32(&mut page, dir + 28, layout.functions);
    put_u32(&mut page, dir + 32, layout.names);
    put_u32(&mut page, dir + 36, layout.ordinals);

    // Tables, then the strings, then a thunk per export.
    let mut string_at = layout.strings as usize;
    for (index, (name, target)) in exports.iter().enumerate() {
        let name_rva = u32::try_from(string_at).ok()?;
        put_bytes(&mut page, string_at, name.as_bytes());
        put_u8(&mut page, string_at + name.len(), 0);
        string_at = string_at.saturating_add(name.len().saturating_add(1));

        let ordinal = u16::try_from(index).ok()?;
        put_u32(
            &mut page,
            layout.names as usize + index.saturating_mul(4),
            name_rva,
        );
        put_u16(
            &mut page,
            layout.ordinals as usize + index.saturating_mul(2),
            ordinal,
        );
        // AddressOfFunctions[ordinal] — the thunk, never a forwarder string
        // (a guest treats an entry inside `[dir, dir + size)` as a forwarder,
        // and a forwarder it cannot expand is a failed resolve).
        put_u32(
            &mut page,
            layout.functions as usize + index.saturating_mul(4),
            layout
                .thunks
                .saturating_add(u32::try_from(index.saturating_mul(stride)).unwrap_or(0)),
        );
        let thunk = layout.thunks as usize + index.saturating_mul(stride);
        match ntdll_syscall_ssn(&ssns, name) {
            // A real service stub: what a sandbox resolver reads, and what its
            // copied original executes.
            Some(ssn) => put_bytes(&mut page, thunk, &builtin_service_stub(ssn)),
            None => {
                put_bytes(&mut page, thunk, &BUILTIN_EXPORT_JUMP);
                put_u64(&mut page, thunk + BUILTIN_EXPORT_JUMP.len(), *target);
                // Pad the tail of the slot with `int3` so a guest that
                // disassembles the thunk stops at a breakpoint rather than in
                // the next export's jump.
                put_u8(&mut page, thunk + 14, 0xCC);
                put_u8(&mut page, thunk + 15, 0xCC);
            }
        }
    }
    put_bytes(&mut page, string_at, module_name.as_bytes());
    Some(page)
}

/// Every distinct host-served module handle, with the first name the table gives
/// it.
///
/// Aliases share a handle by construction (every `d3dcompiler_4x.dll` is one), so the first row wins and each
/// page is written once. The scan is quadratic over a ~110-row table, run once
/// per session.
fn builtin_module_images() -> impl Iterator<Item = (u64, &'static str)> {
    BUILTIN_FAKE_HANDLES
        .iter()
        .enumerate()
        .filter_map(|(index, (name, handle))| {
            let seen = BUILTIN_FAKE_HANDLES
                .iter()
                .take(index)
                .any(|(_, earlier)| earlier == handle);
            (!seen).then_some((*handle, *name))
        })
}

/// The export table of a host-served module: `(Windows spelling, fake API VA)`,
/// ascending by the name bytes, which is the order a guest's `strcmp` binary
/// search over `AddressOfNames` walks.
///
/// The names come from the same tables the dispatch consults
/// (`builtin_export_names`), plus `ntdll.dll`'s documented extras: exports
/// Windows has, WIE does not implement, and a guest resolves anyway (`Chromium`
/// hooks `NtOpenThread` and CHECKs the resolve). An unimplemented name gets a
/// thunk to its *soft* slot, so calling one stops with
/// `unsupported WinAPI call: ntdll.dll!NtOpenThread` instead of a bare crash.
fn builtin_module_exports(
    handle: u64,
    mut export_va: impl FnMut(&str, &str) -> Result<u64>,
) -> Result<Vec<(&'static str, u64)>> {
    let mut seen: Vec<String> = Vec::new();
    let mut exports: Vec<(&'static str, u64)> = Vec::new();
    for (library, name) in BUILTIN_FAKE_HANDLES
        .iter()
        .filter(|(_, row_handle)| *row_handle == handle)
        .flat_map(|(library, _)| {
            // WIE keeps the exports of `kernelbase.dll` under `kernel32.dll`.
            let served = match *library {
                "kernelbase.dll" => "kernel32.dll",
                library => library,
            };
            crate::dispatch_table::builtin_export_names(served)
                .into_iter()
                .filter(|name| *library != "kernel32.dll" || !is_kernelbase_only(name))
                .map(move |name| (served, name))
        })
    {
        let folded = name.to_ascii_lowercase();
        if seen.contains(&folded) {
            continue;
        }
        let va = export_va(library, name)
            .with_context(|| format!("failed to encode the export {library}!{name}"))?;
        seen.push(folded);
        exports.push((name, va));
    }
    exports.sort_unstable_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    Ok(exports)
}

/// Map a synthetic PE image at every host-served module handle.
///
/// Session init calls this once, before any guest code runs: the handles are
/// only handed out later — `GetModuleHandle`, `LoadLibrary` — and the guest that
/// receives one may read its headers immediately. The pages are `MEM_IMAGE` and
/// one allocation each, so `VirtualQuery(handle)` answers what Windows answers
/// for a module base: `MEM_IMAGE`, `AllocationBase == handle`.
///
/// The images are mapped read/write/execute: the export thunks are code a guest
/// calls (`jmp qword ptr [rip+0]` straight onto a fake API VA), and the pages
/// stay writable because a guest patches exports in place —
/// `WriteProcessMemory`/`VirtualProtectEx` into a module base is how Chromium's
/// sandbox installs its interceptors. Per-section protects are not modelled
/// here: one allocation, one set of permissions, like the rest of WIE's images.
///
/// `export_va` turns `(library, export name)` into the fake API VA the export's
/// thunk jumps to: the runtime interns each soft name, so the mapping belongs
/// there and this stays free of the soft table.
pub fn map_builtin_module_images(
    engine: &mut dyn wie_cpu::CpuEngine,
    mut export_va: impl FnMut(&str, &str) -> Result<u64>,
) -> Result<()> {
    for (handle, name) in builtin_module_images() {
        let exports = builtin_module_exports(handle, &mut export_va)?;
        let Some(page) = builtin_image_page(handle, name, &exports) else {
            anyhow::bail!(
                "the synthetic image of {name} does not fit: {} exports in {BUILTIN_IMAGE_SIZE:#x} bytes",
                exports.len()
            );
        };
        engine
            .mem_map_image(handle, BUILTIN_IMAGE_SIZE, wie_cpu::RwxPerms::ALL)
            .with_context(|| format!("failed to map the synthetic image of {name}"))?;
        engine
            .mem_write(handle, &page)
            .with_context(|| format!("failed to write the synthetic image of {name}"))?;
        engine.register_region(wie_cpu::GuestRegion::new(
            format!("builtin_image.{name}"),
            wie_cpu::RegionKind::Image,
            handle,
            BUILTIN_IMAGE_SIZE,
            wie_cpu::RwxPerms::ALL,
        ));
    }
    Ok(())
}

// The NT headers and the section table must fit inside `SizeOfHeaders`, and the
// headers inside the image, or a guest walking the image would read past the
// mapped range.
const _: () = assert!(BUILTIN_SECTION_TABLE + 40 * 2 <= BUILTIN_IMAGE_HEADERS as usize);
const _: () = assert!(BUILTIN_IMAGE_HEADERS as usize <= BUILTIN_IMAGE_SIZE);
const _: () =
    assert!(BUILTIN_NT_HEADERS + 4 + 20 + BUILTIN_OPTIONAL_HEADER_SIZE == BUILTIN_SECTION_TABLE);
// A thunk's jump and its target must fit the slot the stride hands out.
const _: () = assert!(BUILTIN_EXPORT_JUMP.len() + 8 <= BUILTIN_EXPORT_THUNK_SIZE);
// The handles are `BUILTIN_IMAGE_SIZE` apart, so an image never overlaps its
// neighbour; the band stays below the resource region at `0x6400_0000`.
const _: () = assert!(BUILTIN_IMAGE_SIZE == 0x1_0000);

/// The handle of `name` when WIE serves it itself, loading it for this process;
/// 0 when no builtin has that name.
fn load_builtin_module(
    name: &str,
    environment: crate::WinApiEnvironment,
    state: &mut WinApiState,
) -> u64 {
    let builtin = builtin_fake_handle_for_name(name).unwrap_or(0);
    let fake_handle = crate::kernel32::load_stages::timed_fake(|| {
        let h = resolve_loaded_module_handle(name, environment.image_base, state);
        if h != 0 { h } else { builtin }
    });
    // A host-served builtin has no image, so `loaded_modules` cannot record that
    // this process now holds it — the load count is that record, and
    // `GetModuleHandle` reads it back.
    if fake_handle != 0 && fake_handle == builtin {
        state.module_state.lifecycle.note_builtin_load(builtin);
    }
    fake_handle
}

pub(crate) fn resolve_or_load_dll(
    name: &str,
    engine: &mut dyn wie_cpu::CpuEngine,
    environment: crate::WinApiEnvironment,
    state: &mut WinApiState,
    mains: &mut Vec<crate::dll_loader::StaticDllMain>,
) -> u64 {
    // `\\?\C:\…` names the same file as `C:\…`; node's `dlopen` passes every
    // native addon that way, so the search below must never see the prefix.
    let name = crate::vfs::strip_extended_prefix(name);
    let clean = name.trim().trim_matches('"');
    if clean.is_empty() {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return 0;
    }

    crate::host_facts::warm_for_library(state, clean);

    // 1. Check if it's the main module.
    if crate::kernel32::load_stages::timed_main(|| is_main_module_name(state, name)) {
        return environment.image_base;
    }

    let policy = crate::dispatch_table::dll_load_policy(name);

    // 2. For host-pinned (`BuiltinOnly` / `BuiltinThenNative`) DLLs, check
    // fake/well-known modules before probing disk.
    if !policy.prefers_native() {
        let fake_handle = load_builtin_module(name, environment, state);
        if fake_handle != 0 {
            return fake_handle;
        }
        if matches!(policy, crate::dispatch_table::DllLoadPolicy::BuiltinOnly) {
            state.process.last_error = ERROR_MOD_NOT_FOUND;
            return 0;
        }
    }

    // 3. Check already-loaded real modules. Bump refcount per LoadLibrary contract.
    let key = crate::dll_lifecycle::loaded_key(state, name).unwrap_or_default();
    let loaded = crate::kernel32::load_stages::timed_loaded(|| {
        state
            .module_state
            .loaded_modules
            .get_mut(&key)
            .map(|module| {
                module.ref_count = module.ref_count.saturating_add(1);
                module.handle
            })
    });
    if let Some(handle) = loaded {
        return handle;
    }

    // 4. Try to load from disk (requires import_resolver).
    let mut resolver_opt = state.module_state.import_resolver.take();
    let Some(ref mut resolver) = resolver_opt else {
        if policy.prefers_native() && policy.allows_builtin() {
            let fake_handle = load_builtin_module(name, environment, state);
            if fake_handle != 0 {
                return fake_handle;
            }
        }
        crate::kernel32::load_stages::note_module_not_found();
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return 0;
    };

    // Resolve DLL path via search order.
    let host_path = crate::kernel32::load_stages::timed_search(|| {
        crate::dll_loader::resolve_process_dll_path(state, name)
    });
    let Some(ref host) = host_path else {
        state.module_state.import_resolver = resolver_opt;
        if policy.prefers_native() && policy.allows_builtin() {
            let fake_handle = load_builtin_module(name, environment, state);
            if fake_handle != 0 {
                return fake_handle;
            }
        }
        crate::kernel32::load_stages::note_module_not_found();
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return 0;
    };

    // Synthesize a guest-style path for the module descriptor, derived from
    // the process identity (main module dir → guest cwd → drive root).
    let guest_cwd = state.file_io.cwd_utf8();
    let guest_path = crate::dll_loader::loaded_from(state, host).unwrap_or_else(|| {
        resolve_windows_dll_path(name, &state.process.main_module_path, &guest_cwd)
    });

    let queued = mains.len();
    // Imports served by guest DLLs are collected here and bound below.
    let mut guest_imports: Vec<(String, String, u64)> = Vec::new();
    let loaded = crate::kernel32::load_stages::timed_map(|| {
        crate::dll_loader::load_dll(engine, state, host, &guest_path, &mut |lib, name, slot| {
            let lib = crate::dispatch_table::import_library(lib, name);
            if crate::dispatch_table::prefers_native_dll(lib) {
                guest_imports.push((lib.to_owned(), name.to_owned(), slot));
                return Ok(0);
            }
            resolver.resolve(lib, name, slot)
        })
    });
    match loaded {
        Ok(result) => {
            let mut bound = crate::dll_loader::bind_forwards(
                engine,
                state,
                &result,
                &mut |lib, name, slot| resolver.resolve(lib, name, slot),
                mains,
            );
            let first = guest_imports.iter().map(|(_, _, slot)| *slot).min();
            let last = guest_imports.iter().map(|(_, _, slot)| *slot).max();
            if bound.is_ok()
                && let (Some(first), Some(last)) = (first, last)
            {
                bound = crate::dll_loader::bind_guest_imports(
                    engine,
                    state,
                    &result,
                    guest_imports,
                    first..last.saturating_add(8),
                    &mut |lib, name, slot| resolver.resolve(lib, name, slot),
                    mains,
                );
            }
            state.module_state.import_resolver = resolver_opt;
            if let Err(e) = bound {
                tracing::warn!("failed to bind the imports of {}: {e}", name);
                crate::dll_lifecycle::undo_load(engine, state, &result, mains.split_off(queued));
                state.process.last_error = ERROR_MOD_NOT_FOUND;
                return 0;
            }
            // An application DLL that is missing fails the whole load (the
            // Windows LoadLibrary contract). Present ones were bound above.
            for dep in &result.dependencies {
                if matches!(
                    crate::dispatch_table::dll_load_policy(dep),
                    crate::dispatch_table::DllLoadPolicy::NativeOnly
                ) && crate::dll_lifecycle::loaded_key(state, dep).is_none()
                {
                    tracing::warn!("{name} needs {dep}, which is not there");
                    crate::kernel32::load_stages::note_module_not_found();
                    crate::dll_lifecycle::undo_load(
                        engine,
                        state,
                        &result,
                        mains.split_off(queued),
                    );
                    state.process.last_error = ERROR_MOD_NOT_FOUND;
                    return 0;
                }
            }
            crate::dll_lifecycle::record_dependencies(state, &result);
            crate::dll_lifecycle::queue_attach(engine, state, &result, mains);
            if let Some(module) = state.module_state.loaded_modules.get_mut(&result.name) {
                module.ref_count = 1;
            }
            result.handle
        }
        Err(e) => {
            state.module_state.import_resolver = resolver_opt;
            tracing::warn!("failed to load DLL {}: {e:#}", name);
            // The file is there but is no 64-bit DLL. .NET tries this first with
            // an assembly any processor runs, and reads it itself on this error.
            state.process.last_error = ERROR_BAD_EXE_FORMAT;
            0
        }
    }
}
/// Synthesize a guest-style absolute DLL path from a bare module name.
///
/// The directory comes from the process identity, never a literal default:
/// the main module's guest directory first, then the guest current directory,
/// then the `C:\` drive root. A `name` that is already a path (separator or
/// drive letter present) is returned unchanged.
pub(crate) fn resolve_windows_dll_path(
    name: &str,
    main_module_path: &str,
    current_directory: &str,
) -> String {
    if name.contains('\\') || name.contains('/') || name.contains(':') {
        return name.to_owned();
    }
    if let Some(dir) = crate::vfs::guest_dir_of(main_module_path) {
        return format!("{dir}\\{name}");
    }
    let cwd = current_directory
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    if cwd.is_empty() {
        return format!("C:\\{name}");
    }
    format!("{cwd}\\{name}")
}

/// Answer a module's path in the caller's buffer, an address and a size.
fn finish_module_path(
    ctx: &mut HandlerContext<'_>,
    path: Option<String>,
    (buffer_va, buffer_len): (u64, u64),
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let Some(path) = path else {
        ctx.last_error().set_process_last_error(ERROR_MOD_NOT_FOUND);
        return ctx.finish(0);
    };
    if buffer_va == 0 || buffer_len == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    let capacity = usize::try_from(buffer_len).unwrap_or(usize::MAX);
    let engine = &mut *ctx.engine;
    let (written, needed) = if wide {
        (
            crate::guest_string::write_utf16_c_string(engine, buffer_va, capacity, &path)?,
            path.encode_utf16().count(),
        )
    } else {
        (
            crate::guest_string::write_ansi_c_string(engine, buffer_va, capacity, &path)?,
            crate::vfs::encode_acp(&path).len(),
        )
    };
    let truncated = needed >= capacity;
    ctx.last_error().set_process_last_error(if truncated {
        ERROR_INSUFFICIENT_BUFFER
    } else {
        0
    });
    ctx.finish(if truncated {
        buffer_len
    } else {
        u64::try_from(written).unwrap_or(0)
    })
}
/// Handles `KERNEL32.dll!GetModuleFileNameA`.
pub fn handle_get_module_file_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let module_file_name_a_va = ctx.environment.module_file_name_a_ptr;
    let image_base = ctx.environment.image_base;
    let engine = &mut *ctx.engine;
    let module_handle = engine
        .read_rcx()
        .context("failed to read RCX for GetModuleFileNameA")?;

    let buffer_va = engine
        .read_rdx()
        .context("failed to read RDX for GetModuleFileNameA")?;

    let buffer_len = engine
        .read_r8()
        .context("failed to read R8 for GetModuleFileNameA")?;

    if module_handle != 0 && module_handle != image_base {
        let (length, wide) = (buffer_len & 0xffff_ffff, false);
        let path = module_image_path(ctx.state, ctx.environment, module_handle);
        return finish_module_path(ctx, path, (buffer_va, length), wide);
    }

    let (return_value, truncated) =
        copy_path_a_to_guest_buffer(engine, module_file_name_a_va, buffer_va, buffer_len)?;

    ctx.last_error().set_process_last_error(if truncated {
        ERROR_INSUFFICIENT_BUFFER
    } else {
        0
    });

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetModuleFileNameW`.
pub fn handle_get_module_file_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let module_file_name_w_va = ctx.environment.module_file_name_w_ptr;
    let image_base = ctx.environment.image_base;
    let engine = &mut *ctx.engine;
    let module_handle = engine
        .read_rcx()
        .context("failed to read RCX for GetModuleFileNameW")?;

    let buffer_va = engine
        .read_rdx()
        .context("failed to read RDX for GetModuleFileNameW")?;

    let buffer_len = engine
        .read_r8()
        .context("failed to read R8 for GetModuleFileNameW")?;

    if module_handle != 0 && module_handle != image_base {
        let (length, wide) = (buffer_len & 0xffff_ffff, true);
        let path = module_image_path(ctx.state, ctx.environment, module_handle);
        return finish_module_path(ctx, path, (buffer_va, length), wide);
    }

    let (return_value, truncated) =
        copy_path_w_to_guest_buffer(engine, module_file_name_w_va, buffer_va, buffer_len)?;

    ctx.last_error().set_process_last_error(if truncated {
        ERROR_INSUFFICIENT_BUFFER
    } else {
        0
    });

    ctx.finish(return_value)
}
/// Shared body of `LoadLibraryA` / `LoadLibraryW` — real DLL loading.
fn load_library(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    crate::dll_lifecycle::acquire_loader_lock(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let library_name_va = engine
        .read_rcx()
        .context("failed to read RCX for LoadLibrary")?;

    let mut mains = Vec::new();
    let return_value = if library_name_va == 0 {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        0
    } else {
        let library_name = if wide {
            read_wide_string_from_cpu(engine, library_name_va, MAX_PATH)?
        } else {
            read_ansi_string_from_cpu(engine, library_name_va, MAX_PATH)?
        };
        let handle = resolve_or_load_dll(&library_name, engine, environment, state, &mut mains);
        tracing::debug!(
            target: "wie_modules",
            library = %library_name,
            handle = format_args!("0x{handle:#x}"),
            ok = handle != 0,
            "LoadLibrary"
        );
        if handle == 0 {
            state.process.last_error = ERROR_MOD_NOT_FOUND;
        } else {
            state.process.last_error = 0;
        }
        handle
    };

    crate::dll_lifecycle::finish_load(ctx, &mains, return_value)
}

/// Handles `KERNEL32.dll!LoadLibraryA`.
pub fn handle_load_library_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library(ctx, false)
}
/// Handles `KERNEL32.dll!LoadLibraryW` — real DLL loading.
pub fn handle_load_library_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library(ctx, true)
}
/// Handles `KERNEL32.dll!FreeLibrary`.
pub fn handle_free_library(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let module_handle = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for FreeLibrary")?;
    if module_handle == 0 {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    crate::dll_lifecycle::free_library(ctx, module_handle)
}
/// Handles `KERNEL32.dll!FreeLibraryAndExitThread`.
pub fn handle_free_library_and_exit_thread(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let module_handle = ctx.engine.read_rcx()?;
    let code = ctx.engine.read_rdx()?;
    crate::dll_lifecycle::free_library_and_exit_thread(ctx, module_handle, code)
}
/// Handles `KERNEL32.dll!GetProcAddress`.
pub fn handle_get_proc_address(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let module_handle = engine
        .read_rcx()
        .context("failed to read RCX for GetProcAddress")?;

    let proc_name_va = engine
        .read_rdx()
        .context("failed to read RDX for GetProcAddress")?;

    // Microsoft Learn: if `lpProcName` is an ordinal, the high bits are zero
    // (MAKEINTRESOURCE). We treat small pointers as ordinals.
    let (proc_name, ordinal) = if proc_name_va <= 0xffff {
        (
            format!("ORDINAL {proc_name_va:#x}"),
            u16::try_from(proc_name_va).ok(),
        )
    } else {
        (
            read_guest_ansi_lossy(engine, proc_name_va, 256)
                .context("failed to read GetProcAddress proc name")?,
            None,
        )
    };

    let main_image_base = ctx.environment.image_base;
    let address = lookup_export(
        engine,
        state,
        main_image_base,
        module_handle,
        &proc_name,
        ordinal,
    )?;
    if address == 0 {
        // A miss is either a guest probing the surface (normal) or the first
        // sign of a feature that will abort: name it at `debug` so a run that
        // stops later can be traced back to the lookup that returned NULL.
        let caller = engine
            .read_rsp()
            .ok()
            .and_then(|rsp| crate::guest_memory::read_u64(engine, rsp).ok())
            .unwrap_or(0);
        tracing::debug!(
            module = format_args!("{module_handle:#x}"),
            proc = %proc_name,
            caller = format_args!("{caller:#x}"),
            "GetProcAddress miss"
        );
    }
    state.process.last_error = if address == 0 {
        ERROR_PROC_NOT_FOUND
    } else {
        0
    };
    ctx.finish(address)
}
/// Resolve one export of `module_handle`; `0` when the module has no such
/// export.
///
/// The body `GetProcAddress` and `ResolveDelayLoadedAPI` share, so both see the
/// same fake-VA rule for a guest-DLL export a host handler serves. `proc_name`
/// is `ORDINAL 0x…` when `ordinal` is set.
fn lookup_export(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    main_image_base: u64,
    module_handle: u64,
    proc_name: &str,
    ordinal: Option<u16>,
) -> Result<u64> {
    // The main image is mapped but never enters `loaded_modules`, yet an exe
    // can export too: node addons delay-load `node.exe` and resolve every
    // `napi_*` with `GetProcAddress(GetModuleHandle(NULL), …)`.
    if module_handle == main_image_base && main_image_base != 0 {
        return Ok(mapped_image_export(engine, main_image_base, proc_name, ordinal)?.unwrap_or(0));
    }

    // A hosted DLL may publish an export only at an ordinal (the Winsock 1.1
    // entry points in `ws2_32`); WIE's dispatch is name-keyed, so translate
    // before the name lookups rather than reporting `ORDINAL n` as missing.
    let proc_name = ordinal
        .and_then(|ordinal| {
            builtin_library_for_fake_handle(module_handle)
                .and_then(|library| crate::dispatch_table::resolve_ordinal_export(library, ordinal))
        })
        .unwrap_or(proc_name);

    if module_handle == FAKE_KERNEL32_MODULE && is_kernelbase_only(proc_name) {
        return Ok(0);
    }

    // Two modules may export one name, so the module is part of the key.
    let name_key = format!("{module_handle:#x}!{}", proc_name.to_ascii_lowercase());

    // Check cache first.
    let cached_hit = state
        .module_state
        .get_proc_address_cache
        .get_mut(&name_key)
        .map(|cached| {
            cached.hit_count = cached.hit_count.saturating_add(1);
            cached.address
        });
    if let Some(address) = cached_hit {
        return Ok(address);
    }

    // For real loaded module handles, search the export table.
    if module_handle >= dll_loader::REAL_MODULE_HANDLE_BASE {
        if let Some(module) = state
            .module_state
            .loaded_modules
            .values()
            .find(|m| m.handle == module_handle)
        {
            let va = match ordinal {
                Some(ordinal) => module.get_export_va_by_ordinal(ordinal),
                None => module.get_export_va(proc_name),
            };
            // A guest-DLL export served by a host handler must answer with the
            // fake VA here too: a guest that resolves its imports at run time
            // would otherwise get the module's own code while its static
            // imports got the host's, and the two paths would disagree about
            // what the process looks like.
            let module_name = module.name.clone();
            let served = match ordinal {
                Some(_) => va
                    .and_then(|va| module.host_export_at(va))
                    .map(str::to_owned),
                None => crate::host_exports::is_host_export(&module_name, proc_name)
                    .then(|| proc_name.to_owned()),
            };

            if let Some(address) = va {
                let address = if let Some(served) = served {
                    match crate::host_exports::resolve_fake_va(
                        engine,
                        state,
                        &module_name,
                        &served,
                    )? {
                        Some(fake_va) => fake_va,
                        None => address,
                    }
                } else {
                    address
                };
                state.module_state.get_proc_address_cache.insert(
                    name_key,
                    crate::GetProcAddressCacheEntry {
                        name: proc_name.to_owned().into(),
                        module_handle,
                        address,
                        hit_count: 1,
                    },
                );
                return Ok(address);
            }
        }
        return Ok(0);
    }

    // Fall back to existing fake-API resolution for fake module handles.
    if let Some(address) = crate::dynamic_apis::resolve_get_proc_address(proc_name) {
        state.module_state.get_proc_address_cache.insert(
            name_key,
            crate::GetProcAddressCacheEntry {
                name: proc_name.to_owned().into(),
                module_handle,
                address,
                hit_count: 1,
            },
        );
        return Ok(address);
    }

    // Dynamic resolution for any `BuiltinOnly` fake module handle whose export
    // is implemented on the host: intern through the session's import resolver
    // so `LoadLibrary` + `GetProcAddress` works for every soft-dispatched DLL
    // without duplicating entries into `PREPLANTED_SOFT_APIS`.
    if let Some(builtin_lib) = builtin_library_for_fake_handle(module_handle)
        && crate::is_winapi_implemented(builtin_lib, proc_name)
        && let Some(mut resolver) = state.module_state.import_resolver.clone()
    {
        let address = resolver.resolve(builtin_lib, proc_name, 0)?;
        state.module_state.get_proc_address_cache.insert(
            name_key,
            crate::GetProcAddressCacheEntry {
                name: proc_name.to_owned().into(),
                module_handle,
                address,
                hit_count: 1,
            },
        );
        return Ok(address);
    }

    Ok(0)
}
/// Resolve an export of an image already mapped at `base` by walking its
/// export directory in guest memory. Names are matched case-sensitively (as
/// `GetProcAddress` does) by binary search: the PE format requires the name
/// pointer table to be sorted. A forwarder answers `None`.
fn mapped_image_export(
    engine: &mut dyn wie_cpu::CpuEngine,
    base: u64,
    proc_name: &str,
    ordinal: Option<u16>,
) -> Result<Option<u64>> {
    use crate::guest_memory::{read_u16, read_u32};
    let e_lfanew = read_u32(engine, base.saturating_add(0x3c))?;
    // PE32+ optional header: export data directory at +0x70 from its start,
    // which sits 0x18 past the `PE\0\0` signature.
    let dir = base
        .saturating_add(u64::from(e_lfanew))
        .saturating_add(0x18 + 0x70);
    let dir_rva = read_u32(engine, dir)?;
    let dir_size = read_u32(engine, dir.saturating_add(4))?;
    if dir_rva == 0 || dir_size == 0 {
        return Ok(None);
    }
    let export_dir = base.saturating_add(u64::from(dir_rva));
    let ordinal_base = read_u32(engine, export_dir.saturating_add(0x10))?;
    let function_count = read_u32(engine, export_dir.saturating_add(0x14))?;
    let name_count = read_u32(engine, export_dir.saturating_add(0x18))?;
    let functions = base.saturating_add(u64::from(read_u32(
        engine,
        export_dir.saturating_add(0x1c),
    )?));
    let names = base.saturating_add(u64::from(read_u32(
        engine,
        export_dir.saturating_add(0x20),
    )?));
    let ordinals = base.saturating_add(u64::from(read_u32(
        engine,
        export_dir.saturating_add(0x24),
    )?));

    let index = match ordinal {
        Some(ordinal) => u32::from(ordinal).checked_sub(ordinal_base),
        None => {
            let (mut lo, mut hi) = (0_u32, name_count);
            let mut found = None;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let name_rva = read_u32(engine, names.saturating_add(u64::from(mid) * 4))?;
                let name =
                    read_guest_ansi_lossy(engine, base.saturating_add(u64::from(name_rva)), 512)?;
                match name.as_bytes().cmp(proc_name.as_bytes()) {
                    std::cmp::Ordering::Equal => {
                        found = Some(u32::from(read_u16(
                            engine,
                            ordinals.saturating_add(u64::from(mid) * 2),
                        )?));
                        break;
                    }
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                }
            }
            found
        }
    };
    let Some(index) = index.filter(|&index| index < function_count) else {
        return Ok(None);
    };
    let rva = read_u32(engine, functions.saturating_add(u64::from(index) * 4))?;
    let forwarder = rva >= dir_rva && rva < dir_rva.saturating_add(dir_size);
    if rva == 0 || forwarder {
        return Ok(None);
    }
    Ok(Some(base.saturating_add(u64::from(rva))))
}
/// Handles `KERNEL32.dll!ResolveDelayLoadedAPI` — the runtime half of the
/// delay-load protocol Wine's PE DLLs reach through `__delayLoadHelper2`.
///
/// The descriptor is an `ImgDelayDescr` in the caller's own image; with
/// `dlattrRva` set every field is an RVA off `ParentModuleBase` (what Wine
/// emits). The thunk being resolved is found by its distance from the
/// descriptor's IAT, and its import entry in the INT names either a function or
/// an ordinal. The resolved address is written back into the thunk and returned
/// — the caller jumps straight to it.
///
/// A DLL that cannot be found, or an export it lacks, answers 0 with the reason
/// logged; Wine's `__delayLoadHelper2` then raises its delay-load exception.
pub fn handle_resolve_delay_loaded_api(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::dll_lifecycle::acquire_loader_lock(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let parent_base = engine
        .read_rcx()
        .context("failed to read RCX for ResolveDelayLoadedAPI")?;
    let descriptor_va = engine
        .read_rdx()
        .context("failed to read RDX for ResolveDelayLoadedAPI")?;
    let _failure_dll_hook = engine.read_r8()?;
    let _failure_system_hook = engine.read_r9()?;
    let thunk_va = arg(engine, 4)?;
    let _flags = arg(engine, 5)?;

    let mut descriptor = [0_u32; 8];
    for (index, field) in descriptor.iter_mut().enumerate() {
        let mut raw = [0_u8; 4];
        engine.mem_read(
            descriptor_va.saturating_add(u64::try_from(index).unwrap_or(0) * 4),
            &mut raw,
        )?;
        *field = u32::from_le_bytes(raw);
    }
    let [
        attributes,
        name_field,
        hmod_field,
        iat_field,
        int_field,
        _,
        _,
        _,
    ] = descriptor;
    // `dlattrRva`: the fields are RVAs off the parent image, not absolute VAs.
    let rva_form = attributes & 0x1 != 0;
    let field_address = |base: u64, field: u32| {
        if rva_form {
            base.saturating_add(u64::from(field))
        } else {
            u64::from(field)
        }
    };
    let iat_va = field_address(parent_base, iat_field);
    let int_va = field_address(parent_base, int_field);

    let library_name_va = field_address(parent_base, name_field);
    let library_name = read_guest_ansi_lossy(engine, library_name_va, MAX_PATH)
        .context("failed to read the delay-load DLL name")?;

    // The INT entry is found by the thunk's BYTE distance from the descriptor's
    // IAT — not by an 8-byte index: Wine's linker emits both tables at the same
    // (wider) stride, so only the distance between them is meaningful. This is
    // exactly what `LdrResolveDelayLoadedAPI` computes.
    let int_entry_va = int_va.wrapping_add(thunk_va.wrapping_sub(iat_va));
    // The thunk's import entry: the high bit makes the low 16 bits an ordinal,
    // otherwise the low 32 bits are an RVA to an IMAGE_IMPORT_BY_NAME.
    let mut entry = [0_u8; 8];
    engine.mem_read(int_entry_va, &mut entry)?;
    let entry = u64::from_le_bytes(entry);
    let (proc_name, ordinal) = if entry & (1 << 63) != 0 {
        let ordinal = entry & 0xffff;
        (format!("ORDINAL {ordinal:#x}"), u16::try_from(ordinal).ok())
    } else {
        let name_va = field_address(parent_base, (entry & 0xffff_ffff) as u32);
        // Skip the two-byte import hint ahead of the name.
        let name = read_guest_ansi_lossy(engine, name_va.saturating_add(2), MAX_PATH)
            .context("failed to read a delay-load import name")?;
        (name, None)
    };

    let mut mains = Vec::new();
    let handle = resolve_or_load_dll(&library_name, engine, environment, state, &mut mains);
    let address = if handle == 0 {
        0
    } else {
        lookup_export(
            engine,
            state,
            environment.image_base,
            handle,
            &proc_name,
            ordinal,
        )?
    };
    tracing::debug!(
        target: "wie_modules",
        library = %library_name,
        import = %proc_name,
        address = format_args!("0x{address:#x}"),
        "ResolveDelayLoadedAPI"
    );
    if address == 0 {
        tracing::warn!(
            library = %library_name,
            import = %proc_name,
            "ResolveDelayLoadedAPI: the delay-loaded import did not resolve"
        );
    } else {
        write_guest_u64(engine, thunk_va, address)?;
        // The descriptor's `rvaHmod` slot caches the module handle, as on
        // Windows: a second call finds the module already there.
        if rva_form && hmod_field != 0 {
            write_guest_u64(engine, field_address(parent_base, hmod_field), handle)?;
        }
    }
    crate::dll_lifecycle::finish_load_as(ctx, &mains, handle, address)
}
/// Shared body of `LoadLibraryExA` / `LoadLibraryExW` — real DLL loading.
/// The file handle is ignored; of the flags, only those that suppress `DllMain`
/// or add the DLL's own folder to the search have an effect.
fn load_library_ex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    crate::dll_lifecycle::acquire_loader_lock(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let library_name_va = engine
        .read_rcx()
        .context("failed to read RCX for LoadLibraryEx")?;

    let _file_handle = engine
        .read_rdx()
        .context("failed to read RDX for LoadLibraryEx")?;

    let flags = engine
        .read_r8()
        .context("failed to read R8 for LoadLibraryEx")?;

    let library_name = if wide {
        read_wide_string_from_cpu(engine, library_name_va, MAX_PATH)?
    } else {
        read_ansi_string_from_cpu(engine, library_name_va, MAX_PATH)?
    };
    // `LOAD_WITH_ALTERED_SEARCH_PATH` and `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR`:
    // what the DLL needs may be beside it.
    // shortcut: searched last, not first; matters when the application's folder
    // has another DLL of the same name.
    const BESIDE_DLL_FLAGS: u64 = 0x0000_0008 | 0x0000_0100;
    let beside = library_name
        .rfind(['\\', '/'])
        .filter(|_| flags & BESIDE_DLL_FLAGS != 0)
        .and_then(|end| library_name.get(..end))
        .map(|folder| crate::vfs::strip_extended_prefix(folder).to_owned());
    let directories = &mut state.module_state.dll_directories;
    let added = directories.len();
    directories.push(beside);
    let mut mains = Vec::new();
    let return_value = resolve_or_load_dll(&library_name, engine, environment, state, &mut mains);
    state.module_state.dll_directories.truncate(added);
    tracing::debug!(
        target: "wie_modules",
        library = %library_name,
        flags = format_args!("0x{flags:#x}"),
        handle = format_args!("0x{return_value:#x}"),
        ok = return_value != 0,
        "LoadLibraryEx"
    );
    // A module mapped for its data or without its references runs no code.
    const NO_ENTRY_FLAGS: u64 = 0x0000_0001 | 0x0000_0002 | 0x0000_0020 | 0x0000_0040;
    if flags & NO_ENTRY_FLAGS != 0 {
        crate::dll_lifecycle::forget_attaches(state, &mains);
        mains.clear();
    }

    crate::dll_lifecycle::finish_load(ctx, &mains, return_value)
}
/// Handles `KERNEL32.dll!LoadLibraryExA`.
pub fn handle_load_library_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library_ex(ctx, false)
}
/// Handles `KERNEL32.dll!LoadLibraryExW`.
pub fn handle_load_library_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library_ex(ctx, true)
}
/// Win32 `ERROR_RESOURCE_TYPE_NOT_FOUND` — the module has no directory for the
/// requested `lpType`.
const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
/// Win32 `ERROR_RESOURCE_NAME_NOT_FOUND` — the type has no entry for `lpName`.
const ERROR_RESOURCE_NAME_NOT_FOUND: u32 = 1814;

/// Bytes to read from a module image to locate its resource section: the DOS
/// header, the NT headers and the section table. The PE format page-aligns
/// `SizeOfHeaders`, so the first two pages always hold them.
const HEADER_PREFIX_LEN: u64 = 0x2000;

/// Largest single `mem_read` into a staging buffer.
const READ_CHUNK: u64 = 0x1_0000;

/// One `lpName`/`lpType` argument, decoded: `MAKEINTRESOURCE(id)` or a guest
/// string naming the resource.
enum GuestKey {
    Id(u16),
    Name(String),
}

impl GuestKey {
    fn to_resource_key(&self) -> ResourceKey<'_> {
        match self {
            Self::Id(id) => ResourceKey::Id(*id),
            Self::Name(name) => ResourceKey::Name(name),
        }
    }
}

/// Decode one `lpName`/`lpType` argument.
///
/// A value whose high 16 bits are clear is `MAKEINTRESOURCE`, exactly as
/// `IS_INTRESOURCE` decides it (winuser.h). Otherwise it points at a guest
/// string — a `#123` string names numeric id 123, the form `rc.exe`-style
/// resource scripts and `LoadLibrary`-adjacent APIs use.
fn guest_resource_key(
    engine: &mut dyn wie_cpu::CpuEngine,
    value: u64,
    wide: bool,
    api: &str,
) -> Result<GuestKey> {
    if value >> 16 == 0 {
        return Ok(GuestKey::Id(
            u16::try_from(value & u64::from(u16::MAX)).unwrap_or(0),
        ));
    }
    let text = if wide {
        read_wide_string_from_cpu(engine, value, MAX_PATH)
    } else {
        read_ansi_string_from_cpu(engine, value, MAX_PATH)
    }
    .with_context(|| format!("failed to read the resource name for {api}"))?;
    if let Some(digits) = text.strip_prefix('#')
        && let Ok(id) = digits.parse::<u16>()
    {
        return Ok(GuestKey::Id(id));
    }
    Ok(GuestKey::Name(text))
}

/// The image base an `hModule` argument names.
///
/// NULL is the process image; anything else must be a loaded module, named
/// either by its loader handle or by its image base (`GetModuleHandle` returns
/// one, `EnumProcessModules` the other, and guests pass both).
fn resource_module_base(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    hmodule: u64,
) -> Option<u64> {
    if hmodule == 0 || hmodule == environment.image_base {
        return Some(environment.image_base);
    }
    state
        .module_state
        .loaded_modules
        .values()
        .find(|module| module.handle == hmodule || module.image_base == hmodule)
        .map(|module| module.image_base)
}

/// Copy up to `len` guest bytes at `base`, stopping at the first page that
/// cannot be read.
///
/// A module's image is mapped for the module's lifetime, so a short read only
/// happens for a malformed image — and then the walker's own bounds checks
/// turn the missing tail into "not found" rather than a handler error.
///
/// Shared with `user32`'s `DLGTEMPLATE` reader: a dialog template has no
/// length field either, so `CreateDialogIndirectParam` reads a bounded prefix
/// the same way.
pub(crate) fn read_guest_prefix(
    engine: &mut dyn wie_cpu::CpuEngine,
    base: u64,
    len: u64,
) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    let mut done = 0_u64;
    while done < len {
        let want = usize::try_from((len - done).min(READ_CHUNK)).unwrap_or(0);
        if want == 0 {
            break;
        }
        let mut chunk = vec![0_u8; want];
        if engine
            .mem_read(base.saturating_add(done), &mut chunk)
            .is_err()
        {
            break;
        }
        out.extend_from_slice(&chunk);
        done = done.saturating_add(u64::try_from(want).unwrap_or(0));
    }
    out
}

/// Locate `(type_key, name_key)` in the resource directory of the module
/// mapped at `image_base`.
///
/// Reads the module's header region and the one section holding its resource
/// directory out of guest memory: the loader keeps the image mapped, so this
/// never touches the disk.
fn find_module_resource(
    engine: &mut dyn wie_cpu::CpuEngine,
    image_base: u64,
    type_key: ResourceKey<'_>,
    name_key: ResourceKey<'_>,
    ui_language: u32,
) -> std::result::Result<ResourceLocation, ResourceMissing> {
    let headers = read_guest_prefix(engine, image_base, HEADER_PREFIX_LEN);
    let section = ResourceSection::from_headers(&headers).ok_or(ResourceMissing::Type)?;
    let rsrc = read_guest_prefix(
        engine,
        image_base.saturating_add(u64::from(section.rva)),
        u64::from(section.raw_size),
    );
    find(&rsrc, &section, type_key, name_key, ui_language)
}

/// The bytes of the resource a guest names with `(hmodule, name)`, and the
/// language of the block; `None` when the module holds no such resource.
pub(crate) fn module_resource(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    (hmodule, name, wide): (u64, u64, bool),
    type_id: u16,
) -> Result<Option<(Vec<u8>, u16)>> {
    let name = guest_resource_key(engine, name, wide, "a named resource")?;
    let Some(image_base) = resource_module_base(state, environment, hmodule) else {
        return Ok(None);
    };
    let Ok(location) = find_module_resource(
        engine,
        image_base,
        ResourceKey::Id(type_id),
        name.to_resource_key(),
        state.ui_language(),
    ) else {
        return Ok(None);
    };
    let at = image_base.saturating_add(u64::from(location.data_rva));
    let bytes = read_guest_prefix(engine, at, u64::from(location.size));
    Ok(Some((bytes, location.langid)))
}

/// Where the string `id` lies in the module mapped at `image_base`, and its
/// length in UTF-16 units: `LoadStringW` without a buffer answers with these.
pub(crate) fn string_resource(
    engine: &mut dyn wie_cpu::CpuEngine,
    image_base: u64,
    id: u16,
    ui_language: u32,
) -> Option<(u64, u16)> {
    /// `RT_STRING`: blocks of sixteen counted strings, numbered from one.
    const RT_STRING: u16 = 6;
    let block = ResourceKey::Id((id >> 4).saturating_add(1));
    let location = find_module_resource(
        engine,
        image_base,
        ResourceKey::Id(RT_STRING),
        block,
        ui_language,
    )
    .ok()?;
    let mut at = image_base.saturating_add(u64::from(location.data_rva));
    let end = at.saturating_add(u64::from(location.size));
    for slot in 0..16 {
        if at.saturating_add(2) > end {
            return None;
        }
        let mut length = [0_u8; 2];
        engine.mem_read(at, &mut length).ok()?;
        let length = u16::from_le_bytes(length);
        let text = at.saturating_add(2);
        at = text.saturating_add(u64::from(length).saturating_mul(2));
        if slot == id & 0xF {
            return (length > 0 && at <= end).then_some((text, length));
        }
    }
    None
}

/// Shared body of `FindResourceA` / `FindResourceW` / `FindResourceExW`, whose
/// type comes before the name (`ex`) and a language after it: resolve `(lpType, lpName)`
/// to a leaf of the module's own `.rsrc` tree and record where its bytes are.
///
/// `hModule` is NULL for the process image or any loaded module base; the tree
/// is read out of the module's mapped image (nothing is re-read from disk), so
/// `LockResource` can hand back a pointer into that image.
fn find_resource(
    ctx: &mut HandlerContext<'_>,
    api: &str,
    wide: bool,
    ex: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;

    let module_handle = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api}"))?;
    let mut name_value = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api}"))?;
    let mut type_value = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api}"))?;
    let mut language = state.ui_language();
    if ex {
        std::mem::swap(&mut name_value, &mut type_value);
        // A WORD. Zero is LANG_NEUTRAL: the caller's own language.
        let asked = engine.read_r9()? & 0xFFFF;
        if asked != 0 {
            language = u32::try_from(asked).unwrap_or(language);
        }
    }

    let name_key = guest_resource_key(engine, name_value, wide, api)?;
    let type_key = guest_resource_key(engine, type_value, wide, api)?;

    let Some(image_base) = resource_module_base(state, environment, module_handle) else {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return ctx.finish(0);
    };

    let location = match find_module_resource(
        engine,
        image_base,
        type_key.to_resource_key(),
        name_key.to_resource_key(),
        language,
    ) {
        Ok(location) => location,
        Err(missing) => {
            state.process.last_error = match missing {
                ResourceMissing::Type => ERROR_RESOURCE_TYPE_NOT_FOUND,
                ResourceMissing::Name => ERROR_RESOURCE_NAME_NOT_FOUND,
                ResourceMissing::Data => ERROR_RESOURCE_DATA_NOT_FOUND,
            };
            return ctx.finish(0);
        }
    };

    let data_ptr = image_base.saturating_add(u64::from(location.data_rva));
    let handle = register_resource(state, data_ptr, location.size)?;
    state.process.last_error = 0;
    ctx.finish(handle)
}
/// Handles `KERNEL32.dll!FindResourceA`.
pub fn handle_find_resource_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    find_resource(ctx, "FindResourceA", false, false)
}
/// Handles `KERNEL32.dll!FindResourceW`.
pub fn handle_find_resource_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    find_resource(ctx, "FindResourceW", true, false)
}
/// Handles `KERNEL32.dll!FindResourceExW`.
pub fn handle_find_resource_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    find_resource(ctx, "FindResourceExW", true, true)
}
/// Handles `KERNEL32.dll!LoadResource`.
pub fn handle_load_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _module_handle = engine
        .read_rcx()
        .context("failed to read RCX for LoadResource")?;

    let resource_handle = engine
        .read_rdx()
        .context("failed to read RDX for LoadResource")?;

    let return_value = find_resource_by_handle(state, resource_handle)
        .map_or(0, |resource| resource.loaded_handle);

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!LockResource`.
pub fn handle_lock_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let resource_handle = engine
        .read_rcx()
        .context("failed to read RCX for LockResource")?;

    let return_value =
        find_resource_by_handle(state, resource_handle).map_or(0, |resource| resource.data_ptr);

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!SizeofResource`.
pub fn handle_sizeof_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _module_handle = engine
        .read_rcx()
        .context("failed to read RCX for SizeofResource")?;

    let resource_handle = engine
        .read_rdx()
        .context("failed to read RDX for SizeofResource")?;

    let return_value = find_resource_by_handle(state, resource_handle)
        .map_or(0, |resource| u64::from(resource.size));

    ctx.finish(return_value)
}

/// `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS` (libloaderapi.h) — resolve the
/// module containing `lpModuleName`.
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u64 = 0x4;
/// `GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT` — do not bump the refcount.
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u64 = 0x2;
/// `GET_MODULE_HANDLE_EX_FLAG_PIN` — pin the module in memory.
const GET_MODULE_HANDLE_EX_FLAG_PIN: u64 = 0x1;

/// Module base + name for the module containing a guest address (main image
/// or a loaded DLL), if any.
pub(crate) fn module_containing(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    addr: u64,
) -> Option<(u64, String)> {
    // Main module.
    let main_size = u64::try_from(state.file_io.executable_file_bytes.len()).unwrap_or(0);
    let main_end = environment.image_base.saturating_add(main_size);
    if addr >= environment.image_base && addr < main_end {
        return Some((
            environment.image_base,
            state.process.main_module_file_name.clone(),
        ));
    }
    // Loaded guest DLLs.
    for module in state.module_state.loaded_modules.values() {
        let end = module
            .image_base
            .saturating_add(u64::try_from(module.image_size).unwrap_or(0));
        if addr >= module.image_base && addr < end {
            return Some((module.image_base, module.name.clone()));
        }
    }
    None
}
/// Handles `KERNEL32.dll!GetModuleHandleExW`.
pub fn handle_get_module_handle_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_module_handle_ex(ctx, true)
}
/// Handles `KERNEL32.dll!GetModuleHandleExA` — the ANSI spelling, so
/// `lpModuleName` is captured in the guest code page.
pub fn handle_get_module_handle_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_module_handle_ex(ctx, false)
}
/// Shared body of `GetModuleHandleExA` / `GetModuleHandleExW`.
///
/// Supports `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS` (resolve the module
/// containing `lpModuleName`); otherwise behaves like `GetModuleHandleA`/`W`
/// and writes the handle to `phModule`.
pub(crate) fn get_module_handle_ex(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    const API: &str = "GetModuleHandleEx";
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let flags = engine
        .read_rcx()
        .with_context(|| format!("{API}: failed to read RCX"))?;
    let module_name_va = engine
        .read_rdx()
        .with_context(|| format!("{API}: failed to read RDX"))?;
    let out_va = engine
        .read_r8()
        .with_context(|| format!("{API}: failed to read R8"))?;

    let handle = if flags & GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS != 0 {
        if module_name_va == 0 {
            state.process.last_error = ERROR_INVALID_PARAMETER;
            return ctx.finish(0);
        }
        module_containing(state, environment, module_name_va)
            .map(|(base, _)| base)
            .unwrap_or(0)
    } else if module_name_va == 0 {
        environment.image_base
    } else {
        let name = if wide {
            read_wide_string_from_cpu(engine, module_name_va, MAX_PATH)?
        } else {
            read_guest_ansi_lossy(engine, module_name_va, MAX_PATH)?
        };
        resolve_loaded_module_handle(&name, environment.image_base, state)
    };

    // A guest module is named by handle, base or file name; it gains the
    // reference this call hands out.
    let guest = crate::dll_lifecycle::key_of_handle(state, handle);
    let handle = match guest
        .as_ref()
        .and_then(|name| state.module_state.loaded_modules.get_mut(name))
    {
        Some(module) => {
            if flags & GET_MODULE_HANDLE_EX_FLAG_PIN != 0 {
                module.static_dependency = true;
            } else if flags & GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT == 0 {
                module.ref_count = module.ref_count.saturating_add(1);
            }
            module.handle
        }
        None => handle,
    };
    if handle == 0 {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return ctx.finish(0);
    }
    if out_va != 0 {
        crate::guest_memory::write_u64(engine, out_va, handle)?;
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetProcessId`.
///
/// Returns the pid of the process object; the `(HANDLE)-1` pseudohandle maps
/// to this session's own pid, the same value `GetCurrentProcessId` reports.
pub fn handle_get_process_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for GetProcessId")?;
    if handle == u64::MAX {
        let pid = state.process.process_id;
        return ctx.finish(u64::from(pid));
    }
    let pid = match state.kernel.sync.object(handle) {
        Some(crate::KernelObject::Process(p)) => u64::from(p.pid),
        _ => {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return ctx.finish(0);
        }
    };
    state.process.last_error = 0;
    ctx.finish(pid)
}
/// Handles `KERNEL32.dll!RtlPcToFileHeader`.
///
/// Writes the base address of the module containing `pcValue` to
/// `*pBaseOfDll` and returns it (NULL when no module contains the address).
pub fn handle_rtl_pc_to_file_header(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let pc_value = engine
        .read_rcx()
        .context("failed to read RCX for RtlPcToFileHeader")?;
    let out_va = engine
        .read_rdx()
        .context("failed to read RDX for RtlPcToFileHeader")?;
    let Some((base, _)) = module_containing(state, environment, pc_value) else {
        if out_va != 0 {
            crate::guest_memory::write_u64(engine, out_va, 0)?;
        }
        return ctx.finish(0);
    };
    if out_va != 0 {
        crate::guest_memory::write_u64(engine, out_va, base)?;
    }
    ctx.finish(base)
}
/// Handles `KERNEL32.dll!RtlLookupFunctionEntry`.
///
/// Looks up the `RUNTIME_FUNCTION` covering `controlPc` in the registered
/// `.pdata` tables; writes the module base to `*imageBase` and returns where
/// that entry lies in guest memory (NULL when not found).
pub fn handle_rtl_lookup_function_entry(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let control_pc = engine
        .read_rcx()
        .context("failed to read RCX for RtlLookupFunctionEntry")?;
    let image_base_out = engine
        .read_rdx()
        .context("failed to read RDX for RtlLookupFunctionEntry")?;
    let _history_table = engine.read_r8()?;

    let Some(found) = crate::exception::lookup_function_entry(&state.kernel.sync, control_pc)
    else {
        if image_base_out != 0 {
            crate::guest_memory::write_u64(engine, image_base_out, 0)?;
        }
        return ctx.finish(0);
    };
    let module_base = found.image_base;
    let entry_va = state.kernel.sync.function_entry_va(&found);
    if image_base_out != 0 {
        crate::guest_memory::write_u64(engine, image_base_out, module_base)?;
    }
    ctx.finish(entry_va)
}
/// Largest entry count `RtlAddFunctionTable` accepts in one table.
///
/// Not a Windows limit: the whole array is read up front, so a count misread
/// from a damaged stack would otherwise size the allocation.
const MAX_FUNCTION_TABLE_ENTRIES: u32 = 65_536;

/// Handles `KERNEL32.dll!RtlAddFunctionTable`.
///
/// `BOOLEAN RtlAddFunctionTable(PRUNTIME_FUNCTION FunctionTable,
/// DWORD NumberOfEntries, DWORD64 BaseAddress)` registers unwind data built at
/// run time — such code has no `.pdata`. The table is filed under
/// `BaseAddress`, which the lookups then treat exactly like an image base: the
/// entry fields are RVAs off it, as the `.pdata` ones are off a module base.
pub fn handle_rtl_add_function_table(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let table_va = engine
        .read_rcx()
        .context("failed to read RCX for RtlAddFunctionTable")?;
    let count = low_u32(engine.read_rdx()?, "RtlAddFunctionTable entry count")?;
    let base_address = engine
        .read_r8()
        .context("failed to read R8 for RtlAddFunctionTable")?;
    if table_va == 0 || count == 0 || count > MAX_FUNCTION_TABLE_ENTRIES {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let byte_len = usize::try_from(count)
        .unwrap_or(0)
        .saturating_mul(crate::exception::RuntimeFunction::SIZE);
    let mut raw = vec![0_u8; byte_len];
    engine
        .mem_read(table_va, &mut raw)
        .context("failed to read RtlAddFunctionTable entries")?;
    let entries: Vec<crate::exception::RuntimeFunction> = raw
        .as_chunks::<{ crate::exception::RuntimeFunction::SIZE }>()
        .0
        .iter()
        .filter_map(|chunk| crate::exception::RuntimeFunction::from_bytes(chunk.as_slice(), 0))
        .collect();

    let begin_rvas = entries.iter().map(|entry| entry.begin_address).collect();
    state.kernel.sync.add_functions(base_address, entries);
    state.kernel.sync.dynamic_function_tables.insert(
        table_va,
        crate::sync_obj::DynamicFunctionTable {
            base_address,
            begin_rvas,
        },
    );
    state.process.last_error = 0;
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!RtlDeleteFunctionTable`.
///
/// `BOOLEAN RtlDeleteFunctionTable(PRUNTIME_FUNCTION FunctionTable)` drops a
/// table by the pointer it was added with. Only the functions that table
/// described go: an unwinder must stop matching stale unwind data once the
/// owner discards the code, but the image's own `.pdata` entries that happen to
/// share the base stay.
pub fn handle_rtl_delete_function_table(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let table_va = engine
        .read_rcx()
        .context("failed to read RCX for RtlDeleteFunctionTable")?;
    let Some(removed) = state.kernel.sync.dynamic_function_tables.remove(&table_va) else {
        // A table WIE never registered: an `RtlInstallFunctionTableCallback`
        // identifier arrives the same way, tagged in its low bits and with no
        // entries to remove. Windows reports success for an unknown table, and
        // failing here would only make a guest's teardown path noisier.
        return ctx.finish(1);
    };
    let mut begins = removed.begin_rvas;
    begins.sort_unstable();
    if let Some(entries) = state
        .kernel
        .sync
        .function_tables
        .get_mut(&removed.base_address)
    {
        std::sync::Arc::make_mut(entries)
            .retain(|entry| begins.binary_search(&entry.begin_address).is_err());
        if entries.is_empty() {
            state
                .kernel
                .sync
                .function_tables
                .remove(&removed.base_address);
        }
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!RtlUnwind` — same forced-unwind machinery as
/// `RtlUnwindEx` (the extra history-table argument is absent here).
pub fn handle_rtl_unwind(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let target_frame = engine
        .read_rcx()
        .context("failed to read RCX for RtlUnwind")?;
    let target_ip = engine
        .read_rdx()
        .context("failed to read RDX for RtlUnwind")?;
    let exception_record = engine.read_r8()?;
    let return_value = engine
        .read_r9()
        .context("failed to read R9 for RtlUnwind")?;
    crate::seh::forced_unwind_to(
        engine,
        state,
        target_ip,
        (target_frame != 0).then_some(target_frame),
        exception_record,
        return_value,
    )
}
/// Win32 `ERROR_RESOURCE_DATA_NOT_FOUND` — the module has no enumerable
/// resource-name table, and (for `FindResource*`) the entry it was asked for
/// exists but its data leaf is unreadable.
const ERROR_RESOURCE_DATA_NOT_FOUND: u32 = 1812;

/// `LIST_MODULES_64BIT` in `EnumProcessModulesEx`'s `dwFilterFlag`
/// (`LIST_MODULES_ALL` carries it too; `LIST_MODULES_DEFAULT` is 0 and means
/// the process's own architecture, which for WIE is always 64-bit).
const LIST_MODULES_64BIT: u64 = 0x02;

/// One module of the process, as a guest sees it through `psapi`:
/// `(hModule, SizeOfImage, EntryPoint)`.
///
/// `hModule` is the image base — Windows' invariant for image modules, and the
/// value `SymLoadModuleEx` is called with, so an address a guest reports here
/// compares equal to the addresses it sees on its own stack.
type ModuleImage = (u64, u64, u64);

/// Size and entry point of the main executable, read from its PE headers.
///
/// The main module is not a `LoadedModule` (the session maps it directly), so
/// its `SizeOfImage` is not stored anywhere; parse it on demand rather than
/// approximate it with the file length, which is smaller than the image for
/// every non-trivial layout. A parse failure falls back to the file length —
/// enough for a caller to bound an address range, never enough to describe a
/// module the loader could not have mapped anyway.
fn main_module_image(state: &WinApiState, image_base: u64) -> (u64, u64) {
    let bytes = &state.file_io.executable_file_bytes;
    let fallback_size = u64::try_from(bytes.len()).unwrap_or(0);
    let Ok(identity) = wie_pe::pe_identity_from_bytes(
        std::path::Path::new(&state.process.main_module_path),
        bytes,
    ) else {
        return (fallback_size, image_base);
    };
    (
        identity.size_of_image,
        image_base.wrapping_add(identity.entry_rva),
    )
}

/// Every module in the process, main executable first.
///
/// Windows' load order starts with the process image and appends each DLL as it
/// is mapped; `dbghelp` relies on that to report the main module as the first
/// symbol module.
fn record_module_images(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
) -> Vec<ModuleImage> {
    let (main_size, main_entry) = main_module_image(state, environment.image_base);
    let mut images = Vec::with_capacity(state.module_state.loaded_modules.len().saturating_add(1));
    images.push((environment.image_base, main_size, main_entry));
    for module in state.module_state.loaded_modules.values() {
        images.push((
            module.image_base,
            u64::try_from(module.image_size).unwrap_or(0),
            module.image_base.wrapping_add(module.entry_rva),
        ));
    }
    images
}

/// Resolve an `HMODULE` against the process module list.
///
/// Accepts the image base as well as the loader's handle, so a guest can pass
/// back either what `EnumProcessModulesEx` reported or what `GetModuleHandle`
/// returned — `dbghelp` does the first, application code often the second.
fn module_image_by_handle(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    handle: u64,
) -> Option<ModuleImage> {
    if handle == 0 {
        return None;
    }
    record_module_images(state, environment)
        .into_iter()
        .find(|image| image.0 == handle)
        .or_else(|| {
            let module = state
                .module_state
                .loaded_modules
                .values()
                .find(|module| module.handle == handle)?;
            Some((
                module.image_base,
                u64::try_from(module.image_size).unwrap_or(0),
                module.image_base.wrapping_add(module.entry_rva),
            ))
        })
}

/// Guest path of `hModule` — the main image or a loaded guest DLL.
///
/// A loaded module's `guest_path` is synthesized from the importing module's
/// directory, which is where `LoadLibrary` *looked*, not where the file lives:
/// a bottle DLL resolved from `System32` reports itself as a sibling of the
/// exe. Callers act on this path (`dbghelp` reopens it to read the image), so
/// the bottle mapping of the module's real host file wins when there is one.
pub(crate) fn module_image_path(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    handle: u64,
) -> Option<String> {
    if handle == 0 {
        return None;
    }
    // A host-served DLL has no file, but Windows keeps it in System32.
    if let Some((name, _)) = BUILTIN_FAKE_HANDLES.iter().find(|row| row.1 == handle) {
        return Some(format!("C:\\Windows\\System32\\{name}"));
    }
    let base = module_image_by_handle(state, environment, handle)?.0;
    if base == environment.image_base {
        return Some(state.process.main_module_path.clone());
    }
    let module = state
        .module_state
        .loaded_modules
        .values()
        .find(|module| module.image_base == base)?;
    crate::vfs::host_path_to_guest(&state.file_io.volumes, &module.host_path)
        .or_else(|| Some(module.guest_path.clone()))
}

/// Base, size and path of the calling process's module number `index`.
pub(super) fn nth_module(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    index: usize,
) -> Option<(u64, u64, String)> {
    let (base, size, _) = *record_module_images(state, environment).get(index)?;
    let path = module_image_path(state, environment, base).unwrap_or_default();
    Some((base, size, path))
}

/// The modules of the process `process` names.
///
/// shortcut: of another process, its program alone; list its DLLs when a
/// program reads them.
fn process_module_images(
    state: &mut WinApiState,
    environment: crate::WinApiEnvironment,
    process: u64,
) -> Vec<ModuleImage> {
    match super::other_process(state, process) {
        Some(other) => other
            .facts
            .get()
            .map(|facts| (facts.image_base, 0, 0))
            .into_iter()
            .collect(),
        None => record_module_images(state, environment),
    }
}

/// [`module_image_path`] in the process `process` names; no module is its
/// program.
fn process_module_path(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    process: u64,
    module: u64,
) -> Option<String> {
    if module == 0 {
        return Some(super::process_image_path(state, process));
    }
    match super::other_process(state, process) {
        Some(other) => {
            let facts = other.facts.get()?;
            (facts.image_base == module).then(|| facts.image_path.clone())
        }
        None => module_image_path(state, environment, module),
    }
}

/// Handles `KERNEL32.dll!EnumProcessModulesEx` and its `K32EnumProcessModulesEx`
/// alias (the name Wine's `dbghelp` imports from `kernelbase.dll`).
///
/// Writes the module handles into `lphModule` and the byte size the full list
/// needs into `lpcbNeeded`, following the documented buffer contract: a buffer
/// that is too small fails with `ERROR_INSUFFICIENT_BUFFER` after the needed
/// size is reported, which is how a caller that starts with `alloc = 256`
/// (`dbghelp`'s `load_and_grow_modules`) learns to grow. `dwFilterFlag` of
/// `LIST_MODULES_32BIT` alone asks for WOW64 modules, of which a 64-bit process
/// has none.
pub fn handle_enum_process_modules_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = {
        let environment = ctx.environment;
        let engine = &mut *ctx.engine;
        let state = &mut *ctx.state;
        let process = engine.read_rcx()?;
        let modules_va = engine.read_rdx()?;
        let cb = engine.read_r8()? & 0xffff_ffff;
        let needed_va = engine.read_r9()?;
        let filter = arg(engine, 4)? & 0xffff_ffff;

        // `LIST_MODULES_32BIT` alone (0x01) asks for WOW64 modules, of which a
        // 64-bit process has none.
        let wants_64bit = filter == 0 || filter & LIST_MODULES_64BIT != 0;
        let images: Vec<ModuleImage> = if wants_64bit {
            process_module_images(state, environment, process)
        } else {
            Vec::new()
        };
        write_module_handle_list(engine, state, &images, modules_va, cb, needed_va)?
    };
    ctx.finish(value)
}

/// Write `images` into the caller's `HMODULE` array under the documented
/// buffer contract, returning the `BOOL` the caller reports.
///
/// A buffer too small for the whole list, or none, gets the handles that fit
/// and the needed size, and the call succeeds: comparing the two sizes is how a
/// caller learns to grow. .NET asks with no buffer first. Shared by
/// `EnumProcessModulesEx` and `K32EnumProcessModules`, whose only difference is
/// which list the caller asks for.
fn write_module_handle_list(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    images: &[ModuleImage],
    modules_va: u64,
    cb: u64,
    needed_va: u64,
) -> Result<u64> {
    let needed = u64::try_from(images.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(8);
    if needed_va != 0 {
        // `lpcbNeeded` is an `LPDWORD`: four bytes. Storing eight overwrites the
        // four bytes past the caller's variable, and MSVC puts the frame's `/GS`
        // cookie at exactly that address — so the caller's own cookie check fails
        // on return (`fast_fail(2)`) instead of growing its buffer and retrying.
        // Chromium's `EnumProcessModules` probe loop is that shape, which is what
        // made this a startup crash rather than a wrong number.
        write_guest_u32(engine, needed_va, u32::try_from(needed).unwrap_or(u32::MAX))?;
    }
    // Room for whole handles only: a caller that sized `cb` for N modules and a
    // half gets N, the same as Windows.
    let room = usize::try_from(cb / 8).unwrap_or(usize::MAX);
    if modules_va != 0 && room != 0 {
        let mut bytes = Vec::with_capacity(usize::try_from(needed).unwrap_or(0));
        for image in images.iter().take(room) {
            bytes.extend_from_slice(&image.0.to_le_bytes());
        }
        engine
            .mem_write(modules_va, &bytes)
            .context("failed to write the process module list")?;
    }
    state.process.last_error = 0;
    Ok(1)
}

/// Handles `KERNEL32.dll!K32EnumProcessModules` — the `psapi` spelling Wine's
/// PE `psapi.dll` forwards here.
///
/// Equivalent to `EnumProcessModulesEx` with `LIST_MODULES_ALL`: the process's
/// own modules, main image first.
pub fn handle_k32_enum_process_modules(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let value = {
        let environment = ctx.environment;
        let engine = &mut *ctx.engine;
        let state = &mut *ctx.state;
        let process = engine.read_rcx()?;
        let modules_va = engine.read_rdx()?;
        let cb = engine.read_r8()? & 0xffff_ffff;
        let needed_va = engine.read_r9()?;
        let images = process_module_images(state, environment, process);
        write_module_handle_list(engine, state, &images, modules_va, cb, needed_va)?
    };
    ctx.finish(value)
}

/// Handles `KERNEL32.dll!K32EnumProcesses` — every process that runs, the
/// caller's parent, and the children it still holds.
///
/// The documented contract is a `DWORD` array plus `lpcbNeeded`, so the count is
/// what varies: a guest that sized its array for one PID still gets it, and a
/// parent that enumerates to find the
/// children it launched sees their pids instead of only its own. A finished
/// child drops back out, as it does on Windows.
pub fn handle_k32_enum_processes(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = {
        let engine = &mut *ctx.engine;
        let state = &mut *ctx.state;
        let processes_va = engine.read_rcx()?;
        let cb = engine.read_rdx()? & 0xffff_ffff;
        let needed_va = engine.read_r8()?;

        let mut pids = vec![state.process.process_id];
        if state.process.parent_process_id != 0 {
            pids.push(state.process.parent_process_id);
        }
        pids.extend(state.kernel.sync.live_child_pids());
        pids.extend(
            crate::sync_obj::running_processes()
                .iter()
                .map(|process| process.pid),
        );
        pids.sort_unstable();
        pids.dedup();
        // What fits is written, and that much is reported: a caller whose array
        // came back full asks again with a larger one.
        pids.truncate(usize::try_from(cb / 4).unwrap_or(usize::MAX));
        if needed_va != 0 {
            // `lpcbNeeded` is an `LPDWORD` here too; see
            // [`write_module_handle_list`] for what an eight-byte store costs.
            write_guest_u32(engine, needed_va, u32::try_from(pids.len() * 4)?)?;
        }
        if processes_va != 0 {
            for (index, pid) in pids.iter().enumerate() {
                let offset = u64::try_from(index).unwrap_or(0).saturating_mul(4);
                engine
                    .mem_write(processes_va.saturating_add(offset), &pid.to_le_bytes())
                    .context("failed to write the process id list")?;
            }
        }
        state.process.last_error = 0;
        1
    };
    ctx.finish(value)
}

/// Handles `KERNEL32.dll!K32GetModuleFileNameExA` — the ANSI spelling of
/// [`handle_get_module_file_name_ex_w`], same truncation contract.
pub fn handle_k32_get_module_file_name_ex_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let process = ctx.engine.read_rcx()?;
    let handle = ctx.engine.read_rdx()?;
    let path = process_module_path(ctx.state, ctx.environment, process, handle);
    let buffer = (ctx.engine.read_r8()?, ctx.engine.read_r9()?);
    finish_module_path(ctx, path, buffer, false)
}

/// Handles `KERNEL32.dll!K32GetProcessImageFileNameA`.
///
/// `psapi` reports a device-form path (`\Device\HarddiskVolume1\…`); WIE has no
/// device namespace, so the guest path of the process image stands in — what
/// every caller does with it is reopen the file or compare a suffix.
pub fn handle_k32_get_process_image_file_name_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_process_image_file_name(ctx, false)
}

/// Handles `KERNEL32.dll!K32GetProcessImageFileNameW` — the wide spelling of
/// [`handle_k32_get_process_image_file_name_a`].
pub fn handle_k32_get_process_image_file_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_process_image_file_name(ctx, true)
}

/// Shared body of `K32GetProcessImageFileNameA` / `…W`.
fn get_process_image_file_name(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let process = engine.read_rcx()?;
    let buffer_va = engine.read_rdx()?;
    let buffer_len = engine.read_r8()?;

    let path = super::process_image_path(state, process);
    if buffer_va == 0 || buffer_len == 0 || path.is_empty() {
        state.process.last_error = if path.is_empty() {
            ERROR_INVALID_PARAMETER
        } else {
            ERROR_INSUFFICIENT_BUFFER
        };
        return ctx.finish(0);
    }
    let capacity = usize::try_from(buffer_len).unwrap_or(usize::MAX);
    let content = if wide {
        path.encode_utf16().count()
    } else {
        crate::vfs::encode_acp(&path).len()
    };
    if content >= capacity {
        state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
        return ctx.finish(0);
    }
    let written = if wide {
        crate::guest_string::write_utf16_c_string(engine, buffer_va, capacity, &path)?
    } else {
        crate::guest_string::write_ansi_c_string(engine, buffer_va, capacity, &path)?
    };
    state.process.last_error = 0;
    ctx.finish(u64::try_from(written).unwrap_or(0))
}

/// Handles `K32GetModuleBaseNameA` / `K32GetModuleBaseNameW` — the file-name
/// portion of `hModule`'s guest path.
fn get_module_base_name(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let environment = ctx.environment;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let process = engine.read_rcx()?;
    let handle = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let buffer_len = engine.read_r9()?;

    let Some(path) = process_module_path(state, environment, process, handle) else {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    };
    let base_name = crate::vfs::guest_basename(&path).to_owned();
    if buffer_va == 0 || buffer_len == 0 {
        state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
        return ctx.finish(0);
    }
    let capacity = usize::try_from(buffer_len).unwrap_or(usize::MAX);
    let content = if wide {
        base_name.encode_utf16().count()
    } else {
        crate::vfs::encode_acp(&base_name).len()
    };
    let written = if wide {
        crate::guest_string::write_utf16_c_string(engine, buffer_va, capacity, &base_name)?
    } else {
        crate::guest_string::write_ansi_c_string(engine, buffer_va, capacity, &base_name)?
    };
    // The documented truncation: the buffer holds `nSize - 1` characters plus
    // the NUL and the return value is `nSize`.
    let truncated = content >= capacity;
    state.process.last_error = if truncated {
        ERROR_INSUFFICIENT_BUFFER
    } else {
        0
    };
    let return_value = if truncated {
        buffer_len
    } else {
        u64::try_from(written).unwrap_or(0)
    };
    ctx.finish(return_value)
}

/// Handles `KERNEL32.dll!K32GetModuleBaseNameA`.
pub fn handle_k32_get_module_base_name_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_module_base_name(ctx, false)
}

/// Handles `KERNEL32.dll!K32GetModuleBaseNameW`.
pub fn handle_k32_get_module_base_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_module_base_name(ctx, true)
}

/// Byte width of an x64 `PROCESS_MEMORY_COUNTERS`.
const PROCESS_MEMORY_COUNTERS_SIZE: u64 = 72;

/// Reported for a process nothing is known of (a session without an address
/// space, in tests).
const FAKE_MEMORY_USAGE: wie_cpu::MemoryUsage = wie_cpu::MemoryUsage {
    committed: 64 * 1024 * 1024,
    resident: 48 * 1024 * 1024,
};
/// Reported `PageFaultCount`.
const FAKE_PAGE_FAULT_COUNT: u32 = 12_345;

/// Handles `KERNEL32.dll!K32GetProcessMemoryInfo`.
///
/// The working set and the commit charge are real. The rest are the plausible
/// numbers a task manager needs to render a bar.
/// The peaks are the current values. `cb` must cover the whole x64
/// `PROCESS_MEMORY_COUNTERS`, as Windows requires.
pub fn handle_k32_get_process_memory_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let process = engine.read_rcx()?;
    let counters_va = engine.read_rdx()?;
    let cb = engine.read_r8()?;

    if counters_va == 0 || cb < PROCESS_MEMORY_COUNTERS_SIZE {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    // PROCESS_MEMORY_COUNTERS (x64):
    //   DWORD  cb;                           +0
    //   DWORD  PageFaultCount;               +4
    //   SIZE_T PeakWorkingSetSize;           +8
    //   SIZE_T WorkingSetSize;               +16
    //   SIZE_T QuotaPeakPagedPoolUsage;      +24
    //   SIZE_T QuotaPagedPoolUsage;          +32
    //   SIZE_T QuotaPeakNonPagedPoolUsage;   +40
    //   SIZE_T QuotaNonPagedPoolUsage;       +48
    //   SIZE_T PagefileUsage;                +56
    //   SIZE_T PeakPagefileUsage;            +64
    let memory =
        super::with_process_facts(state, process, crate::sync_obj::ProcessFacts::memory_usage)
            .unwrap_or(FAKE_MEMORY_USAGE);
    let mut counters = [0_u8; PROCESS_MEMORY_COUNTERS_SIZE as usize];
    counters[0..4].copy_from_slice(
        &u32::try_from(PROCESS_MEMORY_COUNTERS_SIZE)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    counters[4..8].copy_from_slice(&FAKE_PAGE_FAULT_COUNT.to_le_bytes());
    for offset in [8_usize, 16] {
        counters[offset..offset + 8].copy_from_slice(&memory.resident.to_le_bytes());
    }
    for offset in [24_usize, 32] {
        counters[offset..offset + 8].copy_from_slice(&(128 * 1024_u64).to_le_bytes());
    }
    for offset in [40_usize, 48] {
        counters[offset..offset + 8].copy_from_slice(&(16 * 1024_u64).to_le_bytes());
    }
    for offset in [56_usize, 64] {
        counters[offset..offset + 8].copy_from_slice(&memory.committed.to_le_bytes());
    }
    engine
        .mem_write(counters_va, &counters)
        .context("failed to write PROCESS_MEMORY_COUNTERS")?;
    state.process.last_error = 0;
    ctx.finish(1)
}

/// Byte width of an x64 `PERFORMANCE_INFORMATION`.
const PERFORMANCE_INFORMATION_SIZE: u64 = 104;

/// Handles `KERNEL32.dll!K32GetPerformanceInfo`.
///
/// The system-wide counterpart of [`handle_k32_get_process_memory_info`]: page
/// counts derived from the same fixed 4 KiB page the memory-status handlers
/// report, so a guest that cross-checks the two sees one consistent machine.
pub fn handle_k32_get_performance_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let info_va = engine.read_rcx()?;
    let cb = engine.read_rdx()?;

    if info_va == 0 || cb < PERFORMANCE_INFORMATION_SIZE {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    /// `dwPageSize` — the same 4 KiB page the memory-status handlers report.
    const PAGE_SIZE: u64 = 4096;
    /// `PhysicalTotal` in pages: 8 GiB of RAM.
    const PHYSICAL_PAGES: u64 = 8 * 1024 * 1024 * 1024 / PAGE_SIZE;
    /// `PhysicalAvailable` in pages: three quarters of it.
    const AVAILABLE_PAGES: u64 = PHYSICAL_PAGES / 4 * 3;

    // PERFORMANCE_INFORMATION (x64):
    //   DWORD  cb;                 +0
    //   SIZE_T CommitTotal;        +8
    //   SIZE_T CommitLimit;        +16
    //   SIZE_T CommitPeak;         +24
    //   SIZE_T PhysicalTotal;      +32
    //   SIZE_T PhysicalAvailable;  +40
    //   SIZE_T SystemCache;        +48
    //   SIZE_T KernelTotal;        +56
    //   SIZE_T KernelPaged;        +64
    //   SIZE_T KernelNonpaged;     +72
    //   SIZE_T PageSize;           +80
    //   DWORD  PageCount;          +88
    //   DWORD  HandleCount;        +92
    //   DWORD  ProcessCount;       +96
    //   DWORD  ThreadCount;        +100
    let mut info = [0_u8; PERFORMANCE_INFORMATION_SIZE as usize];
    info[0..4].copy_from_slice(
        &u32::try_from(PERFORMANCE_INFORMATION_SIZE)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    let sizes: [(usize, u64); 7] = [
        (8, 1_048_576),
        (16, PHYSICAL_PAGES / 2),
        (24, 1_048_576),
        (32, PHYSICAL_PAGES),
        (40, AVAILABLE_PAGES),
        (48, 65_536),
        (56, 131_072),
    ];
    for (offset, value) in sizes {
        info[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [(64_usize, 98_304_u64), (72, 32_768), (80, PAGE_SIZE)] {
        info[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    info[88..92].copy_from_slice(
        &u32::try_from(PHYSICAL_PAGES)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    info[92..96].copy_from_slice(&256_u32.to_le_bytes());
    info[96..100].copy_from_slice(&1_u32.to_le_bytes());
    info[100..104].copy_from_slice(&1_u32.to_le_bytes());
    engine
        .mem_write(info_va, &info)
        .context("failed to write PERFORMANCE_INFORMATION")?;
    state.process.last_error = 0;
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!FreeResource`.
///
/// Obsolete since 32-bit Windows and documented as returning `NULL` on success;
/// WIE's `LoadResource` hands out the resource's own address rather than a
/// reference-counted handle, so there is nothing to release.
pub fn handle_free_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!GetModuleInformation` and its `K32` alias.
///
/// Fills the x64 `MODULEINFO` (`lpBaseOfDll`, `SizeOfImage`, `EntryPoint`) of
/// `hModule`. `dbghelp` reads the base and size out of it to build each symbol
/// module, so an unknown handle fails rather than reporting a zero-size module
/// at address 0.
pub fn handle_get_module_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let environment = ctx.environment;
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let _process = engine.read_rcx()?;
    let handle = engine.read_rdx()?;
    let info_va = engine.read_r8()?;
    let cb = engine.read_r9()?;

    if info_va == 0 || cb < MODULEINFO_SIZE {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some((base, size, entry)) = module_image_by_handle(state, environment, handle) else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };

    let mut info = [0_u8; MODULEINFO_SIZE as usize];
    info[0..8].copy_from_slice(&base.to_le_bytes());
    let size_u32 = u32::try_from(size).unwrap_or(u32::MAX);
    info[8..12].copy_from_slice(&size_u32.to_le_bytes());
    info[16..24].copy_from_slice(&entry.to_le_bytes());
    engine
        .mem_write(info_va, &info)
        .context("failed to write MODULEINFO")?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!GetModuleFileNameExW` and its `K32` alias.
///
/// Copies the guest path of `hModule` into the caller's buffer and returns the
/// character count. A buffer too small for the path plus its terminator is
/// filled, reported as `nSize` characters, and flagged with
/// `ERROR_INSUFFICIENT_BUFFER` — the documented truncation contract.
pub fn handle_get_module_file_name_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let process = ctx.engine.read_rcx()?;
    let handle = ctx.engine.read_rdx()?;
    let path = process_module_path(ctx.state, ctx.environment, process, handle);
    let buffer = (ctx.engine.read_r8()?, ctx.engine.read_r9()?);
    finish_module_path(ctx, path, buffer, true)
}

/// Byte width of an x64 `MODULEINFO` (`lpBaseOfDll`, `SizeOfImage`,
/// `EntryPoint`).
const MODULEINFO_SIZE: u64 = 24;

/// Directories `SearchPath` falls back to when the caller passes no `lpPath`:
/// the documented order — the application's directory, the current directory,
/// the Windows directory, System32, then `PATH`.
pub(super) fn default_search_dirs(state: &WinApiState) -> Vec<String> {
    let mut dirs = Vec::with_capacity(4);
    if !state.process.main_module_path.is_empty() {
        dirs.push(crate::vfs::guest_parent(&state.process.main_module_path));
    }
    dirs.push(state.file_io.cwd_utf8());
    dirs.push(crate::vfs::GUEST_WINDOWS_DIR.to_owned());
    dirs.push(crate::vfs::GUEST_SYSTEM_DIR.to_owned());
    let path = state
        .process
        .environment
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"));
    if let Some((_, path)) = path {
        let listed = path.split(';').map(|dir| dir.trim().trim_matches('"'));
        dirs.extend(listed.filter(|dir| !dir.is_empty()).map(ToOwned::to_owned));
    }
    dirs
}

/// First candidate path that exists in the bottle, or `None`.
fn first_existing_path(state: &WinApiState, candidates: &[String]) -> Option<String> {
    candidates
        .iter()
        .find(|candidate| {
            crate::kernel32::file_io::file_attributes_for_path(state, candidate)
                != INVALID_FILE_ATTRIBUTES
        })
        .cloned()
}

/// Handles `KERNEL32.dll!SearchPathW` / `SearchPathA`.
///
/// The search runs against the bottle rather than the host filesystem:
/// `lpPath` is honoured as a semicolon-separated directory list, `NULL` means
/// [`default_search_dirs`], and a name that already carries a separator or a
/// drive is tried once as given. On a hit the full path is copied into
/// `lpBuffer` and `lpFilePart` receives a pointer to the file-name portion —
/// what Wine's `dbghelp` uses to resolve a module's directory when it looks for
/// symbol files. A buffer too small reports the size it needs (content plus
/// terminator), the documented contract; no match returns 0.
pub fn handle_search_path(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let search_dirs_va = engine.read_rcx()?;
    let file_name_va = engine.read_rdx()?;
    let extension_va = engine.read_r8()?;
    let buffer_len = engine.read_r9()?;
    let buffer_va = arg(engine, 4)?;
    let file_part_va = arg(engine, 5)?;

    let file_name = crate::guest_string::read_arg_string(engine, file_name_va, wide)?;
    if file_name.is_empty() {
        ctx.last_error()
            .set_process_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    }
    let extension = crate::guest_string::read_arg_string(engine, extension_va, wide)?;
    let search_dirs = if search_dirs_va == 0 {
        default_search_dirs(state)
    } else {
        crate::guest_string::read_arg_string(engine, search_dirs_va, wide)?
            .split(';')
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    };

    let mut candidates: Vec<String> = Vec::new();
    if file_name.contains(['\\', '/', ':']) {
        candidates.push(file_name.clone());
    } else {
        let with_extension = extension.is_empty() || file_name.contains('.');
        for dir in &search_dirs {
            let dir = dir.trim_end_matches(['\\', '/']);
            candidates.push(format!("{dir}\\{file_name}"));
            // The extension is appended only to a name that has none.
            if !with_extension {
                candidates.push(format!("{dir}\\{file_name}{extension}"));
            }
        }
    }

    let Some(found) = first_existing_path(state, &candidates) else {
        ctx.last_error()
            .set_process_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    };

    // Content plus terminator, in the caller's units (UTF-16 units or bytes).
    let unit_len = |text: &str| {
        if wide {
            u64::try_from(text.encode_utf16().count()).unwrap_or(u64::MAX)
        } else {
            u64::try_from(crate::guest_string::encode_cp1252(text).len()).unwrap_or(u64::MAX)
        }
    };
    let needed = unit_len(&found).saturating_add(1);
    if buffer_va == 0 || buffer_len < needed {
        return ctx.finish(needed);
    }
    let written =
        crate::guest_string::write_out_string(engine, buffer_va, buffer_len, &found, wide)?;
    if file_part_va != 0 {
        let name_start = found
            .rfind(['\\', '/'])
            .map_or(0, |slash| slash.saturating_add(1));
        let prefix = found.get(..name_start).unwrap_or("");
        let unit_size = if wide { 2 } else { 1 };
        let file_part = buffer_va.saturating_add(unit_len(prefix).saturating_mul(unit_size));
        write_guest_u64(engine, file_part_va, file_part)?;
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(written)
}

/// Handles `KERNEL32.dll!SearchPathW`.
pub fn handle_search_path_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_search_path(ctx, true)
}

/// Handles `KERNEL32.dll!SearchPathA`.
pub fn handle_search_path_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_search_path(ctx, false)
}

/// Handles `KERNEL32.dll!EnumResourceNames*` and `EnumResourceLanguages*`.
///
/// WIE does not track the module's `.rsrc` name table, so no resources are
/// enumerable: returns FALSE with `ERROR_RESOURCE_DATA_NOT_FOUND` without
/// invoking the callback.
pub fn handle_enum_resource_names_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _module = ctx.engine.read_rcx()?;
    let _resource_type = ctx.engine.read_rdx()?;
    let _callback = ctx.engine.read_r8()?;
    let _lparam = ctx.engine.read_r9()?;
    ctx.state.process.last_error = ERROR_RESOURCE_DATA_NOT_FOUND;
    ctx.finish(0)
}

#[cfg(test)]
mod tests {
    use super::resolve_windows_dll_path;
    use super::{
        BUILTIN_EXPORT_THUNK_SIZE, BUILTIN_FAKE_HANDLES, BUILTIN_HANDLE_STRIDE,
        BUILTIN_IMAGE_HEADERS, BUILTIN_IMAGE_SIZE, BUILTIN_NT_HEADERS, BUILTIN_SECTIONS,
        BUILTIN_SERVICE_STUB_SIZE, FAKE_NTDLL_MODULE, builtin_export_layout,
        builtin_fake_handle_for_name, builtin_image_page, builtin_module_exports,
        builtin_module_images, builtin_thunk_stride, handle_rtl_add_function_table,
        handle_rtl_delete_function_table, handle_rtl_lookup_function_entry,
        map_builtin_module_images, ntdll_syscall_exports,
    };
    use crate::WinApiEnvironment;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// Guest buffer the psapi handler tests write into.
    const BUFFER_VA: u64 = 0x3000;

    fn write_regs(engine: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        engine.write_rcx(rcx).ok();
        engine.write_rdx(rdx).ok();
        engine.write_r8(r8).ok();
        engine.write_r9(r9).ok();
    }

    fn read_u32_guest(engine: &mut IcedCpu, address: u64, offset: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine
            .mem_read(address.saturating_add(offset), &mut bytes)
            .expect("read u32");
        u32::from_le_bytes(bytes)
    }

    fn read_u64_guest(engine: &mut IcedCpu, address: u64, offset: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        engine
            .mem_read(address.saturating_add(offset), &mut bytes)
            .expect("read u64");
        u64::from_le_bytes(bytes)
    }

    fn environment_with_image_base(image_base: u64) -> WinApiEnvironment {
        WinApiEnvironment {
            image_base,
            ..test_environment()
        }
    }

    #[test]
    fn k32_enum_processes_reports_the_current_pid() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // Array of one DWORD at BUFFER_VA, cbNeeded at BUFFER_VA + 8.
        write_regs(&mut engine, BUFFER_VA, 4, BUFFER_VA + 8, 0);
        let result = crate::kernel32::handle_k32_enum_processes(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("K32EnumProcesses");

        assert_eq!(result.return_value, 1);
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 0),
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID
        );
        assert_eq!(read_u32_guest(&mut engine, BUFFER_VA, 8), 4);
        assert_eq!(state.process.last_error, 0);
    }

    /// A child is enumerated while the parent holds a handle to it, and drops
    /// out when the last handle closes.
    ///
    /// The parent finds the helpers it launched by pid, so a child that is
    /// missing from the list (or one that never leaves it) breaks the parent's
    /// bookkeeping rather than its own. A reaped child is still listed — Windows
    /// keeps the process object alive until its last handle closes — which is
    /// what makes `K32EnumProcesses` answerable while a child is exiting.
    #[test]
    fn k32_enum_processes_lists_live_children() {
        const CHILD_PID: u32 = 0x1235;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let (_, child) = state.kernel.sync.register_process(CHILD_PID);

        // Room for two DWORDs at BUFFER_VA, cbNeeded at BUFFER_VA + 8.
        write_regs(&mut engine, BUFFER_VA, 8, BUFFER_VA + 8, 0);
        let result = crate::kernel32::handle_k32_enum_processes(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("K32EnumProcesses");
        assert_eq!(result.return_value, 1);
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA + 8, 0),
            8,
            "cbNeeded: this process and its child"
        );
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 0),
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID
        );
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 4),
            CHILD_PID,
            "the child's pid must be in the list"
        );

        // A reaped child stays listed while its handle is open...
        child.finish(0);
        write_regs(&mut engine, BUFFER_VA, 8, BUFFER_VA + 8, 0);
        let result = crate::kernel32::handle_k32_enum_processes(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("K32EnumProcesses");
        assert_eq!(result.return_value, 1);
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA + 8, 0),
            8,
            "a reaped child is still reachable through its open handle"
        );

        // ...and disappears with its last handle.
        let handle = state
            .kernel
            .sync
            .pid_to_handle(CHILD_PID)
            .expect("child handle");
        assert!(state.kernel.sync.remove_object(handle));
        assert_eq!(state.kernel.sync.pid_to_handle(CHILD_PID), None);
        write_regs(&mut engine, BUFFER_VA, 8, BUFFER_VA + 8, 0);
        let result = crate::kernel32::handle_k32_enum_processes(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("K32EnumProcesses");
        assert_eq!(result.return_value, 1);
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA + 8, 0),
            4,
            "closing the last handle takes the pid with it"
        );
    }

    /// `lpcbNeeded` is an `LPDWORD`, so the handler must store four bytes and
    /// leave whatever follows the caller's variable alone.
    ///
    /// Eight bytes is not survivable for the shape every real caller has: MSVC
    /// puts the frame's `/GS` cookie immediately after a `DWORD cbNeeded` local,
    /// so the tail of an eight-byte store zeroes the cookie's low half and the
    /// caller dies in its own epilogue check with `fast_fail(2)` — before it can
    /// grow the buffer and retry. That was VSCodium's first start-up crash.
    #[test]
    fn k32_enum_processes_writes_a_dword_of_needed_and_no_more() {
        /// What sits after the caller's `cbNeeded`, where the stack cookie lives.
        const SENTINEL: u32 = 0xdead_beef;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(BUFFER_VA + 12, &SENTINEL.to_le_bytes())
            .expect("seed the word after cbNeeded");
        // The documented probe: no array, no bytes to hold one.
        write_regs(&mut engine, 0, 0, BUFFER_VA + 8, 0);
        let result = crate::kernel32::handle_k32_enum_processes(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("K32EnumProcesses");

        assert_eq!(result.return_value, 1);
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 8),
            0,
            "the bytes written, not the ones there are"
        );
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 12),
            SENTINEL,
            "the four bytes after cbNeeded are the caller's, not ours"
        );
    }

    /// Every module has a path of its own: a plugin looks for its files beside
    /// itself, not beside the program.
    #[test]
    fn get_module_file_name_answers_for_the_module_asked() {
        const BUFFER_VA: u64 = 0x1000;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let mut path_of = |handle: u64, size: u64| {
            engine.write_rcx(handle).expect("rcx");
            engine.write_rdx(BUFFER_VA).expect("rdx");
            engine.write_r8(size).expect("r8");
            let length = crate::kernel32::handle_get_module_file_name_a(
                &mut crate::HandlerContext::new(&mut engine, test_environment(), &mut state),
            )
            .expect("GetModuleFileNameA")
            .return_value;
            let mut text = vec![0_u8; usize::try_from(length).expect("length")];
            engine.mem_read(BUFFER_VA, &mut text).expect("read");
            (
                String::from_utf8_lossy(&text).into_owned(),
                state.process.last_error,
            )
        };
        let user32 = super::builtin_fake_handle_for_name("user32.dll").expect("user32");
        assert_eq!(
            path_of(user32, 260),
            (r"C:\Windows\System32\user32.dll".to_owned(), 0)
        );
        assert_eq!(path_of(user32, 5), ("C:\\W\0".to_owned(), 122), "cut");
        assert_eq!(path_of(0xDEAD_0000, 260), (String::new(), 126));
    }

    /// A host-served DLL the guest loaded by name is a module of the process:
    /// `GetModuleHandle` answers the handle `LoadLibrary` handed out, and stops
    /// answering it once `FreeLibrary` has given every reference back.
    ///
    /// This is how Chromium's GPU process reaches `dxgi.dll`: ANGLE loads it,
    /// and `InitializeDirectComposition` (`ui/gl/direct_composition_support.cc`)
    /// asks for it with `GetModuleHandle` and reads NULL as "this Windows
    /// predates DXGI" — the skip costs the window its DirectComposition surface.
    #[test]
    fn get_module_handle_answers_a_builtin_the_guest_loaded() {
        const NAME_VA: u64 = 0x1000;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let dxgi = super::builtin_fake_handle_for_name("dxgi.dll").expect("dxgi is host-served");
        let name: Vec<u8> = "dxgi.dll"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .chain([0, 0])
            .collect();
        engine.mem_write(NAME_VA, &name).expect("write the name");

        let get = |engine: &mut IcedCpu, state: &mut crate::WinApiState| {
            engine.write_rcx(NAME_VA).ok();
            crate::kernel32::handle_get_module_handle_w(&mut crate::HandlerContext::new(
                engine,
                test_environment(),
                state,
            ))
            .expect("GetModuleHandleW")
            .return_value
        };

        // Not loaded yet: NULL, because the module is not in the process.
        assert_eq!(get(&mut engine, &mut state), 0);
        assert_eq!(state.process.last_error, 126, "ERROR_MOD_NOT_FOUND");

        // `LoadLibraryExW("dxgi.dll", NULL, 0)` — the path ANGLE takes.
        let mut mains = Vec::new();
        let loaded = super::resolve_or_load_dll(
            "dxgi.dll",
            &mut engine,
            test_environment(),
            &mut state,
            &mut mains,
        );
        assert_eq!(loaded, dxgi);
        assert_eq!(get(&mut engine, &mut state), dxgi);
        assert_eq!(state.process.last_error, 0);

        // A second load needs a second free: Windows counts references.
        let loaded_again = super::resolve_or_load_dll(
            "dxgi.dll",
            &mut engine,
            test_environment(),
            &mut state,
            &mut mains,
        );
        assert_eq!(loaded_again, dxgi);
        let free = |state: &mut crate::WinApiState, engine: &mut IcedCpu| {
            engine.write_rcx(dxgi).ok();
            crate::dll_lifecycle::free_library(
                &mut crate::HandlerContext::new(engine, test_environment(), state),
                dxgi,
            )
            .expect("FreeLibrary")
            .return_value
        };
        let mut engine2 = test_engine();
        assert_eq!(free(&mut state, &mut engine2), 1);
        assert_eq!(
            get(&mut engine, &mut state),
            dxgi,
            "one reference is still outstanding"
        );
        assert_eq!(free(&mut state, &mut engine2), 1);
        assert_eq!(get(&mut engine, &mut state), 0, "every reference is gone");
    }

    #[test]
    fn k32_enum_process_modules_starts_with_the_main_image() {
        const IMAGE_BASE: u64 = 0x1_4000_0000;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // Room for one HMODULE; cbNeeded at BUFFER_VA + 8.
        write_regs(&mut engine, 0, BUFFER_VA, 8, BUFFER_VA + 8);
        let result =
            crate::kernel32::handle_k32_enum_process_modules(&mut crate::HandlerContext::new(
                &mut engine,
                environment_with_image_base(IMAGE_BASE),
                &mut state,
            ))
            .expect("K32EnumProcessModules");

        assert_eq!(result.return_value, 1);
        assert_eq!(read_u64_guest(&mut engine, BUFFER_VA, 0), IMAGE_BASE);
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 8),
            8,
            "no guest DLLs are loaded, so the main image is the whole list"
        );
        assert_eq!(state.process.last_error, 0);
    }

    /// The same width contract for the module list, on the probe every caller
    /// starts with: `cbNeeded` is one `DWORD`, and the four bytes after it are the
    /// caller's stack cookie on the MSVC codegen Chromium compiles to.
    #[test]
    fn k32_enum_process_modules_writes_a_dword_of_needed_and_no_more() {
        /// What sits after the caller's `cbNeeded`, where the stack cookie lives.
        const SENTINEL: u32 = 0xdead_beef;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(BUFFER_VA + 12, &SENTINEL.to_le_bytes())
            .expect("seed the word after cbNeeded");
        write_regs(&mut engine, 0, 0, 0, BUFFER_VA + 8);
        let result =
            crate::kernel32::handle_k32_enum_process_modules(&mut crate::HandlerContext::new(
                &mut engine,
                environment_with_image_base(0x1_4000_0000),
                &mut state,
            ))
            .expect("K32EnumProcessModules");

        assert_eq!(result.return_value, 1);
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 8),
            8,
            "cbNeeded is still reported on the probe"
        );
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 12),
            SENTINEL,
            "the four bytes after cbNeeded are the caller's, not ours"
        );
    }

    #[test]
    fn k32_get_process_memory_info_fills_non_zero_counters() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_regs(&mut engine, u64::MAX, BUFFER_VA, 72, 0);
        let result = crate::kernel32::handle_k32_get_process_memory_info(
            &mut crate::HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("K32GetProcessMemoryInfo");

        assert_eq!(result.return_value, 1);
        assert_eq!(read_u32_guest(&mut engine, BUFFER_VA, 0), 72, "cb");
        assert_eq!(read_u64_guest(&mut engine, BUFFER_VA, 16), 48 * 1024 * 1024);
        assert_eq!(read_u64_guest(&mut engine, BUFFER_VA, 56), 64 * 1024 * 1024);
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn k32_get_process_memory_info_requires_the_full_struct() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_regs(&mut engine, u64::MAX, BUFFER_VA, 8, 0);
        let result = crate::kernel32::handle_k32_get_process_memory_info(
            &mut crate::HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("K32GetProcessMemoryInfo");

        assert_eq!(result.return_value, 0);
        assert_eq!(state.process.last_error, 87, "ERROR_INVALID_PARAMETER");
    }

    #[test]
    fn k32_get_performance_info_reports_one_process_and_a_page_size() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_regs(&mut engine, BUFFER_VA, 104, 0, 0);
        let result = crate::kernel32::handle_k32_get_performance_info(
            &mut crate::HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("K32GetPerformanceInfo");

        assert_eq!(result.return_value, 1);
        assert_eq!(read_u32_guest(&mut engine, BUFFER_VA, 0), 104, "cb");
        assert_eq!(read_u64_guest(&mut engine, BUFFER_VA, 80), 4096, "PageSize");
        assert_eq!(
            read_u32_guest(&mut engine, BUFFER_VA, 96),
            1,
            "one guest process"
        );
        assert!(
            read_u64_guest(&mut engine, BUFFER_VA, 40) < read_u64_guest(&mut engine, BUFFER_VA, 32),
            "available physical memory is below the total"
        );
    }

    #[test]
    fn free_resource_succeeds_with_null() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_regs(&mut engine, 0x1234_5678, 0, 0, 0);
        let result = crate::kernel32::handle_free_resource(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("FreeResource");
        assert_eq!(result.return_value, 0, "NULL is success for FreeResource");
    }

    #[test]
    fn dll_path_derives_from_main_module_dir() {
        // A non-C:\App main module: the synthesized path follows its directory.
        assert_eq!(
            resolve_windows_dll_path("x.dll", r"C:\Program Files\MyApp\main.exe", ""),
            r"C:\Program Files\MyApp\x.dll"
        );
    }

    #[test]
    fn dll_path_keeps_app_dir_when_main_module_is_under_it() {
        // Main module under C:\App: the derived (not literal) dir is C:\App.
        assert_eq!(
            resolve_windows_dll_path("x.dll", r"C:\App\myapp.exe", r"C:\App"),
            r"C:\App\x.dll"
        );
    }

    #[test]
    fn dll_path_falls_back_to_guest_cwd() {
        assert_eq!(
            resolve_windows_dll_path("x.dll", "", r"C:\work"),
            r"C:\work\x.dll"
        );
        // A bare file name has no directory component either.
        assert_eq!(
            resolve_windows_dll_path("x.dll", "main.exe", r"C:\work"),
            r"C:\work\x.dll"
        );
    }

    #[test]
    fn dll_path_last_resort_is_drive_root_not_literal_app() {
        assert_eq!(resolve_windows_dll_path("x.dll", "", ""), r"C:\x.dll");
    }

    #[test]
    fn dll_path_passes_qualified_names_through() {
        assert_eq!(
            resolve_windows_dll_path(r"C:\sys\x.dll", "", ""),
            r"C:\sys\x.dll"
        );
        assert_eq!(
            resolve_windows_dll_path("x.dll", r"C:\App\main.exe", ""),
            r"C:\App\x.dll"
        );
    }

    #[test]
    fn guest_dir_of_splits_windows_paths_host_agnostically() {
        // Delegates to the canonical vfs/path.rs module (crate::vfs::guest_dir_of).
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:\App\main.exe"),
            Some(r"C:\App".to_owned())
        );
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:\Program Files\MyApp\main.exe"),
            Some(r"C:\Program Files\MyApp".to_owned())
        );
        // A bare drive letter maps to the drive root.
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:\main.exe"),
            Some(r"C:\".to_owned())
        );
        assert_eq!(crate::vfs::guest_dir_of("main.exe"), None);
        assert_eq!(crate::vfs::guest_dir_of(""), None);
        // Forward slashes are normalized to backslashes.
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:/App/main.exe"),
            Some(r"C:\App".to_owned())
        );
    }

    /// One `RUNTIME_FUNCTION` as the guest's dynamic table holds it: RVAs off
    /// the base the table was registered with.
    fn push_runtime_function(raw: &mut Vec<u8>, begin: u32, end: u32, unwind: u32) {
        raw.extend_from_slice(&begin.to_le_bytes());
        raw.extend_from_slice(&end.to_le_bytes());
        raw.extend_from_slice(&unwind.to_le_bytes());
    }

    #[test]
    fn k32_rtl_add_function_table_feeds_lookups_and_delete_takes_it_back() {
        const TABLE_VA: u64 = 0x4000;
        const IMAGE_BASE_OUT: u64 = 0x5000;
        const BASE: u64 = 0x1_0000_0000;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        let mut raw = Vec::new();
        push_runtime_function(&mut raw, 0x1000, 0x1100, 0x9000);
        push_runtime_function(&mut raw, 0x1100, 0x1200, 0x9010);
        engine.mem_write(TABLE_VA, &raw).expect("write table");

        write_regs(&mut engine, TABLE_VA, 2, BASE, 0);
        let added = handle_rtl_add_function_table(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlAddFunctionTable");
        assert_eq!(added.return_value, 1, "BOOLEAN TRUE");

        // A PC inside the second entry resolves to that entry.
        write_regs(&mut engine, BASE + 0x1150, IMAGE_BASE_OUT, 0, 0);
        let found = handle_rtl_lookup_function_entry(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlLookupFunctionEntry");
        assert_eq!(found.return_value, TABLE_VA + 12);
        assert_eq!(read_u64_guest(&mut engine, IMAGE_BASE_OUT, 0), BASE);

        // Deleting the table by its pointer removes exactly those functions.
        write_regs(&mut engine, TABLE_VA, 0, 0, 0);
        let deleted = handle_rtl_delete_function_table(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlDeleteFunctionTable");
        assert_eq!(deleted.return_value, 1);
        assert!(!state.kernel.sync.function_tables.contains_key(&BASE));

        write_regs(&mut engine, BASE + 0x1150, IMAGE_BASE_OUT, 0, 0);
        let gone = handle_rtl_lookup_function_entry(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlLookupFunctionEntry after delete");
        assert_eq!(gone.return_value, 0);
    }

    #[test]
    fn k32_rtl_add_function_table_keeps_an_images_own_pdata_on_delete() {
        const TABLE_VA: u64 = 0x4000;
        const BASE: u64 = 0x1_4000_0000;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        // The image's own `.pdata`, seeded the way session init does it.
        state.kernel.sync.install_function_table(
            BASE,
            std::sync::Arc::new(vec![crate::exception::RuntimeFunction {
                begin_address: 0x800,
                end_address: 0x900,
                unwind_data: 0x7000,
            }]),
            BASE + 0x6000,
        );

        let mut raw = Vec::new();
        push_runtime_function(&mut raw, 0x2000, 0x2100, 0x9100);
        engine.mem_write(TABLE_VA, &raw).expect("write table");
        write_regs(&mut engine, TABLE_VA, 1, BASE, 0);
        handle_rtl_add_function_table(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlAddFunctionTable");

        write_regs(&mut engine, TABLE_VA, 0, 0, 0);
        handle_rtl_delete_function_table(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlDeleteFunctionTable");

        let entries = state
            .kernel
            .sync
            .function_tables
            .get(&BASE)
            .expect("the image table survives");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].begin_address, 0x800);
    }

    #[test]
    fn k32_rtl_add_function_table_refuses_a_null_table() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_regs(&mut engine, 0, 4, 0x1_0000_0000, 0);
        let result = handle_rtl_add_function_table(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("RtlAddFunctionTable");
        assert_eq!(result.return_value, 0);
        assert_eq!(state.process.last_error, 87, "ERROR_INVALID_PARAMETER");
        assert!(state.kernel.sync.function_tables.is_empty());
    }

    /// Deterministic stand-in for the runtime's export-VA mapping: dense names
    /// encode, everything else gets a value derived from its name, so a test can
    /// say which thunk should jump where without owning the soft table.
    fn test_export_va(library: &str, name: &str) -> anyhow::Result<u64> {
        if let Some(id) = crate::dispatch_table::resolve_winapi_id(library, name) {
            return Ok(crate::fake_va::encode_export(id));
        }
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in library
            .bytes()
            .chain(b"!".iter().copied())
            .chain(name.bytes())
        {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x1000_0000_01b3);
        }
        Ok(crate::fake_va::FAKE_API_BASE | (hash & !0xF_u64) & 0x3F_FFFF)
    }

    /// Every handle the loader can return for a host-served DLL is the base of a
    /// readable, well-formed PE32+ image.
    ///
    /// This is the Windows contract the first crash broke: VSCodium asked
    /// `GetModuleHandleW` for ntdll, got its handle, read `[handle+0x3c]` for
    /// `e_lfanew` and then `[handle+e_lfanew+0x84]`, and took 0xC0000005 on the
    /// first read because no image was mapped at the handle — 10/10 runs.
    #[test]
    fn builtin_module_images_are_readable_pe_headers() {
        let mut engine = test_engine();
        map_builtin_module_images(&mut engine, test_export_va)
            .expect("map the synthetic module images");

        // Little-endian field readers over the image a guest would walk.
        let u16_at = |page: &[u8], at: usize| u16::from_le_bytes([page[at], page[at + 1]]);
        let u32_at = |page: &[u8], at: usize| {
            u32::from_le_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
        };
        let u64_at = |page: &[u8], at: usize| {
            let mut bytes = [0_u8; 8];
            bytes.copy_from_slice(&page[at..at + 8]);
            u64::from_le_bytes(bytes)
        };

        let mut mapped = std::collections::BTreeSet::new();
        for (handle, name) in builtin_module_images() {
            assert!(
                mapped.insert(handle),
                "{name}: handle {handle:#x} is mapped twice"
            );
            assert_eq!(
                handle % BUILTIN_HANDLE_STRIDE as u64,
                0,
                "{name}: handle is not on the image stride"
            );

            let mut page = vec![0_u8; BUILTIN_IMAGE_SIZE];
            engine
                .mem_read(handle, &mut page)
                .unwrap_or_else(|err| panic!("{name}: {handle:#x} is not readable: {err}"));

            assert_eq!(&page[0..2], b"MZ", "{name}: DOS signature");
            let nt = u32_at(&page, 0x3c) as usize;
            assert_eq!(nt, BUILTIN_NT_HEADERS, "{name}: e_lfanew");
            assert_eq!(&page[nt..nt + 4], b"PE\0\0", "{name}: NT signature");
            assert_eq!(u16_at(&page, nt + 4), 0x8664, "{name}: machine");
            assert_eq!(u16_at(&page, nt + 6), BUILTIN_SECTIONS, "{name}: sections");
            assert_eq!(
                u16_at(&page, nt + 20),
                0xF0,
                "{name}: PE32+ optional header size"
            );

            let opt = nt + 4 + 20;
            assert_eq!(u16_at(&page, opt), 0x020B, "{name}: PE32+ magic");
            assert_eq!(u64_at(&page, opt + 24), handle, "{name}: ImageBase");
            assert_eq!(u32_at(&page, opt + 32), 0x200, "{name}: SectionAlignment");
            assert_eq!(u32_at(&page, opt + 36), 0x200, "{name}: FileAlignment");
            assert_eq!(
                u32_at(&page, opt + 56),
                BUILTIN_IMAGE_SIZE as u32,
                "{name}: SizeOfImage"
            );
            assert_eq!(
                u32_at(&page, opt + 60),
                BUILTIN_IMAGE_HEADERS,
                "{name}: SizeOfHeaders"
            );
            assert_eq!(
                u32_at(&page, opt + 108),
                16,
                "{name}: the header a data-directory walk branches on must be nonzero"
            );
            // The export directory has to be a real one: Chromium's resolver
            // treats a zero RVA as "no exports" and CHECKs the null resolve.
            assert_eq!(
                u32_at(&page, opt + 112),
                BUILTIN_IMAGE_HEADERS,
                "{name}: DataDirectory[0].VirtualAddress"
            );
            assert!(
                u32_at(&page, opt + 116) > 0,
                "{name}: DataDirectory[0].Size"
            );

            // ...and both section rows have to fit inside the mapped image.
            let rdata = opt + 0xF0;
            assert_eq!(
                &page[rdata..rdata + 6],
                b".rdata",
                "{name}: .rdata section name"
            );
            let text = rdata + 40;
            assert_eq!(
                &page[text..text + 5],
                b".text",
                "{name}: .text section name"
            );
            for section in [rdata, text] {
                let section_va = u32_at(&page, section + 12);
                let section_size = u32_at(&page, section + 8);
                assert!(
                    section_va + section_size <= BUILTIN_IMAGE_SIZE as u32,
                    "{name}: a section range leaves the mapped image"
                );
                assert_eq!(
                    section_va % 0x200,
                    0,
                    "{name}: section VA is not SectionAlignment-aligned"
                );
            }
        }

        // The set is the resolver's: every name the tables answer must have an
        // image, or a guest reaches a handle this test never checked.
        for (name, handle) in BUILTIN_FAKE_HANDLES {
            assert_eq!(
                builtin_fake_handle_for_name(name),
                Some(*handle),
                "{name}: resolver disagrees with the table"
            );
            assert!(
                mapped.contains(&builtin_fake_handle_for_name(name).unwrap_or(0)),
                "{name}: resolves to an unmapped handle"
            );
        }
        assert!(
            mapped.contains(&FAKE_NTDLL_MODULE),
            "ntdll.dll is the handle VSCodium walked"
        );
    }

    /// A handle taken twice hides the exports of the later module: Chromium
    /// aborts when `combase.dll` has no `RoInitialize`.
    #[test]
    fn only_versions_and_aliases_of_a_module_share_a_handle() {
        let mut owners: std::collections::HashMap<u64, &str> = std::collections::HashMap::new();
        for (name, handle) in BUILTIN_FAKE_HANDLES {
            let owner = *owners.entry(*handle).or_insert(name);
            assert!(
                name[..4] == owner[..4] || (owner, *name) == ("vulkan-1.dll", "winevulkan.dll"),
                "{name} has the handle of {owner}"
            );
        }
    }

    /// Read an image, then resolve `wanted` from it exactly the way Chromium's
    /// sandbox resolver does: validate the headers, binary-search
    /// `AddressOfNames` with a `strcmp`, index `AddressOfFunctions` through
    /// `AddressOfNameOrdinals`, and refuse an entry that lands inside the export
    /// directory (a forwarded export).
    ///
    /// `None` is "the walk would have failed here", which is the branch that
    /// took VSCodium into `int3`.
    fn walk_export(image: &[u8], wanted: &str) -> Option<(usize, u32, u64)> {
        let u16_at = |at: usize| u16::from_le_bytes([image[at], image[at + 1]]);
        let u32_at = |at: usize| {
            u32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]])
        };
        let u64_at = |at: usize| {
            let mut bytes = [0_u8; 8];
            bytes.copy_from_slice(&image[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        let nt = u32_at(0x3c) as usize;
        if u32_at(nt + 0x84) == 0 {
            // NumberOfRvaAndSizes: the resolver bails before reading any directory.
            return None;
        }
        if u16_at(nt + 0x14) < 0x78 {
            return None;
        }
        let directory = u32_at(nt + 0x88) as usize;
        let directory_size = u32_at(nt + 0x8c) as usize;
        if directory == 0 || directory_size == 0 {
            return None;
        }
        let dir = directory;
        assert!(u32_at(dir + 0x10) >= 1, "ordinals start at 1 on Windows");
        let functions = u32_at(dir + 0x1c) as usize;
        let names = u32_at(dir + 0x20) as usize;
        let ordinals = u32_at(dir + 0x24) as usize;
        let count = u32_at(dir + 0x18) as usize;
        let name_at = |index: usize| -> &[u8] {
            let rva = u32_at(names + index * 4) as usize;
            let end = image[rva..].iter().position(|b| *b == 0).unwrap_or(0) + rva;
            &image[rva..end]
        };
        // The binary search the resolver runs: lower_bound over a byte compare.
        let (mut low, mut high) = (0_usize, count);
        while low < high {
            let middle = low + (high - low) / 2;
            if name_at(middle) < wanted.as_bytes() {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        if low >= count || name_at(low) != wanted.as_bytes() {
            return None;
        }
        // `AddressOfNameOrdinals` holds the 0-based index into
        // `AddressOfFunctions`; `Base` only shifts the *ordinal numbering* the
        // resolver reports, so a guest indexes the array with it directly.
        let index = u16_at(ordinals + low * 2) as usize;
        let target = u32_at(functions + index * 4) as u64;
        if target == 0 {
            return None;
        }
        // A target inside `[directory, directory + size)` is a forwarder string,
        // which this resolver reports as unresolvable.
        if (directory as u64..(directory + directory_size) as u64).contains(&target) {
            return None;
        }
        Some((
            low,
            u32_at(functions + index * 4),
            u64_at(target as usize + 6),
        ))
    }

    /// The export directory of a host-served module answers the walks a Windows
    /// guest performs on it.
    ///
    /// Windows spelling matters: the walk is a `strcmp` binary search, so
    /// `NtOpenThread` only resolves if the image spells it that way. This is the
    /// lookup that took VSCodium into `int3` at `main_exe` +0x138d83f.
    #[test]
    fn builtin_export_directory_resolves_windows_spellings() {
        let mut engine = test_engine();
        map_builtin_module_images(&mut engine, test_export_va)
            .expect("map the synthetic module images");

        let mut image = vec![0_u8; BUILTIN_IMAGE_SIZE];
        engine
            .mem_read(FAKE_NTDLL_MODULE, &mut image)
            .expect("ntdll's synthetic image is readable");

        let ssns = ntdll_syscall_exports();
        for name in crate::ntdll::NTDL_EXPORTS
            .iter()
            .chain(crate::ntdll::NTDLL_UNIMPLEMENTED_EXPORTS.iter())
        {
            let (index, thunk, target) = walk_export(&image, name)
                .unwrap_or_else(|| panic!("ntdll export {name} does not resolve from the image"));
            assert!(
                thunk as usize >= 0x400,
                "{name}: the thunk is not in the image"
            );
            if let Some(ssn) = ssns
                .iter()
                .find(|(export, _)| export == name)
                .map(|(_, ssn)| *ssn)
            {
                // A syscall export is a service stub, not a jump onto the fake
                // VA: `mov r10, rcx; mov eax, ssn`.
                let at = thunk as usize;
                assert_eq!(
                    &image[at..at + 4],
                    &[0x4C, 0x8B, 0xD1, 0xB8],
                    "{name}: the service stub does not start with `mov r10, rcx; mov eax`"
                );
                assert_eq!(
                    u32::from_le_bytes(image[at + 4..at + 8].try_into().unwrap_or([0; 4])),
                    u32::from(ssn),
                    "{name}: the stub carries the wrong SSN"
                );
                continue;
            }
            assert_eq!(
                target,
                test_export_va("ntdll.dll", name).expect("a fake VA"),
                "{name}: the thunk jumps somewhere other than the export's fake VA"
            );
            // Ordinals ascend with the sorted name order, so `Base + index` is a
            // real ordinal and not an arbitrary slot.
            assert_eq!(
                walk_export(&image, name).map(|(found, _, _)| found),
                Some(index),
                "{name}: the walk is not deterministic"
            );
        }
        // The name the guest actually asked for first.
        assert!(walk_export(&image, "NtOpenThread").is_some());

        // A name WIE does not serve stays unresolvable rather than resolving to
        // some other export.
        assert!(walk_export(&image, "NtNotARealExport").is_none());
        // ...and the lower-case spelling is *not* in the table: the image spells
        // Windows' names, and WIE's own lookups are case-insensitive.
        assert!(walk_export(&image, "ntopenthread").is_none());
    }

    /// The thunk bytes are a 16-byte slot: `jmp qword ptr [rip+0]`, the target,
    /// then `int3` padding, so a guest that patches one in place
    /// (`WriteProcessMemory` of a 14-byte stub) overwrites exactly one slot.
    #[test]
    fn builtin_export_thunks_are_six_plus_eight_jumps() {
        let exports = [("AAA", 0x7000_0000_0000_0010_u64)];
        let image = builtin_image_page(0x6100_0000, "test.dll", &exports).expect("the image fits");
        let layout = builtin_export_layout(&exports, "test.dll", BUILTIN_EXPORT_THUNK_SIZE)
            .expect("the layout fits");
        let thunk = layout.thunks as usize;
        assert_eq!(&image[thunk..thunk + 6], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(
            u64::from_le_bytes(image[thunk + 6..thunk + 14].try_into().unwrap_or([0; 8])),
            0x7000_0000_0000_0010
        );
        assert_eq!(&image[thunk + 14..thunk + 16], &[0xCC, 0xCC]);
        // The next slot starts on the stride, not at the end of the jump.
        let two = [("AAA", 1_u64), ("BBB", 2_u64)];
        let layout = builtin_export_layout(&two, "test.dll", BUILTIN_EXPORT_THUNK_SIZE)
            .expect("the layout fits");
        assert_eq!(
            layout.thunks as usize + BUILTIN_EXPORT_THUNK_SIZE,
            builtin_export_layout(&two, "test.dll", BUILTIN_EXPORT_THUNK_SIZE)
                .map(|l| l.thunks as usize)
                .unwrap_or(0)
                + BUILTIN_EXPORT_THUNK_SIZE
        );
        assert_eq!(layout.text_end as usize % 0x200, 0, "`.text` is aligned");
    }

    /// `ntdll`'s `Nt*` exports are service stubs a sandbox resolver recognises.
    ///
    /// The bytes are not a plausible-looking imitation: Chromium's
    /// `sandbox/win/src/service_resolver_64.cc` reads 32 bytes at the child's
    /// export and accepts exactly three shapes, one of which
    /// (`IsServiceWithInt2E`, the Windows 10 1511+ one) is compared field by
    /// field against these very bytes. Emitting anything else is
    /// `SBOX_ERROR_CANNOT_SETUP_INTERCEPTION_THUNK` — the launch failure this
    /// exists to fix — so the comparison is re-implemented here byte for byte.
    #[test]
    fn ntdll_syscall_stubs_are_the_pattern_a_resolver_accepts() {
        let exports = builtin_module_exports(FAKE_NTDLL_MODULE, test_export_va)
            .expect("ntdll's export table builds");
        let image = builtin_image_page(FAKE_NTDLL_MODULE, "ntdll.dll", &exports)
            .expect("ntdll's image fits");
        let ssns = ntdll_syscall_exports();
        assert!(
            ssns.len() >= 20,
            "ntdll publishes tens of Nt* names, got {}",
            ssns.len()
        );

        // `ServiceEntryWithInt2E`'s fields, as Chromium compares them.
        const MOV_R10_RCX_MOV_EAX: [u8; 4] = [0x4C, 0x8B, 0xD1, 0xB8];
        const TEST_BYTE: [u8; 2] = [0xF6, 0x04];
        const PTR: u8 = 0x25;
        const JNE_OVER_SYSCALL: [u8; 2] = [0x75, 0x03];
        const SYSCALL: [u8; 2] = [0x0F, 0x05];
        const RET: u8 = 0xC3;
        const INT_2E: [u8; 2] = [0xCD, 0x2E];

        for (name, ssn) in &ssns {
            let (_, thunk, _) = walk_export(&image, name)
                .unwrap_or_else(|| panic!("{name} does not resolve from the image"));
            let stub = &image[thunk as usize..];
            assert_eq!(
                stub[..4],
                MOV_R10_RCX_MOV_EAX,
                "{name}: `mov r10, rcx; mov eax, imm32`"
            );
            assert_eq!(
                u32::from_le_bytes([stub[4], stub[5], stub[6], stub[7]]),
                u32::from(*ssn),
                "{name}: the stub's SSN"
            );
            assert_eq!(stub[8..10], TEST_BYTE, "{name}: `test byte ptr […], 1`");
            assert_eq!(stub[10], PTR, "{name}: the SIB byte of the absolute test");
            // `[7ffe0308]`, the KUSER_SHARED_DATA byte the runtime must read 0.
            assert_eq!(
                u64::from(u32::from_le_bytes([stub[11], stub[12], stub[13], stub[14]])),
                wie_cpu::guest_layout::KUSER_SHARED_DATA_SYSTEM_CALL,
                "{name}: the test reads KUSER_SHARED_DATA.SystemCall"
            );
            assert_eq!(stub[15], 0x01, "{name}: `…, 1`");
            assert_eq!(stub[16..18], JNE_OVER_SYSCALL, "{name}: `jne` over syscall");
            assert_eq!(stub[18..20], SYSCALL, "{name}: `syscall`");
            assert_eq!(stub[20], RET, "{name}: `ret`");
            assert_eq!(stub[21..23], INT_2E, "{name}: `int 2eh` fallback");
            assert_eq!(stub[23], RET, "{name}: the fallback's `ret`");
            // A resolver copies 32 bytes, so the six past the stub belong to
            // this slot and not to the next export.
            assert_eq!(
                &stub[24..BUILTIN_SERVICE_STUB_SIZE],
                &[0xCC; BUILTIN_SERVICE_STUB_SIZE - 24],
                "{name}: the tail is `int3` padding inside the slot"
            );
        }

        // Every `Nt*` name the image publishes is a stub, and nothing else is:
        // an `Rtl*` export keeps its jump onto the fake VA.
        for (name, _) in &exports {
            let is_stub = ssns.iter().any(|(export, _)| export == name);
            assert_eq!(
                is_stub,
                name.starts_with("Nt"),
                "{name}: only the `Nt*` exports are service stubs"
            );
        }
    }

    /// The SSN of an export is a property of its name, not of a session.
    ///
    /// The image writer and the session's dispatch table are handed the same
    /// rows, and a guest that reads an SSN out of a stub has to land on the
    /// export that stub belongs to — so the list is sorted, unique, dense from
    /// zero, and inside the slot encoding's range.
    #[test]
    fn syscall_ssns_are_dense_unique_and_inside_the_slot_window() {
        let rows = ntdll_syscall_exports();
        assert_eq!(rows, ntdll_syscall_exports(), "the table is deterministic");
        for (index, (name, ssn)) in rows.iter().enumerate() {
            assert_eq!(
                usize::from(*ssn),
                index,
                "{name}: SSNs start at 0 and have no holes"
            );
            assert!(
                *ssn < wie_cpu::syscall::SYSCALL_SLOT_COUNT,
                "{name}: the SSN must fit the slot encoding"
            );
        }
        assert!(
            rows.windows(2)
                .all(|pair| pair[0].0.as_bytes() < pair[1].0.as_bytes()),
            "the list is sorted by name bytes"
        );
        // The exports behind the failures that named this work.
        for name in ["NtMapViewOfSection", "NtOpenThread", "NtDuplicateObject"] {
            assert!(
                rows.iter().any(|(export, _)| *export == name),
                "{name} is a syscall export a sandbox hooks"
            );
        }
        // A non-syscall export has no SSN.
        assert!(!rows.iter().any(|(name, _)| *name == "RtlZeroMemory"));
        assert!(!rows.iter().any(|(name, _)| *name == "longjmp"));
    }

    /// An export table that does not fit the image is refused where the caller
    /// can name the module, never written truncated.
    #[test]
    fn builtin_export_layout_refuses_an_oversized_table() {
        let long: String = "N".repeat(200);
        let mut exports: Vec<(String, u64)> = (0..2000)
            .map(|index: u32| (format!("{long}{index}"), u64::from(index)))
            .collect();
        exports.sort_unstable();
        let refs: Vec<(&str, u64)> = exports
            .iter()
            .map(|(name, va)| (name.as_str(), *va))
            .collect();
        assert!(
            builtin_export_layout(&refs, "big.dll", BUILTIN_EXPORT_THUNK_SIZE).is_none(),
            "an image bigger than the handle stride must be refused"
        );
        assert!(builtin_image_page(0x6100_0000, "big.dll", &refs).is_none());
    }

    /// The export lists the images publish agree with the dispatch tables, and
    /// every handle's image fits.
    ///
    /// A name in the image that dispatch does not answer is a resolve that
    /// cannot be called; a name dispatch answers that the image omits is a walk
    /// that returns null (the `int3` this whole block exists for).
    #[test]
    fn builtin_export_names_agree_with_the_dispatch_tables() {
        for (library, _handle) in BUILTIN_FAKE_HANDLES {
            for name in crate::dispatch_table::builtin_export_names(library) {
                assert!(
                    name.bytes().all(|byte| byte.is_ascii_graphic()),
                    "{library}!{name}: export names are printable ASCII"
                );
                if *library == "ntdll.dll"
                    && crate::ntdll::NTDLL_UNIMPLEMENTED_EXPORTS
                        .iter()
                        .any(|extra| extra.eq_ignore_ascii_case(name))
                {
                    continue;
                }
                assert!(
                    crate::dispatch_table::is_winapi_implemented(library, name),
                    "{library}!{name} is published but dispatch does not answer it"
                );
            }
        }
        // The four modules the browser walks before anything else.
        for library in ["ntdll.dll", "kernel32.dll", "user32.dll", "gdi32.dll"] {
            assert!(
                !crate::dispatch_table::builtin_export_names(library).is_empty(),
                "{library} publishes no exports, so a walk over it fails"
            );
        }
        // Every handle's image fits, or session init would fail on a real guest.
        for (handle, name) in builtin_module_images() {
            let exports =
                builtin_module_exports(handle, test_export_va).expect("the export table builds");
            assert!(
                builtin_export_layout(&exports, name, builtin_thunk_stride(name)).is_some(),
                "{name}: {} exports do not fit the image",
                exports.len()
            );
            assert!(
                exports
                    .windows(2)
                    .all(|pair| pair[0].0.as_bytes() < pair[1].0.as_bytes()),
                "{name}: export names are not strictly ascending, so the guest's binary search misses"
            );
        }
    }

    /// Nothing published as "unimplemented" is dispatchable, and everything
    /// published as implemented is.
    ///
    /// `NTDLL_UNIMPLEMENTED_EXPORTS` exists to turn a guest `int3` into an
    /// `unsupported WinAPI call` stop; a name that dispatch *does* answer belongs
    /// in `NTDL_EXPORTS` instead, where `is_export` reports it.
    #[test]
    fn every_extra_export_is_unimplemented() {
        for name in crate::ntdll::NTDLL_UNIMPLEMENTED_EXPORTS {
            assert!(
                !crate::ntdll::is_export(name),
                "{name} is implemented, so it belongs in NTDL_EXPORTS"
            );
        }
        for name in crate::ntdll::NTDL_EXPORTS {
            assert!(
                crate::ntdll::is_export(name),
                "{name} is published but is_export misses it"
            );
        }
    }
}
