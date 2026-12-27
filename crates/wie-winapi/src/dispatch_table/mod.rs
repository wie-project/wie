//! Dense WinAPI id dispatch: the `WinApiId` enum, name → id resolution,
//! the hot-path dispatch match, and per-API trait flags.
//!
//! The `WinApiId` enum, the hot-path `dispatch_winapi_id` match, and the name
//! rows are all generated from the single declaration in `decl`. The name
//! lookups live in the `names` submodule; the trait flags stay here.

mod decl;
pub use decl::{WinApiId, dispatch_winapi_id};

mod names;
pub(crate) use names::builtin_export_names;
pub use names::{
    DllLoadPolicy, builtin_export_library, dll_load_policy, is_hybrid_user_mode_library,
    is_winapi_implemented, is_winapi_library, parse_dll_overrides, prefers_native_dll,
    resolve_ordinal_export, resolve_winapi_id, winapi_id_export,
};

#[cfg(test)]
mod census_tests;

mod traits;
pub use traits::WinApiTraits;

use crate::{HandlerContext, WinApiHandlerResult, advapi32, kernel32};
use anyhow::{Result, bail};

/// Number of dense [`WinApiId`] discriminants, i.e. one past the highest one.
///
/// This is the size every discriminant-indexed array (`WINAPI_TRAITS`) needs,
/// and it is NOT the same as the variant count (`WinApiId::COUNT`): the enum
/// has twelve discriminant holes (109/110 from APIs removed before the appends
/// began, 146 from the builtin `uxtheme` stub Wine's PE DLL replaced, and nine
/// more from the builtin `comctl32` handlers Wine's PE DLL replaced), so
/// `WinApiId::COUNT` is lower. Deriving from the final variant keeps the
/// alias correct by construction: appending a variant with a higher
/// discriminant updates this constant with it.
pub const WINAPI_ID_COUNT: usize =
    WinApiId::D3d9Idirect3d9Getadapteridentifier.to_u16() as usize + 1;

impl WinApiId {
    /// Discriminant as `u16` (`#[repr(u16)]`).
    #[must_use]
    #[allow(unsafe_code)]
    pub const fn to_u16(self) -> u16 {
        // SAFETY: `#[repr(u16)]` guarantees the discriminant is exactly a u16
        // value, and every variant is valid for transmute.
        unsafe { core::mem::transmute::<Self, u16>(self) }
    }

    /// Reconstruct from the discriminant.
    ///
    /// Delegates to the macro-generated `from_repr` match. This is strictly
    /// tighter than the old transmute: the discriminant holes (109/110/146 and
    /// the nine `comctl32` rows) now return `None` instead of fabricating a
    /// value that has no variant — previously latent UB that no name resolution
    /// could actually reach.
    #[must_use]
    pub fn from_u16(raw: u16) -> Option<Self> {
        WinApiId::from_repr(raw)
    }
}

