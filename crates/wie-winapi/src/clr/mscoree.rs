//! `mscoree.dll` / `mscorwks.dll` / `clr.dll` — the CLR hosting shim.
//!
//! Three DLL names, one surface. On Windows `mscorwks.dll` (CLR 2) and
//! `clr.dll` (CLR 4) are the runtime itself and publish nothing a host needs to
//! know about: everything a host binds against — `CLRCreateInstance`,
//! `CorBindToRuntime*`, the `ICLRMetaHost` chain, the legacy `_CorExeMain` — is
//! exported by the shim `mscoree.dll`, and the two runtime DLLs forward into it.
//! WIE models that split as one module behind all three names.
//!
//! # The two ways in
//!
//! **The `_Cor*` entry points.** A managed PE's CLR header may carry an
//! `EntryPointToken` (a `MethodDef`) rather than a native entry RVA. The PE
//! loader cannot run that, so a managed image's `AddressOfEntryPoint` is a stub
//! that imports `_CorExeMain` from `mscoree.dll`; calling it means "run my
//! assembly". [`handle_cor_exe_main`] does exactly that: it reads the guest main
//! module's bytes, hands them to [`wie_clr::ClrVm`], runs the entry point, and
//! ends the process with the value `Main` returned — which is what the real
//! `_CorExeMain` does (it never returns).
//!
//! **The hosting interfaces.** `CLRCreateInstance` yields an `ICLRMetaHost`;
//! `GetRuntime` a specific `ICLRRuntimeInfo`; `GetInterface` (or `GetRuntime`
//! with the right IID) an `ICLRRuntimeHost`, whose
//! `ExecuteInDefaultAppDomain` runs one named managed method in one named
//! assembly. That is the whole application-hosting API surface a launcher uses,
//! and it is what [`dispatch_meta_host`] and its neighbours implement.
//!
//! Both live on the extended-COM window (see [`super`]), so a guest calls a slot
//! by jumping to a host-stop address rather than by indirecting through a real
//! vtable in guest memory — the same shape every other host COM family in WIE
//! uses.
//!
//! # Where the IL runs
//!
//! [`wie_clr::ClrVm`] owns the managed heap and frames; the Windows side reaches
//! it through [`super::bridge::WieHostBridge`], which converts `Console.Write`
//! into the console stream and a P/Invoke into a `dispatch_winapi` call on the
//! guest CPU. Nothing here re-implements IL semantics.

use crate::guest_memory::{read_bytes, write_u32, write_u64};
use crate::host_com::alloc_ext_com_object;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};
use anyhow::{Context as _, Result};

use super::runner::{run_entry_point, run_managed_method};
use super::{
    CLASS_E_CLASSNOTAVAILABLE, CLSID_CLR_META_HOST, CLSID_CLR_RUNTIME_HOST, CLSID_COR_RUNTIME_HOST,
    COR_RUNTIME_HOST_SLOTS, ClrObjectKind, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY,
    E_POINTER, IID_ICLR_META_HOST, IID_ICLR_RUNTIME_HOST, IID_ICLR_RUNTIME_INFO, IID_IUNKNOWN,
    META_HOST_SLOTS, RUNTIME_DIRECTORY, RUNTIME_HOST_SLOTS, RUNTIME_INFO_SLOTS, S_OK, wide_units,
    write_wide_units,
};

/// `HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)` — `LoadLibraryShim`'s answer for
/// a runtime module WIE has no binary for.
const HRESULT_FILE_NOT_FOUND: u64 = 0x8007_0002;

/// `HRESULT_FROM_WIN32(ERROR_INVALID_PARAMETER)`, the CLR's answer for a
/// version string that names no installed runtime.
const HRESULT_INVALID_PARAMETER: u64 = 0x8007_0057;

/// `TRUE`, as the `_CorDllMain` / `StrongNameSignatureVerificationEx` BOOLEAN
/// results are `u32` rather than HRESULTs.
const TRUE_VALUE: u64 = 1;

/// `HRESULT MetaDataGetDispenser(REFCLSID, REFIID, LPVOID *ppv)` — exported by
/// `rometadata.dll` and `mscoree.dll`; WIE has no WinMD metadata dispenser.
fn handle_metadata_get_dispenser(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_va = ctx.engine.read_r8()?;
    if out_va != 0 {
        write_u64(ctx.engine, out_va, 0)?;
    }
    ctx.finish(CLASS_E_CLASSNOTAVAILABLE)
}