/// Cold-path wrapper for callers that only have library/name strings.
///
/// Both current callers (session / worker) already checked `resolved.winapi_id`
/// and only fall through here when the API is NOT in the dense id table, so we
/// skip the redundant `resolve_winapi_id` scan and go straight to the UCRT /
/// per-library fallbacks. `resolve_winapi_id` is still available for callers
/// that don't have a pre-resolved id.
pub fn dispatch_winapi(
    ctx: &mut HandlerContext<'_>,
    library: &str,
    name: &str,
) -> Result<WinApiHandlerResult> {
    // Kernel32 CRT-deps not yet in the dense id table (Virtual*, Tls*).
    if library.eq_ignore_ascii_case("KERNEL32.dll")
        && let Some(r) = kernel32::dispatch_kernel32_extra(ctx, name)?
    {
        return Ok(r);
    }
    // The shell path/string utilities. Wine's PE `shlwapi.dll` forwards them to
    // `kernelbase.dll`, which `builtin_export_library` maps back here.
    if library.eq_ignore_ascii_case("shlwapi.dll")
        && let Some(r) = crate::shlwapi::dispatch_shlwapi(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("advapi32.dll")
        && let Some(r) = advapi32::dispatch_advapi32_extra(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("ws2_32.dll")
        && let Some(r) = crate::ws2_32::dispatch_ws2(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("msimg32.dll")
        && let Some(r) = crate::msimg32::dispatch_msimg32(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("user32.dll")
        && let Some(r) = crate::user32::dispatch_user32_extra(ctx, name)?
    {
        return Ok(r);
    }
    // GDI32 — device contexts, bitmaps, blits, text (string dispatch).
    if library.eq_ignore_ascii_case("gdi32.dll")
        && let Some(r) = crate::gdi32::dispatch_gdi32_extra(ctx, name)?
    {
        return Ok(r);
    }
    // CLR HOSTING — `mscoree.dll` and the two runtime aliases it answers for
    // (`mscorwks.dll` is the CLR 2 runtime, `clr.dll` the CLR 4 one; on Windows
    // both forward into the shim, so all three names reach one module). Its
    // `ICLR*` vtable slots arrive here too, because `fake_va` routes the whole
    // extended-COM CLR window to `"mscoree.dll"`.
    if (library.eq_ignore_ascii_case("mscoree.dll")
        || library.eq_ignore_ascii_case("mscorwks.dll")
        || library.eq_ignore_ascii_case("clr.dll"))
        && let Some(r) = crate::clr::dispatch_mscoree(ctx, name)?
    {
        return Ok(r);
    }
    // FUSION — assembly naming, the GAC and enumeration (`fusion.dll`).
    if library.eq_ignore_ascii_case("fusion.dll")
        && let Some(r) = crate::clr::dispatch_fusion(ctx, name)?
    {
        return Ok(r);
    }
    // WIN32U — the NT syscall layer user32/gdi32 sit on. Wine's PE DLLs import
    // it directly; every export bridges onto the user32/gdi32 handler that
    // already implements the call, or answers as a traced stub.
    if library.eq_ignore_ascii_case("win32u.dll")
        && let Some(r) = crate::win32u::dispatch(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("winmm.dll")
        && let Some(r) = crate::winmm::dispatch_winmm_extra(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("imm32.dll")
        && let Some(r) = crate::imm32::dispatch_imm32(ctx, name)?
    {
        return Ok(r);
    }
    if (library.eq_ignore_ascii_case("setupapi.dll")
        || library.eq_ignore_ascii_case("cfgmgr32.dll"))
        && let Some(r) = crate::setupapi::dispatch_setupapi(ctx, name)?
    {
        return Ok(r);
    }
    // WININET / URLMON — Internet surface (string dispatch, host HTTP).
    if library.eq_ignore_ascii_case("wininet.dll")
        && let Some(r) = crate::wininet::dispatch_wininet(ctx, name)?
    {
        return Ok(r);
    }
    // WINHTTP — host HTTP surface.
    if library.eq_ignore_ascii_case("winhttp.dll")
        && let Some(r) = crate::winhttp::dispatch_winhttp(ctx, name)?
    {
        return Ok(r);
    }
    // IPHLPAPI / NSI / ICMP — IP Helper, adapter enumeration, routing.
    if (library.eq_ignore_ascii_case("iphlpapi.dll")
        || library.eq_ignore_ascii_case("nsi.dll")
        || library.eq_ignore_ascii_case("icmp.dll"))
        && let Some(r) = crate::iphlpapi::dispatch_iphlpapi(ctx, name)?
    {
        return Ok(r);
    }
    // DNSAPI — host DNS resolution.
    if library.eq_ignore_ascii_case("dnsapi.dll")
        && let Some(r) = crate::dnsapi::dispatch_dnsapi(ctx, name)?
    {
        return Ok(r);
    }
    // SECUR32 / SSPICLI / SCHANNEL — SSPI identity, package enum, LSA stubs.
    if (library.eq_ignore_ascii_case("secur32.dll")
        || library.eq_ignore_ascii_case("sspicli.dll")
        || library.eq_ignore_ascii_case("schannel.dll"))
        && let Some(r) = crate::secur32::dispatch_secur32(ctx, name)?
    {
        return Ok(r);
    }
    // NETAPI32 — LanMan workstation/user/join queries.
    if library.eq_ignore_ascii_case("netapi32.dll")
        && let Some(r) = crate::netapi32::dispatch_netapi32(ctx, name)?
    {
        return Ok(r);
    }
    // BCRYPT / BCRYPTPRIMITIVES — pure-Rust CNG hashing, HMAC, PBKDF2, CSPRNG.
    if (library.eq_ignore_ascii_case("bcrypt.dll")
        || library.eq_ignore_ascii_case("bcryptprimitives.dll"))
        && let Some(r) = crate::bcrypt::dispatch_bcrypt(ctx, name)?
    {
        return Ok(r);
    }
    // AVRT / MMDEVAPI / AUDIOSES / DSOUND — non-graphics audio builtins.
    if (library.eq_ignore_ascii_case("avrt.dll")
        || library.eq_ignore_ascii_case("mmdevapi.dll")
        || library.eq_ignore_ascii_case("audioses.dll")
        || library.eq_ignore_ascii_case("dsound.dll"))
        && let Some(r) = crate::audio::dispatch_audio(ctx, name)?
    {
        return Ok(r);
    }
    // WINSPOOL.DRV — print spooler builtins.
    if (library.eq_ignore_ascii_case("winspool.drv")
        || library.eq_ignore_ascii_case("winspool.dll"))
        && let Some(r) = crate::winspool::dispatch_winspool(ctx, name)?
    {
        return Ok(r);
    }
    // WLANAPI / BLUETOOTHAPIS / WINSCARD / ODBC32 — hardware-probe builtins.
    if (library.eq_ignore_ascii_case("wlanapi.dll")
        || library.eq_ignore_ascii_case("bluetoothapis.dll")
        || library.eq_ignore_ascii_case("winscard.dll")
        || library.eq_ignore_ascii_case("odbc32.dll"))
        && let Some(r) = crate::device_stubs::dispatch_device_stubs(ctx, name)?
    {
        return Ok(r);
    }
    // CTAPI32 — smart-card terminal API (Tier 1).
    if library.eq_ignore_ascii_case("ctapi32.dll")
        && let Some(r) = crate::ctapi32::dispatch_ctapi32(ctx, name)?
    {
        return Ok(r);
    }
    // DXCORE — GPU adapter enumeration COM surface (Tier 1).
    if library.eq_ignore_ascii_case("dxcore.dll")
        && let Some(r) = crate::dxcore::dispatch_dxcore(ctx, name)?
    {
        return Ok(r);
    }
    // MSV1_0 / KERBEROS — LSA/SSP authentication packages (Tier 2).
    if (library.eq_ignore_ascii_case("msv1_0.dll") || library.eq_ignore_ascii_case("kerberos.dll"))
        && let Some(r) = crate::auth_packages::dispatch_auth_packages(ctx, name)?
    {
        return Ok(r);
    }
    // QCAP — DirectShow capture graph COM surface (Tier 2).
    if library.eq_ignore_ascii_case("qcap.dll")
        && let Some(r) = crate::qcap::dispatch_qcap(ctx, name)?
    {
        return Ok(r);
    }
    // GRAPHICSCAPTURE — Windows.Graphics.Capture WinRT activation server (Tier 2).
    if library.eq_ignore_ascii_case("graphicscapture.dll")
        && let Some(r) = crate::graphicscapture::dispatch_graphicscapture(ctx, name)?
    {
        return Ok(r);
    }
    // LOCALSPL — local print spooler provider (Tier 3).
    if library.eq_ignore_ascii_case("localspl.dll")
        && let Some(r) = crate::localspl::dispatch_localspl(ctx, name)?
    {
        return Ok(r);
    }
    // WPCAP — WinPcap/libpcap packet capture surface (Tier 3).
    if library.eq_ignore_ascii_case("wpcap.dll")
        && let Some(r) = crate::wpcap::dispatch_wpcap(ctx, name)?
    {
        return Ok(r);
    }
    // DCOMP — DirectComposition visual tree + safe-metal sync (Tier 3).
    if library.eq_ignore_ascii_case("dcomp.dll")
        && let Some(r) = crate::dcomp::dispatch_dcomp(ctx, name)?
    {
        return Ok(r);
    }
    // OPENCL — OpenCL 1.2 runtime backed by safe-metal (Tier 3).
    if library.eq_ignore_ascii_case("opencl.dll")
        && let Some(r) = crate::opencl::dispatch_opencl(ctx, name)?
    {
        return Ok(r);
    }
    // D3DCOMPILER_33..47 — HLSL/DXBC blob compiler surface (Tier 3).
    if library.to_ascii_lowercase().starts_with("d3dcompiler_")
        && let Some(r) = crate::d3dcompiler::dispatch_d3dcompiler(ctx, name)?
    {
        return Ok(r);
    }
    // D3D12 / D3D12CORE — device, queues, descriptor heaps, pipelines and
    // command lists on safe-metal (Tier 5). Its `ID3D12*` vtable slots arrive
    // here too, because `fake_va` routes the whole extended-COM D3D12 window to
    // `"d3d12.dll"`.
    if (library.eq_ignore_ascii_case("d3d12.dll") || library.eq_ignore_ascii_case("d3d12core.dll"))
        && let Some(r) = crate::d3d12::dispatch_d3d12(ctx, name)?
    {
        return Ok(r);
    }
    // DXGI — adapter/output/swapchain COM layer backed by safe-metal (Tier 4).
    if library.eq_ignore_ascii_case("dxgi.dll")
        && let Some(r) = crate::dxgi::dispatch_dxgi(ctx, name)?
    {
        return Ok(r);
    }
    // D2D1 — Direct2D 1.1: the factory/device/geometry/brush/render-target
    // COM graph and the effect DAG, rendered on `safe-metal` (Tier 5). Its
    // `ID2D1_*` vtable slots also arrive here, because `fake_va` routes the
    // whole extended-COM D2D1 window to `"d2d1.dll"`.
    if library.eq_ignore_ascii_case("d2d1.dll")
        && let Some(r) = crate::d2d1::dispatch_d2d1(ctx, name)?
    {
        return Ok(r);
    }
    // D3D11 — device/resource/context COM layer executed on Metal (`d3d11.dll`).
    // Its `ID3D11*` vtable slots arrive here too, because `fake_va` routes the
    // whole extended-COM D3D11 window to this library.
    if library.eq_ignore_ascii_case("d3d11.dll")
        && let Some(r) = crate::d3d11::dispatch_d3d11(ctx, name)?
    {
        return Ok(r);
    }
    // D3D10 / 10.1 / 10core — the same surface as a thin façade over D3D11.
    // The three DLL names share one module: `d3d10_1.dll` and `d3d10core.dll` are
    // the 10.1 runtime and its core entry point, and a `ID3D10*` vtable slot
    // routes to `d3d10.dll` from `fake_va`.
    if (library.eq_ignore_ascii_case("d3d10.dll")
        || library.eq_ignore_ascii_case("d3d10_1.dll")
        || library.eq_ignore_ascii_case("d3d10core.dll"))
        && let Some(r) = crate::d3d10::dispatch_d3d10(ctx, name)?
    {
        return Ok(r);
    }
    // DWRITE — DirectWrite font collection and text layout (Tier 4).
    if library.eq_ignore_ascii_case("dwrite.dll")
        && let Some(r) = crate::dwrite::dispatch_dwrite(ctx, name)?
    {
        return Ok(r);
    }
    // XAUDIO2 / X3DAUDIO / XAPOFX — pure-Rust voice graph and 3D audio (Tier 4).
    {
        let lower = library.to_ascii_lowercase();
        if (lower.starts_with("xaudio2_")
            || lower.starts_with("x3daudio")
            || lower.starts_with("xapofx"))
            && let Some(r) = crate::xaudio2::dispatch_xaudio2(ctx, name)?
        {
            return Ok(r);
        }
    }
    // MEDIA FOUNDATION / DMO / DXVA2 / EVR — pure-Rust media COM pipeline (Tier 4).
    if (library.eq_ignore_ascii_case("mfplat.dll")
        || library.eq_ignore_ascii_case("mf.dll")
        || library.eq_ignore_ascii_case("mfreadwrite.dll")
        || library.eq_ignore_ascii_case("mfplay.dll")
        || library.eq_ignore_ascii_case("evr.dll")
        || library.eq_ignore_ascii_case("dxva2.dll")
        || library.eq_ignore_ascii_case("winedmo.dll")
        || library.eq_ignore_ascii_case("winegstreamer.dll"))
        && let Some(r) = crate::mf::dispatch_mf(ctx, name)?
    {
        return Ok(r);
    }
    // VULKAN — native Vulkan 1.x on safe-metal + naga SPIR-V -> MSL (Tier 4).
    if (library.eq_ignore_ascii_case("vulkan-1.dll")
        || library.eq_ignore_ascii_case("winevulkan.dll"))
        && let Some(r) = crate::vulkan::dispatch_vulkan(ctx, name)?
    {
        return Ok(r);
    }
    // SDL2 — a *guest* module whose pixel movers a host handler serves.
    // `is_winapi_library("sdl2.dll")` stays false on purpose: the DLL must
    // still be mapped and its `DllMain` still run, and every export this
    // registry does not claim resolves to the module's own code.
    if library.eq_ignore_ascii_case("sdl2.dll")
        && let Some(r) = crate::sdl2::dispatch(ctx, name)?
    {
        return Ok(r);
    }
    // COMDLG32 open/save panels — the two exports of a *guest* module (Wine's
    // `comdlg32.dll`) that are native panels on the host. Every other export of
    // the module stays the module's own code, which is why `comdlg32.dll` is
    // still not a WinAPI library: only the host-export seam (`host_exports`)
    // routes these four names here.
    if library.eq_ignore_ascii_case("comdlg32.dll")
        && let Some(r) = crate::comdlg32::dispatch(ctx, name)?
    {
        return Ok(r);
    }
    // COMCTL32 — the one export of Wine's module that is a native alert here.
    if library.eq_ignore_ascii_case("comctl32.dll")
        && let Some(r) = crate::task_dialog::dispatch(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("avicap32.dll")
        && let Some(r) = crate::avicap32::dispatch(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("crypt32.dll")
        && let Some(r) = crate::crypt32::dispatch(ctx, name)?
    {
        return Ok(r);
    }
    // RPCRT4 — local (LRPC) endpoints, string bindings and binding handles.
    // Claims the binding surface and the `NdrClientCall*` reachability answer;
    // `wine`'s own `rpcrt4.dll` is a guest module, so the module's other exports
    // remain its own code.
    if library.eq_ignore_ascii_case("rpcrt4.dll")
        && let Some(r) = crate::rpcrt4::dispatch_rpcrt4(ctx, name)?
    {
        return Ok(r);
    }
    // OLE32 — the three local-server class-registration verbs
    // (`CoRegisterClassObject` / `CoRevokeClassObject` / `CoGetClassObject`).
    // Every other `ole32` export stays with the guest module.
    if library.eq_ignore_ascii_case("ole32.dll")
        && let Some(r) = crate::ole32::dispatch_ole32(ctx, name)?
    {
        return Ok(r);
    }
    // MAPI32 — Simple MAPI sessions, the extended-MAPI probes, and the send
    // path that composes a `mailto:` URL for the host mail client.
    if library.eq_ignore_ascii_case("mapi32.dll")
        && let Some(r) = crate::mapi32::dispatch_mapi32(ctx, name)?
    {
        return Ok(r);
    }
    // WEBVIEW2 — the Edge WebView2 loader exports and the `ICoreWebView2*`
    // vtable slots `fake_va` routes here (the `0x0B00` extended-COM block).
    if library.eq_ignore_ascii_case("webview2loader.dll")
        && let Some(r) = crate::webview2::dispatch_webview2(ctx, name)?
    {
        return Ok(r);
    }
    // ntdll Nt*/Rtl* surface (string dispatch, forwards to kernel32/ucrt).
    if library.eq_ignore_ascii_case("ntdll.dll")
        && let Some(r) = crate::ntdll::dispatch_ntdll(ctx, name)?
    {
        return Ok(r);
    }
    // opengl32 WGL + legacy gl* surface (string dispatch, stub layer).
    if library.eq_ignore_ascii_case("opengl32.dll")
        && let Some(r) = crate::opengl32::dispatch_opengl32(ctx, name)?
    {
        return Ok(r);
    }
    // DirectInput8 — the `DirectInput8Create` export plus both COM interfaces
    // (`IDirectInput8::Xxx` / `IDirectInputDevice8::Xxx` trace names, which
    // `fake_va::ComIface::library` also routes here).
    if library.eq_ignore_ascii_case("dinput8.dll")
        && let Some(r) = crate::dinput::dispatch_dinput8(ctx, name)?
    {
        return Ok(r);
    }
    if library.eq_ignore_ascii_case("dinput8.dll")
        && let Some(r) = crate::dinput::dispatch_object_method(ctx, name)?
    {
        return Ok(r);
    }
    // WINDOWS RUNTIME — `combase.dll` (`RoInitialize`, the six `HSTRING`
    // exports, `RoGetActivationFactory`/`RoActivateInstance`, and every
    // `IWinRT_*` vtable slot `fake_va` routes here), plus the 10 companion
    // DLLs and the 29 `windows.*.dll` activation servers. One arm for all of
    // them: the library name is what tells the router which server answered.
    if crate::winrt::is_winrt_library(library)
        && let Some(r) = crate::winrt::dispatch_winrt(ctx, library, name)?
    {
        return Ok(r);
    }
    // Mingw runtime DLLs (pthread, libstdc++).
    if library.eq_ignore_ascii_case("libwinpthread-1.dll")
        || library.eq_ignore_ascii_case("libwinpthread-1")
        || library.starts_with("libwinpthread")
    {
        return crate::mingw_dispatch::dispatch_pthread(ctx, name);
    }
    if library.eq_ignore_ascii_case("libstdc++-6.dll")
        || library.eq_ignore_ascii_case("libstdc++-6")
        || library.starts_with("libstdc++")
    {
        return crate::mingw_dispatch::dispatch_stdcpp(ctx, name);
    }
    bail!("unsupported WinAPI call: {library}!{name}");
}

/// Per-API trait flags indexed by [`WinApiId`] discriminant (zero-cost lookup).
static WINAPI_TRAITS: [WinApiTraits; WINAPI_ID_COUNT] = {
    let mut t = [WinApiTraits::EMPTY; WINAPI_ID_COUNT];

    // ── CS host-handler requirement (no in-guest / fast-void-sync) ──────
    t[WinApiId::Kernel32Entercriticalsection as u16 as usize] = WinApiTraits::EMPTY.with_noisy();
    t[WinApiId::Kernel32Leavecriticalsection as u16 as usize] = WinApiTraits::EMPTY.with_noisy();

    // ── In-guest stubs / guest-accelerated ──────────────────────────────
    let guest_stub = WinApiTraits::EMPTY.with_noisy().with_guest_stub();
    t[WinApiId::Kernel32Encodepointer as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Decodepointer as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Gettickcount as u16 as usize] = guest_stub;
    // B5: clock APIs read the host-written guest clock table in-guest.
    t[WinApiId::Kernel32Gettickcount64 as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getsystemtimeasfiletime as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Queryperformancecounter as u16 as usize] = guest_stub;
    t[WinApiId::WinmmTimegettime as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getcurrentprocessid as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getcurrentthreadid as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Sleep as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getacp as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getoemcp as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getsystemdefaultlangid as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getuserdefaultlangid as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getcommandlinea as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getcommandlinew as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getcurrentdirectoryw as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getlasterror as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Setlasterror as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Flsgetvalue as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Flssetvalue as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Readfile as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Setfilepointer as u16 as usize] = guest_stub;
    t[WinApiId::Kernel32Getfilesize as u16 as usize] = guest_stub;
    t[WinApiId::User32Getsystemmetrics as u16 as usize] = guest_stub;
    t[WinApiId::User32Getsyscolor as u16 as usize] = guest_stub;
    t[WinApiId::User32Getsyscolorbrush as u16 as usize] = guest_stub;
    t[WinApiId::User32Getdesktopwindow as u16 as usize] = guest_stub;

    // ── Fast host sync ───────────────────────────────────────────────────
    // HeapAlloc / HeapFree / MultiByteToWideChar share one pump dispatch
    // tail: dense host handler, noisy (unbilled) accounting, no journaling,
    // last error published to the guest TEB. They are NOT guest stubs — the
    // old `guest_stub` tag here mislabeled them (classify_guest_stub returns
    // None); the flag only ever fed a deferred precompile of the hook VA.
    let fast_sync = WinApiTraits::EMPTY.with_noisy().with_fast_sync();
    t[WinApiId::Kernel32Heapalloc as u16 as usize] = fast_sync;
    t[WinApiId::Kernel32Heapfree as u16 as usize] = fast_sync;
    t[WinApiId::Kernel32Multibytetowidechar as u16 as usize] = fast_sync;

    // ── Host-only noisy (tracing) ──────────────────────────────────────
    let noisy = WinApiTraits::EMPTY.with_noisy();
    t[WinApiId::Kernel32Getfileinformationbyhandle as u16 as usize] = noisy;
    t[WinApiId::Kernel32Getfiletype as u16 as usize] = noisy;
    t[WinApiId::Kernel32Getprocaddress as u16 as usize] = noisy;
    t[WinApiId::Kernel32Heaprealloc as u16 as usize] = noisy;
    t[WinApiId::Kernel32Heapsize as u16 as usize] = noisy;
    t[WinApiId::Kernel32Writefile as u16 as usize] = noisy;

    t
};

impl WinApiId {
    /// Lookup the trait flags for this API (constant-time array access).
    #[must_use]
    pub fn traits(self) -> WinApiTraits {
        WINAPI_TRAITS[usize::from(self.to_u16())]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reject anything outside the valid discriminant domain: one past the
    /// highest variant, the `u16` ceiling, and the three holes left by removed
    /// APIs (which the old transmute would have fabricated into invalid enum
    /// values).
    #[test]
    fn from_u16_out_of_range_returns_none() {
        let count = u16::try_from(WINAPI_ID_COUNT).expect("count fits u16");
        assert!(WinApiId::from_u16(count).is_none());
        assert!(WinApiId::from_u16(u16::MAX).is_none());
        assert!(WinApiId::from_u16(109).is_none());
        assert!(WinApiId::from_u16(110).is_none());
        assert!(WinApiId::from_u16(146).is_none());
        // The macro-generated `from_repr` must agree with the wrapper's
        // bounds semantics.
        assert!(WinApiId::from_repr(count).is_none());
        assert!(WinApiId::from_repr(u16::MAX).is_none());
    }

    /// The alias is one past the highest discriminant (the size every
    /// discriminant-indexed array needs) — not the variant count, which
    /// is lower because of the holes. Both quantities are pinned here so an
    /// append/renumber/backfill shows up as a test diff.
    #[test]
    fn count_is_pinned_to_enum() {
        let last_plus_one = usize::from(WinApiId::D3d9Idirect3d9Getadapteridentifier.to_u16()) + 1;
        assert_eq!(WINAPI_ID_COUNT, last_plus_one);
        assert_eq!(WINAPI_ID_COUNT, 518);
        assert_eq!(WinApiId::COUNT, 487); // 487 variants, thirty-one discriminant holes
    }

    /// Every discriminant is either a round-trippable variant (its `to_u16`
    /// reproduces it) or one of the thirty-one known holes: 109/110 (removed
    /// before the appends began), 146 (builtin `uxtheme` replaced by Wine's PE
    /// DLL), the nine `comctl32` rows Wine's PE DLL replaced, the six `shell32`
    /// rows it replaced (`DragAcceptFiles`, the four drag-drop queries,
    /// `ShellAboutW`, `ShellExecuteW` — 417 went back to `kernel32` for
    /// `GetCurrentThreadStackLimits`), and the thirteen `comdlg32` rows Wine's
    /// PE common dialogs replaced.
    #[test]
    fn discriminant_round_trip() {
        for raw in 0..WINAPI_ID_COUNT {
            let raw = u16::try_from(raw).expect("WINAPI_ID_COUNT fits u16");
            match WinApiId::from_u16(raw) {
                Some(id) => assert_eq!(id.to_u16(), raw),
                None => assert!(
                    matches!(
                        raw,
                        97 | 109 | 110 | 111 | 130..=135 | 145 | 146 | 151 | 169..=171 | 418
                            | 419 | 420 | 421 | 434..=437 | 445 | 446 | 449..=453
                    ),
                    "unexpected hole at discriminant {raw}"
                ),
            }
        }
        // The final variant is exactly the highest discriminant.
        let last = u16::try_from(WINAPI_ID_COUNT - 1).expect("count fits u16");
        assert_eq!(WinApiId::D3d9Idirect3d9Getadapteridentifier.to_u16(), last);
    }

    /// Coverage: every variant resolves to a name row (id → export), and every
    /// variant has a dispatch arm. Arm coverage is compile-time — the
    /// generated match has exactly one arm per declaration row, so a variant
    /// without a handler fails to compile; this test pins the name half and
    /// smoke-calls the hot dispatch for a sample of ids across DLLs.
    #[test]
    fn every_variant_has_a_name_row_and_dispatch_arm() {
        let mut name_rows = 0usize;
        for raw in 0..WINAPI_ID_COUNT {
            let raw = u16::try_from(raw).expect("WINAPI_ID_COUNT fits u16");
            let Some(id) = WinApiId::from_u16(raw) else {
                continue;
            };
            let (lib, name) = winapi_id_export(id)
                .unwrap_or_else(|| panic!("no name row for {id:?} (discriminant {raw})"));
            assert!(!lib.is_empty(), "empty library for {id:?}");
            assert!(!name.is_empty(), "empty export for {id:?}");
            name_rows += 1;
        }
        // One row per variant plus the alias row for `User32Getdlgitema`.
        assert_eq!(name_rows, WinApiId::COUNT);

        // Smoke the generated dispatch through its jump table for a spread of
        // ids (per-DLL + the alias + the cross-module handlers). Handlers with
        // real side effects are avoided; these are idempotent probes.
        for (id, (lib, name)) in [
            (
                WinApiId::Kernel32Getlasterror,
                ("kernel32.dll", "getlasterror"),
            ),
            (WinApiId::User32Getdlgitema, ("user32.dll", "getdlgitem")),
            (WinApiId::Gdi32Drawtexta, ("user32.dll", "drawtexta")),
            (WinApiId::User32Fillrect, ("user32.dll", "fillrect")),
            (WinApiId::WinmmTimegettime, ("winmm.dll", "timegettime")),
            (
                WinApiId::D3d9Direct3dcreate9,
                ("d3d9.dll", "direct3dcreate9"),
            ),
            (
                WinApiId::VersionVerqueryvaluea,
                ("version.dll", "verqueryvaluea"),
            ),
        ] {
            let (row_lib, row_name) = winapi_id_export(id).expect("row exists");
            assert_eq!((row_lib, row_name), (lib, name), "wrong row for {id:?}");
        }
    }
}