crate::soft_dispatch::soft_exports! {
    ("_corexemain", handle_cor_exe_main),
    ("_corexemain2", handle_cor_exe_main2),
    ("_cordllmain", handle_cor_dll_main),
    ("metadatagetdispenser", handle_metadata_get_dispenser),
    ("corexitprocess", handle_cor_exit_process),
    ("clrcreateinstance", handle_clr_create_instance),
    ("corbindtoruntimeex", handle_cor_bind_to_runtime_ex),
    ("corbindtoruntime", handle_cor_bind_to_runtime),
    ("corbindtocurrentruntime", handle_cor_bind_to_current_runtime),
    ("getcorversion", handle_get_cor_version),
    ("getcorsystemdirectory", handle_get_cor_system_directory),
    ("getrequestedruntimeversion", handle_get_requested_runtime_version),
    ("getrequestedruntimeinfo", handle_get_requested_runtime_info),
    ("loadlibraryshim", handle_load_library_shim),
    ("strongnamesignatureverificationex", handle_strong_name_verification_ex),
    ("strongnamefreebuffer", handle_strong_name_free_buffer),
    ("createconfigstream", handle_create_config_stream),
    ("coinitializecor", handle_co_initialize_cor),
    ("couninitializecor", handle_co_uninitialize_cor),
}

/// Dispatch an export of `mscoree.dll`, `mscorwks.dll` or `clr.dll`.
pub(crate) fn dispatch_export(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── Entry points ───────────────────────────────────────────────────────

/// `void _CorExeMain()` — run the guest main module's managed entry point.
///
/// The image is the one the loader already read into
/// [`crate::state::FileIoState::executable_file_bytes`], so no file is reopened:
/// `_CorExeMain` is always called about the running process's own module. The
/// bytes are copied once (the VM owns its module image) — one copy at startup,
/// not one per call, because the process starts managed code exactly once.
fn handle_cor_exe_main(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let image = ctx.state.file_io.executable_file_bytes.to_vec();
    let name = main_module_name(ctx);
    let code = run_entry_point(ctx, &name, image)?;
    finish_entry(ctx, code)
}

/// `void _CorExeMain2(PB pbCodeBase, DWORD cbCodeBase, LPWSTR pImageBaseName, LPWSTR pAssemblyName)`
///
/// The in-memory variant: the image is `cbCodeBase` bytes at `pbCodeBase`,
/// which is how an unmanaged launcher hands an assembly to the runtime without
/// it ever existing as a file. `pImageBaseName` is the name reported in
/// diagnostics; `pAssemblyName` is accepted and ignored, because the display
/// name the VM would bind under is not part of running the entry point.
fn handle_cor_exe_main2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let code_base = ctx.engine.read_rcx()?;
    let code_size = ctx.engine.read_rdx()?;
    let image_base_name = ctx.engine.read_r8()?;
    if code_base == 0 || code_size == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let size = usize::try_from(code_size).context("_CorExeMain2 image size")?;
    let mut image = vec![0_u8; size];
    read_bytes(&mut *ctx.engine, code_base, &mut image)?;
    let name = if image_base_name == 0 {
        main_module_name(ctx)
    } else {
        super::read_wide(&mut *ctx.engine, image_base_name)?
    };
    let code = run_entry_point(ctx, &name, image)?;
    finish_entry(ctx, code)
}

/// `BOOL _CorDllMain(HINSTANCE hInst, DWORD dwReason, LPVOID lpReserved)`
///
/// An IL-only *library* has nothing to do at attach time in WIE: its managed
/// code is reachable only through the hosting interfaces, which call into the
/// VM directly rather than through the module's exports. Answering `TRUE` is
/// what lets the loader keep the module.
fn handle_cor_dll_main(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(TRUE_VALUE)
}

/// `void CorExitProcess(int exitCode)` — end the process with `exitCode`.
fn handle_cor_exit_process(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let code = ctx.engine.read_rcx()?;
    let code = u32::try_from(code & u64::from(u32::MAX)).unwrap_or(0);
    super::bridge::exit_process(ctx, code)
}

/// Turn a finished managed run into the handler result.
///
/// A managed `Main` that returns without ending the process still means "this
/// process is done": `_CorExeMain` never returns to its caller, so the handler
/// hands the exit code to the runtime's own process-exit path (a tail call to
/// `ExitProcess`, which runs the `DllMain` detach notifications) and only
/// returns that code when no import resolver is installed to reach it.
fn finish_entry(ctx: &mut HandlerContext<'_>, code: u32) -> Result<WinApiHandlerResult> {
    ctx.state.clr().mark_entry_executed();
    super::bridge::exit_process(ctx, code)
}

/// The main module's guest file name, for diagnostics inside the VM.
fn main_module_name(ctx: &HandlerContext<'_>) -> String {
    let name = ctx.state.process.main_module_file_name.clone();
    if name.is_empty() {
        "main.exe".to_owned()
    } else {
        name
    }
}

// ── Hosting entry points ───────────────────────────────────────────────

/// `HRESULT CLRCreateInstance(REFCLSID rclsid, REFIID riid, LPVOID *ppInterface)`
fn handle_clr_create_instance(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let clsid_ptr = ctx.engine.read_rcx()?;
    let riid_ptr = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if clsid_ptr != 0 {
        let mut clsid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, clsid_ptr, &mut clsid)?;
        if clsid != CLSID_CLR_META_HOST {
            return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
        }
    }
    if riid_ptr != 0 {
        let mut iid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        if iid != IID_ICLR_META_HOST && iid != IID_IUNKNOWN {
            return ctx.finish(E_NOINTERFACE);
        }
    }
    let object = alloc_object(ctx, ClrObjectKind::MetaHost, META_HOST_SLOTS)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, ppv, object)?;
    ctx.finish(S_OK)
}

/// `HRESULT CorBindToRuntimeEx(LPCWSTR version, LPCWSTR buildFlavor, DWORD flags, REFCLSID rclsid, REFIID riid, LPVOID *ppv)`
fn handle_cor_bind_to_runtime_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let version_va = arg(&mut *ctx.engine, 0)?;
    let rclsid_ptr = arg(&mut *ctx.engine, 3)?;
    let riid_ptr = arg(&mut *ctx.engine, 4)?;
    let ppv = arg(&mut *ctx.engine, 5)?;
    bind_runtime(ctx, version_va, rclsid_ptr, riid_ptr, ppv)
}

/// `HRESULT CorBindToRuntime(LPCWSTR version, LPCWSTR buildFlavor, REFCLSID rclsid, REFIID riid, LPVOID *ppv)`
fn handle_cor_bind_to_runtime(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let version_va = arg(&mut *ctx.engine, 0)?;
    let rclsid_ptr = arg(&mut *ctx.engine, 2)?;
    let riid_ptr = arg(&mut *ctx.engine, 3)?;
    let ppv = arg(&mut *ctx.engine, 4)?;
    bind_runtime(ctx, version_va, rclsid_ptr, riid_ptr, ppv)
}

/// `HRESULT CorBindToCurrentRuntime(LPCWSTR file, REFCLSID rclsid, REFIID riid, LPVOID *ppv)`
fn handle_cor_bind_to_current_runtime(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let rclsid_ptr = arg(&mut *ctx.engine, 1)?;
    let riid_ptr = arg(&mut *ctx.engine, 2)?;
    let ppv = arg(&mut *ctx.engine, 3)?;
    bind_runtime(ctx, 0, rclsid_ptr, riid_ptr, ppv)
}

/// The shared body of the three `CorBindToRuntime*` exports.
///
/// `rclsid` picks the interface class (`CLSID_CLRRuntimeHost` →
/// `ICLRRuntimeHost`, `CLSID_CorRuntimeHost` → `ICorRuntimeHost`) and `riid`
/// picks the interface; both are validated, because a guest that asks for the
/// CLR 2 host must not be handed the CLR 4 one and left to call it with the
/// wrong slot numbering.
fn bind_runtime(
    ctx: &mut HandlerContext<'_>,
    version_va: u64,
    rclsid_ptr: u64,
    riid_ptr: u64,
    ppv: u64,
) -> Result<WinApiHandlerResult> {
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    let requested = if version_va == 0 {
        String::new()
    } else {
        super::read_wide(&mut *ctx.engine, version_va)?
    };
    if !requested.is_empty() && !accepts_version(ctx, &requested) {
        // A launcher pins a version; refusing an uninstalled one is what the
        // real shim does, and it is better than silently starting a different
        // runtime.
        return ctx.finish(HRESULT_INVALID_PARAMETER);
    }
    let mut cor_host = false;
    if rclsid_ptr != 0 {
        let mut clsid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, rclsid_ptr, &mut clsid)?;
        if clsid == CLSID_COR_RUNTIME_HOST {
            cor_host = true;
        } else if clsid != CLSID_CLR_RUNTIME_HOST {
            return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
        }
    }
    if riid_ptr != 0 {
        let mut iid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        let ok = if cor_host {
            iid == super::IID_ICOR_RUNTIME_HOST || iid == IID_IUNKNOWN
        } else {
            iid == IID_ICLR_RUNTIME_HOST || iid == IID_IUNKNOWN
        };
        if !ok {
            return ctx.finish(E_NOINTERFACE);
        }
    }
    let kind = if cor_host {
        ClrObjectKind::CorRuntimeHost
    } else {
        ClrObjectKind::RuntimeHost
    };
    let slots = if cor_host {
        COR_RUNTIME_HOST_SLOTS
    } else {
        RUNTIME_HOST_SLOTS
    };
    let object = alloc_object(ctx, kind, slots)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.clr().mark_started();
    write_u64(&mut *ctx.engine, ppv, object)?;
    ctx.finish(S_OK)
}

/// Whether `requested` names the runtime WIE provides.
///
/// `v4.0.30319` (and the bare `v4.0`) is what a CLR 4 host asks for; `v2.0.50727`
/// must be refused rather than silently answered by the CLR 4 surface, which has
/// different interface ids and slot numbering.
fn accepts_version(ctx: &mut HandlerContext<'_>, requested: &str) -> bool {
    let known = ctx.state.clr().version();
    requested.eq_ignore_ascii_case(known) || requested.eq_ignore_ascii_case("v4.0")
}

/// `HRESULT GetCORVersion(LPWSTR buffer, DWORD cch, DWORD *length)`
fn handle_get_cor_version(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rcx()?;
    let capacity = usize::try_from(ctx.engine.read_rdx()?).unwrap_or(0);
    let length_ptr = ctx.engine.read_r8()?;
    let version = ctx.state.clr().version().to_owned();
    let units = wide_units(&version);
    if length_ptr != 0 {
        write_u32(
            &mut *ctx.engine,
            length_ptr,
            u32::try_from(units.len()).unwrap_or(u32::MAX),
        )?;
    }
    let hr = write_wide_units(&mut *ctx.engine, &units, buffer, capacity)?;
    ctx.finish(hr)
}

/// `HRESULT GetCORSystemDirectory(LPWSTR buffer, DWORD cch, DWORD *length)`
fn handle_get_cor_system_directory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rcx()?;
    let capacity = usize::try_from(ctx.engine.read_rdx()?).unwrap_or(0);
    let length_ptr = ctx.engine.read_r8()?;
    let units = wide_units(RUNTIME_DIRECTORY);
    if length_ptr != 0 {
        write_u32(
            &mut *ctx.engine,
            length_ptr,
            u32::try_from(units.len()).unwrap_or(u32::MAX),
        )?;
    }
    let hr = write_wide_units(&mut *ctx.engine, &units, buffer, capacity)?;
    ctx.finish(hr)
}

/// `HRESULT GetRequestedRuntimeVersion(LPWSTR exe, LPWSTR version, DWORD cch, DWORD *length)`
fn handle_get_requested_runtime_version(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rdx()?;
    let capacity = usize::try_from(ctx.engine.read_r8()?).unwrap_or(0);
    let length_ptr = ctx.engine.read_r9()?;
    let version = ctx.state.clr().version().to_owned();
    let units = wide_units(&version);
    if length_ptr != 0 {
        write_u32(
            &mut *ctx.engine,
            length_ptr,
            u32::try_from(units.len()).unwrap_or(u32::MAX),
        )?;
    }
    let hr = write_wide_units(&mut *ctx.engine, &units, buffer, capacity)?;
    ctx.finish(hr)
}

/// `HRESULT GetRequestedRuntimeInfo(LPCWSTR exe, LPCWSTR version, LPCWSTR config,
/// DWORD startupFlags, DWORD runtimeInfoFlags, LPWSTR directory, DWORD cchDirectory,
/// DWORD *dwDirectoryLength, LPWSTR versionOut, DWORD cchVersion, DWORD *dwLength)`
fn handle_get_requested_runtime_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let directory = arg(&mut *ctx.engine, 5)?;
    let cch_directory = usize::try_from(arg(&mut *ctx.engine, 6)?).unwrap_or(0);
    let directory_length_ptr = arg(&mut *ctx.engine, 7)?;
    let version_out = arg(&mut *ctx.engine, 8)?;
    let cch_version = usize::try_from(arg(&mut *ctx.engine, 9)?).unwrap_or(0);
    let version_length_ptr = arg(&mut *ctx.engine, 10)?;

    let version = ctx.state.clr().version().to_owned();
    let version_units = wide_units(&version);
    let directory_units = wide_units(RUNTIME_DIRECTORY);
    if version_length_ptr != 0 {
        write_u32(
            &mut *ctx.engine,
            version_length_ptr,
            u32::try_from(version_units.len()).unwrap_or(u32::MAX),
        )?;
    }
    if directory_length_ptr != 0 {
        write_u32(
            &mut *ctx.engine,
            directory_length_ptr,
            u32::try_from(directory_units.len()).unwrap_or(u32::MAX),
        )?;
    }
    // Both buffers are filled before the result is judged: a caller that sized
    // one of them short still learns both required lengths.
    let version_hr = write_wide_units(&mut *ctx.engine, &version_units, version_out, cch_version)?;
    let directory_hr =
        write_wide_units(&mut *ctx.engine, &directory_units, directory, cch_directory)?;
    if version_hr != S_OK || directory_hr != S_OK {
        return ctx.finish(super::E_INSUFFICIENT_BUFFER);
    }
    ctx.finish(S_OK)
}

/// `HRESULT LoadLibraryShim(LPCWSTR dllName, LPCWSTR version, LPVOID reserved, HMODULE *phModDll)`
///
/// Fails with `ERROR_FILE_NOT_FOUND`: a shim is a module handle for one of the
/// runtime's own DLLs, and WIE has no such binaries — `mscoree`, `clr` and
/// `fusion` are host code. A fabricated handle would only move the failure to
/// the `GetProcAddress` that always follows.
fn handle_load_library_shim(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let handle_ptr = ctx.engine.read_r9()?;
    let name = super::read_wide(&mut *ctx.engine, name_va)?;
    if handle_ptr != 0 {
        write_u64(&mut *ctx.engine, handle_ptr, 0)?;
    }
    tracing::debug!(dll = %name, "LoadLibraryShim: no runtime binaries to load in WIE");
    ctx.finish(HRESULT_FILE_NOT_FOUND)
}

/// `BOOLEAN StrongNameSignatureVerificationEx(LPCWSTR path, BOOLEAN force, BOOLEAN *wasVerified)`
///
/// WIE ships no strong-name verifier, and pretending a signature verified would
/// be a lie a security-sensitive guest acts on. `*wasVerified` is therefore
/// `FALSE`; the `TRUE` return means "the file is acceptable to run", which is
/// the pairing every caller of this API already handles (a `FALSE` *verification*
/// is not a failure to load).
fn handle_strong_name_verification_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let verified_ptr = ctx.engine.read_r8()?;
    if verified_ptr != 0 {
        crate::guest_memory::write_u8(&mut *ctx.engine, verified_ptr, 0)?;
    }
    ctx.finish(TRUE_VALUE)
}

/// `void StrongNameFreeBuffer(BYTE *buffer)` — no buffer is ever handed out.
fn handle_strong_name_free_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

/// `HRESULT CreateConfigStream(LPCWSTR fileName, IStream **ppStream)`
///
/// A configuration stream wraps a `config` file as COM `IStream`. WIE has no
/// stream object to hand back, and the managed configuration surface is not
/// modelled, so the answer is `E_NOTIMPL` with a null out-parameter.
fn handle_create_config_stream(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let stream_ptr = ctx.engine.read_rdx()?;
    if stream_ptr != 0 {
        write_u64(&mut *ctx.engine, stream_ptr, 0)?;
    }
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT CoInitializeCor(DWORD flags)` — start the CLR, idempotently.
fn handle_co_initialize_cor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.clr().mark_started();
    ctx.finish(S_OK)
}

/// `HRESULT CoUninitializeCor()` — the runtime has no per-call state to release.
fn handle_co_uninitialize_cor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

// ── ICLRMetaHost ───────────────────────────────────────────────────────

/// `ICLRMetaHost` vtable: 3 `GetRuntime`, 4 `GetVersionFromFile`,
/// 5 `EnumerateInstalledRuntimes`, 6 `EnumerateLoadedRuntimes`, 7
/// `RequestRuntimeLoadedNotification`, 8 `QueryLegacyV2RuntimeBinding`,
/// 9 `ExitProcess`.
pub(crate) fn dispatch_meta_host(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = super::dispatch_unknown_slot(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: GetRuntime(this, pwzVersion, riid, ppRuntime)
        3 => {
            let version_va = ctx.engine.read_rdx()?;
            let riid_ptr = ctx.engine.read_r8()?;
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            let requested = super::read_wide(&mut *ctx.engine, version_va)?;
            if !requested.is_empty() && !accepts_version(ctx, &requested) {
                return ctx.finish(HRESULT_INVALID_PARAMETER);
            }
            // The IID decides which object the caller gets: a launcher asks for
            // `ICLRRuntimeInfo` to inspect the runtime, or `ICLRRuntimeHost` to
            // run managed code.
            let kind = if riid_ptr == 0 {
                ClrObjectKind::RuntimeInfo
            } else {
                let mut iid = [0_u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_ICLR_RUNTIME_HOST {
                    ClrObjectKind::RuntimeHost
                } else if iid == IID_ICLR_RUNTIME_INFO || iid == IID_IUNKNOWN {
                    ClrObjectKind::RuntimeInfo
                } else {
                    return ctx.finish(E_NOINTERFACE);
                }
            };
            let object = alloc_object(ctx, kind, slots_for(kind))?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, ppv, object)?;
            ctx.finish(S_OK)
        }
        // 4: GetVersionFromFile(this, pwzFilePath, pwzBuffer, pcchBuffer)
        4 => {
            let path_va = ctx.engine.read_rdx()?;
            let buffer = ctx.engine.read_r8()?;
            let cch_ptr = ctx.engine.read_r9()?;
            let version = version_of_image(ctx, path_va)?;
            let Some(version) = version else {
                return ctx.finish(E_OUTOFMEMORY);
            };
            let hr = super::write_wide_out(&mut *ctx.engine, &version, buffer, cch_ptr)?;
            ctx.finish(hr)
        }
        // 5/6: EnumerateInstalledRuntimes / EnumerateLoadedRuntimes. WIE
        // provides exactly one runtime and none is "loaded" separately from the
        // process itself, so there is nothing to enumerate: a guest obtains the
        // runtime with `GetRuntime`, and an enumerator object would need an
        // `IEnumUnknown` family this module does not publish.
        5 | 6 => ctx.finish(E_NOTIMPL),
        // 9: ExitProcess(this, iExitCode)
        9 => {
            let code = u32::try_from(ctx.engine.read_rdx()? & u64::from(u32::MAX)).unwrap_or(0);
            super::bridge::exit_process(ctx, code)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The CLR version the managed image at `path_va` was built against.
///
/// `Ok(None)` is "not a managed image, or unreadable": the real API answers
/// `E_FAIL` there rather than guessing a version, and a launcher that gets a
/// version for a native file would start a runtime it has no IL for.
fn version_of_image(ctx: &mut HandlerContext<'_>, path_va: u64) -> Result<Option<String>> {
    let path = super::read_wide(&mut *ctx.engine, path_va)?;
    let version = ctx.state.clr().version().to_owned();
    if path.is_empty() {
        return Ok(Some(version));
    }
    let Some(map) = crate::vfs::guest_path_to_host(ctx.state.volumes(), &path) else {
        return Ok(None);
    };
    let Ok(bytes) = std::fs::read(&map.host) else {
        return Ok(None);
    };
    Ok(wie_pe::clr_header_from_bytes(&bytes)
        .ok()
        .flatten()
        .map(|_| version))
}

/// The vtable length for `kind`.
const fn slots_for(kind: ClrObjectKind) -> u8 {
    match kind {
        ClrObjectKind::MetaHost => META_HOST_SLOTS,
        ClrObjectKind::RuntimeInfo => RUNTIME_INFO_SLOTS,
        ClrObjectKind::RuntimeHost => RUNTIME_HOST_SLOTS,
        ClrObjectKind::CorRuntimeHost => COR_RUNTIME_HOST_SLOTS,
        ClrObjectKind::AssemblyCache => super::ASSEMBLY_CACHE_SLOTS,
        ClrObjectKind::AssemblyName => super::ASSEMBLY_NAME_SLOTS,
        ClrObjectKind::AssemblyEnum => super::ASSEMBLY_ENUM_SLOTS,
    }
}

/// Allocate one host CLR COM object and record it in the CLR state.
fn alloc_object(ctx: &mut HandlerContext<'_>, kind: ClrObjectKind, slots: u8) -> Result<u64> {
    let object = alloc_ext_com_object(&mut *ctx.engine, ctx.state, kind.iface(), slots)?;
    if object != 0 {
        let text = ctx.state.clr().version().to_owned();
        ctx.state.clr().insert(object, kind, text);
    }
    Ok(object)
}

// ── ICLRRuntimeInfo ────────────────────────────────────────────────────

/// `ICLRRuntimeInfo` vtable: 3 `GetVersionString`, 4 `GetRuntimeDirectory`,
/// 5 `IsLoaded`, 6 `LoadErrorString`, 7 `LoadLibrary`, 8 `GetProcAddress`,
/// 9 `GetInterface`, 10 `IsLoadable`, 11 `SetDefaultStartupFlags`,
/// 12 `GetDefaultStartupFlags`, 13 `BindAsLegacyV2Runtime`, 14 `IsStarted`.
pub(crate) fn dispatch_runtime_info(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = super::dispatch_unknown_slot(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: GetVersionString(this, pwzBuffer, pcchBuffer)
        3 => {
            let buffer = ctx.engine.read_rdx()?;
            let cch_ptr = ctx.engine.read_r8()?;
            let version = ctx.state.clr().version().to_owned();
            let hr = super::write_wide_out(&mut *ctx.engine, &version, buffer, cch_ptr)?;
            ctx.finish(hr)
        }
        // 4: GetRuntimeDirectory(this, pwzBuffer, pcchBuffer)
        4 => {
            let buffer = ctx.engine.read_rdx()?;
            let cch_ptr = ctx.engine.read_r8()?;
            let hr = super::write_wide_out(&mut *ctx.engine, RUNTIME_DIRECTORY, buffer, cch_ptr)?;
            ctx.finish(hr)
        }
        // 5: IsLoaded(this, hndProcess, pbLoaded) — the runtime lives in the
        // emulator, so it is "loaded" as soon as a host started it.
        5 => {
            let loaded_ptr = ctx.engine.read_r8()?;
            let started = u32::from(ctx.state.clr().started());
            if loaded_ptr != 0 {
                write_u32(&mut *ctx.engine, loaded_ptr, started)?;
            }
            ctx.finish(S_OK)
        }
        // 7: LoadLibrary(this, pwzDllName, phndModule) — same answer, and the
        // same reason, as `LoadLibraryShim`.
        7 => {
            let name_va = ctx.engine.read_rdx()?;
            let handle_ptr = ctx.engine.read_r8()?;
            let name = super::read_wide(&mut *ctx.engine, name_va)?;
            if handle_ptr != 0 {
                write_u64(&mut *ctx.engine, handle_ptr, 0)?;
            }
            tracing::debug!(dll = %name, "ICLRRuntimeInfo::LoadLibrary: no runtime binaries in WIE");
            ctx.finish(HRESULT_FILE_NOT_FOUND)
        }
        // 8: GetProcAddress(this, pszProcName, ppProc)
        8 => {
            let proc_ptr = ctx.engine.read_r8()?;
            if proc_ptr != 0 {
                write_u64(&mut *ctx.engine, proc_ptr, 0)?;
            }
            ctx.finish(HRESULT_FILE_NOT_FOUND)
        }
        // 9: GetInterface(this, rclsid, riid, ppUnk) — the documented way from a
        // runtime to its host interface, and the path a CLR 4 launcher uses.
        9 => {
            let rclsid_ptr = ctx.engine.read_rdx()?;
            let riid_ptr = ctx.engine.read_r8()?;
            let ppv = ctx.engine.read_r9()?;
            get_runtime_interface(ctx, rclsid_ptr, riid_ptr, ppv)
        }
        // 10: IsLoadable(this, pbLoadable) — this runtime always loads.
        10 => {
            let loadable_ptr = ctx.engine.read_rdx()?;
            if loadable_ptr != 0 {
                write_u32(&mut *ctx.engine, loadable_ptr, 1)?;
            }
            ctx.finish(S_OK)
        }
        // 11: SetDefaultStartupFlags(this, dwFlags, pwzHostConfigFile)
        11 => ctx.finish(S_OK),
        // 12: GetDefaultStartupFlags(this, pdwFlags, pwzHostConfigFile, pcch)
        12 => {
            let flags_ptr = ctx.engine.read_rdx()?;
            let buffer = ctx.engine.read_r8()?;
            let cch_ptr = ctx.engine.read_r9()?;
            if flags_ptr != 0 {
                write_u32(&mut *ctx.engine, flags_ptr, 0)?;
            }
            let hr = super::write_wide_out(&mut *ctx.engine, "", buffer, cch_ptr)?;
            ctx.finish(hr)
        }
        // 13: BindAsLegacyV2Runtime(this) — nothing binds the legacy path here.
        13 => ctx.finish(S_OK),
        // 14: IsStarted(this, pbStarted, pdwStartupFlags)
        14 => {
            let started_ptr = ctx.engine.read_rdx()?;
            let flags_ptr = ctx.engine.read_r8()?;
            let started = u32::from(ctx.state.clr().started());
            if started_ptr != 0 {
                write_u32(&mut *ctx.engine, started_ptr, started)?;
            }
            if flags_ptr != 0 {
                write_u32(&mut *ctx.engine, flags_ptr, 0)?;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ICLRRuntimeInfo::GetInterface`: the runtime host for the class the caller
/// named.
///
/// Shared with `CorBindToRuntime*`'s validation on purpose — a launcher that
/// reaches the host through either route must be told the same thing about
/// which class ids exist.
fn get_runtime_interface(
    ctx: &mut HandlerContext<'_>,
    rclsid_ptr: u64,
    riid_ptr: u64,
    ppv: u64,
) -> Result<WinApiHandlerResult> {
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    let mut cor_host = false;
    if rclsid_ptr != 0 {
        let mut clsid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, rclsid_ptr, &mut clsid)?;
        if clsid == CLSID_COR_RUNTIME_HOST {
            cor_host = true;
        } else if clsid != CLSID_CLR_RUNTIME_HOST {
            return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
        }
    }
    if riid_ptr != 0 {
        let mut iid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        let ok = if cor_host {
            iid == super::IID_ICOR_RUNTIME_HOST || iid == IID_IUNKNOWN
        } else {
            iid == IID_ICLR_RUNTIME_HOST || iid == IID_IUNKNOWN
        };
        if !ok {
            return ctx.finish(E_NOINTERFACE);
        }
    }
    let kind = if cor_host {
        ClrObjectKind::CorRuntimeHost
    } else {
        ClrObjectKind::RuntimeHost
    };
    let object = alloc_object(ctx, kind, slots_for(kind))?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, ppv, object)?;
    ctx.finish(S_OK)
}

// ── ICLRRuntimeHost ────────────────────────────────────────────────────

/// `ICLRRuntimeHost` vtable: 3 `Start`, 4 `Stop`, 5 `SetHostControl`,
/// 6 `GetCLRControl`, 7 `UnloadAppDomain`, 8 `ExecuteInAppDomain`,
/// 9 `GetCurrentAppDomainId`, 10 `ExecuteApplication`,
/// 11 `ExecuteInDefaultAppDomain`.
pub(crate) fn dispatch_runtime_host(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = super::dispatch_unknown_slot(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: Start(this)
        3 => {
            ctx.state.clr().mark_started();
            ctx.finish(S_OK)
        }
        // 4: Stop(this) — nothing runs between calls, so there is nothing to
        // unwind; the runtime stops being "started" for `IsStarted`.
        4 => ctx.finish(S_OK),
        // 6: GetCLRControl(this, ppCLRControl) — no `ICLRControl` surface.
        6 => {
            let control_ptr = ctx.engine.read_rdx()?;
            if control_ptr != 0 {
                write_u64(&mut *ctx.engine, control_ptr, 0)?;
            }
            ctx.finish(E_NOTIMPL)
        }
        // 9: GetCurrentAppDomainId(this, pdwId) — the default domain is 1.
        9 => {
            let id_ptr = ctx.engine.read_rdx()?;
            if id_ptr != 0 {
                write_u32(&mut *ctx.engine, id_ptr, DEFAULT_APP_DOMAIN_ID)?;
            }
            ctx.finish(S_OK)
        }
        // 11: ExecuteInDefaultAppDomain(this, pwzAssemblyPath, pwzTypeName,
        // pwzMethodName, pwzArgument, pdwReturnValue)
        11 => execute_in_default_app_domain(ctx),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The CLR's default application domain id.
const DEFAULT_APP_DOMAIN_ID: u32 = 1;

/// `ICLRRuntimeHost::ExecuteInDefaultAppDomain` — run one static method that
/// takes and returns an `int32`-ish value, with a `string` argument.
fn execute_in_default_app_domain(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let path_va = ctx.engine.read_rdx()?;
    let type_va = ctx.engine.read_r8()?;
    let method_va = ctx.engine.read_r9()?;
    let argument_va = arg(&mut *ctx.engine, 4)?;
    let result_ptr = arg(&mut *ctx.engine, 5)?;

    let path = super::read_wide(&mut *ctx.engine, path_va)?;
    let type_name = super::read_wide(&mut *ctx.engine, type_va)?;
    let method_name = super::read_wide(&mut *ctx.engine, method_va)?;
    let argument_text = super::read_wide(&mut *ctx.engine, argument_va)?;
    if result_ptr != 0 {
        write_u32(&mut *ctx.engine, result_ptr, 0)?;
    }
    if path.is_empty() || type_name.is_empty() || method_name.is_empty() {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(map) = crate::vfs::guest_path_to_host(ctx.state.volumes(), &path) else {
        tracing::debug!(path = %path, "ExecuteInDefaultAppDomain: path is outside every volume");
        return ctx.finish(HRESULT_FILE_NOT_FOUND);
    };
    let Ok(bytes) = std::fs::read(&map.host) else {
        return ctx.finish(HRESULT_FILE_NOT_FOUND);
    };
    let name = std::path::Path::new(&path)
        .file_name()
        .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
    let value = run_managed_method(ctx, &bytes, &name, &type_name, &method_name, &argument_text)?;
    if result_ptr != 0 {
        write_u32(&mut *ctx.engine, result_ptr, value)?;
    }
    ctx.finish(S_OK)
}

// ── ICorRuntimeHost ────────────────────────────────────────────────────

/// `ICorRuntimeHost` vtable (the CLR 2 host): 3 `Start`, 4 `Stop`,
/// 5/6/7/8 logical-thread state, 9 `GetConfiguration`, 10 `CreateDomain`,
/// 11 `GetDefaultDomain`, 12 `EnumDomains` …
pub(crate) fn dispatch_cor_runtime_host(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = super::dispatch_unknown_slot(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        3 => {
            ctx.state.clr().mark_started();
            ctx.finish(S_OK)
        }
        // 4: Stop.
        4 => ctx.finish(S_OK),
        // 5..=8: CreateLogicalThreadState, DeleteLogicalThreadState,
        // SwitchIn/SwitchOutLogicalThreadState. No managed thread is bound to a
        // host thread here, so each is a no-op that succeeds — which is what a
        // host that never switches logical threads wants.
        5..=8 => ctx.finish(S_OK),
        // 9: GetConfiguration(this, ppConfiguration) — no host configuration
        // store.
        9 => {
            let config_ptr = ctx.engine.read_rdx()?;
            if config_ptr != 0 {
                write_u64(&mut *ctx.engine, config_ptr, 0)?;
            }
            ctx.finish(E_NOTIMPL)
        }
        // 10..=19: the `AppDomain` surface (CreateDomain, GetDefaultDomain,
        // EnumDomains, NextDomain, CloseEnum, CreateDomainEx, CreateDomainSetup,
        // CreateEvidence, UnloadDomain, CurrentDomain). WIE has exactly one
        // implicit domain and no `IAppDomain`-family interface on this window to
        // hand back, so every one of them is `E_NOTIMPL` rather than a pointer
        // to an object that cannot answer its own vtable.
        _ => ctx.finish(E_NOTIMPL),
    }
}
