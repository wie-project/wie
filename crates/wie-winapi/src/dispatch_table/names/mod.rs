//! Name → id resolution table and lookups for the dense WinAPI dispatch.
//!
//! The `(library, name, id)` rows are generated from the single declaration in
//! `super::decl`; this module implements the lookups over that flat row list.
//!
//! The soft (non-dense) export lists are NOT kept here: each dispatch module
//! owns a `pub(crate) const EXPORTS` beside the `dispatch_*` match it describes
//! (ADR-0009), and this module only consumes them — in
//! [`is_winapi_implemented`] and in the `SOFT_EXPORT_CENSUS` table the census
//! drift guard walks.

use super::decl::WINAPI_NAME_ROWS;
use crate::dispatch_table::WinApiId;

/// One `(library, export)` row of the dense name table.
type NameRow = (&'static str, &'static str, WinApiId);

/// Case-insensitive ASCII order, without lowering either side into a `String`.
///
/// ASCII folding preserves byte order, so this is the ordering the sorted name
/// table is built and searched with: the table's keys are already lowercase, and
/// a query in any case compares equal to its lowercase spelling.
fn cmp_fold_ascii(left: &str, right: &str) -> std::cmp::Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}

/// `WINAPI_NAME_ROWS` sorted by `(library, export)` in [`cmp_fold_ascii`] order.
///
/// Built once: the generated rows are immutable, so the sort is a one-time
/// 486-row pass that turns every later lookup into a binary search instead of a
/// 486-step scan over `eq_ignore_ascii_case` pairs.
static NAME_ROWS_SORTED: std::sync::OnceLock<Vec<NameRow>> = std::sync::OnceLock::new();

fn sorted_name_rows() -> &'static [NameRow] {
    NAME_ROWS_SORTED
        .get_or_init(|| {
            let mut rows = WINAPI_NAME_ROWS.to_vec();
            rows.sort_unstable_by(|left, right| {
                cmp_fold_ascii(left.0, right.0).then_with(|| cmp_fold_ascii(left.1, right.1))
            });
            rows
        })
        .as_slice()
}

/// Resolve library/export to id. Case-insensitive, allocation-free.
/// Intended for session setup (once per import) and `GetProcAddress`, not the
/// hot emu loop.
#[must_use]
pub fn resolve_winapi_id(library: &str, name: &str) -> Option<WinApiId> {
    let rows = sorted_name_rows();
    let found = rows
        .binary_search_by(|(lib, export, _id)| {
            cmp_fold_ascii(lib, library).then_with(|| cmp_fold_ascii(export, name))
        })
        .ok()?;
    rows.get(found).map(|&(_lib, _export, id)| id)
}

/// The builtin DLLs whose exports Windows moved into `kernelbase.dll` and the
/// `api-ms-win-*` / `ext-ms-win-*` virtual API sets, in search order.
const KERNELBASE_BUILTINS: &[&str] = &[
    "kernel32.dll",
    "advapi32.dll",
    "version.dll",
    "shlwapi.dll",
    "ntdll.dll",
    // `LoadString` and `CharUpper` and their like.
    "user32.dll",
];

/// Extended search order for `api-ms-win-*` / `ext-ms-win-*` sets that also
/// forward into `user32.dll` (e.g. `api-ms-win-ntuser-*`, `ext-ms-win-ntuser-*`)
/// or `combase.dll` (`api-ms-win-core-winrt-*`, whose `Ro*` and
/// `Windows*String` exports are the WinRT flat API).
const API_SET_BUILTINS: &[&str] = &[
    "kernel32.dll",
    "advapi32.dll",
    "version.dll",
    "shlwapi.dll",
    "ntdll.dll",
    "user32.dll",
    "combase.dll",
];

fn is_host_api_set(lower: &str) -> bool {
    (lower.starts_with("api-ms-win-") || lower.starts_with("ext-ms-win-"))
        && !crate::crt::is_ucrt_library(lower)
        && crate::dll_loader::crt_alias_target(lower).is_none()
}

/// The builtin library that serves `library!name`.
///
/// `kernelbase.dll` and non-guest `api-ms-win-*` / `ext-ms-win-*` sets have no
/// handlers of their own, but modern binaries and Wine's PE DLLs import them
/// directly. Their exports go to the first builtin that implements the name;
/// one that none implements stays on `library`, so the stop names the import
/// the guest asked for. Any other library is returned unchanged.
#[must_use]
pub fn builtin_export_library<'a>(library: &'a str, name: &str) -> &'a str {
    let lower = library.to_ascii_lowercase();
    let candidates: &[&str] = if lower == "kernelbase.dll" || lower == "kernelbase" {
        KERNELBASE_BUILTINS
    } else if is_host_api_set(&lower) || crate::kernel32::is_host_builtin_api_set(&lower) {
        API_SET_BUILTINS
    } else {
        return library;
    };
    candidates
        .iter()
        .copied()
        .find(|builtin| is_winapi_implemented(builtin, name))
        .unwrap_or(library)
}

/// Reverse lookup: dense id → (`library`, `export`) as stored in the name table.
///
/// Names are lowercase (as in the generated rows). Returns the first row for
/// the id (export aliases share the id). Used for trace/profile only.
#[must_use]
pub fn winapi_id_export(id: WinApiId) -> Option<(&'static str, &'static str)> {
    for &(lib, export, row_id) in WINAPI_NAME_ROWS {
        if row_id == id {
            return Some((lib, export));
        }
    }
    None
}

/// Known WinAPI DLL libraries — handled by WIE's dense/soft dispatch, never
/// loaded as guest modules.
///
/// A static import from one of these libraries that is NOT in the dispatch
/// tables is a genuine missing-WinAPI-stub case (soft placeholder +
/// "unsupported API" stop); an import from any other library is a plausible
/// guest DLL (SDL2.dll, libogg-0.dll, …) eligible for static loading.
#[must_use]
pub fn is_winapi_library(library: &str) -> bool {
    let lower = library.to_ascii_lowercase();
    let lower = lower.as_str();
    // Dense dispatch-table DLLs, string-dispatch DLLs, virtual API-set
    // prefixes, and the mingw runtime DLLs. Anything else may exist on disk
    // as a loadable guest module.
    matches!(
        lower,
        "kernel32.dll"
            | "kernelbase.dll"
            | "advapi32.dll"
            | "user32.dll"
            | "gdi32.dll"
            | "win32u.dll"
            | "mscoree.dll"
            | "mscorwks.dll"
            | "clr.dll"
            | "rometadata.dll"
            | "fusion.dll"
            | "winmm.dll"
            | "d3d9.dll"
            | "d3d11.dll"
            | "d3d10.dll"
            | "d3d10_1.dll"
            | "d3d10core.dll"
            | "shlwapi.dll"
            | "version.dll"
            | "ws2_32.dll"
            | "msimg32.dll"
            | "imm32.dll"
            | "setupapi.dll"
            | "cfgmgr32.dll"
            | "wininet.dll"
            | "ntdll.dll"
            | "opengl32.dll"
            | "winhttp.dll"
            | "dinput8.dll"
            | "iphlpapi.dll"
            | "nsi.dll"
            | "icmp.dll"
            | "dnsapi.dll"
            | "icu.dll"
            | "icuuc.dll"
            | "secur32.dll"
            | "sspicli.dll"
            | "schannel.dll"
            | "netapi32.dll"
            | "bcrypt.dll"
            | "bcryptprimitives.dll"
            | "avrt.dll"
            | "mmdevapi.dll"
            | "audioses.dll"
            | "dsound.dll"
            | "winspool.drv"
            | "winspool.dll"
            | "wlanapi.dll"
            | "bluetoothapis.dll"
            | "winscard.dll"
            | "odbc32.dll"
            | "ctapi32.dll"
            | "conpty.dll"
            | "dxcore.dll"
            | "msv1_0.dll"
            | "kerberos.dll"
            | "qcap.dll"
            | "graphicscapture.dll"
            | "localspl.dll"
            | "wpcap.dll"
            | "mapi32.dll"
            | "httpapi.dll"
            | "webview2loader.dll"
            | "embeddedbrowserwebview.dll"
            | "dcomp.dll"
            | "opencl.dll"
            | "dxgi.dll"
            | "dwrite.dll"
            | "d2d1.dll"
            | "mfplat.dll"
            | "mf.dll"
            | "mfreadwrite.dll"
            | "mfplay.dll"
            | "evr.dll"
            | "dxva2.dll"
            | "winedmo.dll"
            | "winegstreamer.dll"
            | "vulkan-1.dll"
            | "winevulkan.dll"
            | "d3d12.dll"
            | "d3d12core.dll"
    ) || lower.starts_with("d3dcompiler_")
        || lower.starts_with("xaudio2_")
        || lower.starts_with("x3daudio")
        || lower.starts_with("xapofx")
        || lower.starts_with("libwinpthread")
        || lower.starts_with("libstdc++")
        || is_host_api_set(lower)
        // An API set that forwards to a host-served builtin
        // (`api-ms-win-core-winrt-l1-1-0.dll` → `combase.dll`) is host-served
        // too, whatever the alias does to the plain API-set test.
        || crate::kernel32::is_host_builtin_api_set(lower)
        // The Windows Runtime stack: `combase.dll`, the 10 companion DLLs and
        // the 29 `windows.*.dll` activation servers are host-served modules
        // with no guest image of their own.
        || crate::winrt::is_winrt_library(lower)
}

/// How WIE resolves a DLL under the hybrid boundary: native PE code inside the
/// VM vs. WIE's built-in host implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DllLoadPolicy {
    /// Use WIE's built-in host implementation only (OS/kernel boundary).
    BuiltinOnly,
    /// Load a real PE DLL from disk if present; fall back to WIE's host
    /// implementation when absent (default for pure user-mode/runtime DLLs).
    NativeThenBuiltin,
    /// Prefer WIE's host implementation; fall back to disk if not handled.
    BuiltinThenNative,
    /// Load a real PE DLL from disk only (app/third-party DLLs).
    NativeOnly,
}

impl DllLoadPolicy {
    /// True when WIE should check disk for a real PE DLL before using a host stub.
    #[must_use]
    pub const fn prefers_native(self) -> bool {
        matches!(self, Self::NativeOnly | Self::NativeThenBuiltin)
    }

    /// True when WIE's built-in host handler is allowed if no PE DLL is on disk.
    #[must_use]
    pub const fn allows_builtin(self) -> bool {
        !matches!(self, Self::NativeOnly)
    }
}

/// Pure user-mode / runtime / mid-tier DLLs that have host fallbacks in WIE
/// today, but can run as real x86-64 PE DLLs inside the VM whenever a binary is
/// provided beside the exe or in `C:\Windows\System32`.
#[must_use]
pub fn is_hybrid_user_mode_library(library: &str) -> bool {
    if crate::crt::is_ucrt_library(library) {
        return true;
    }
    let lower = normalize_override_key(library);
    let lower = lower.as_str();
    matches!(
        lower,
        "version.dll"
            | "msimg32.dll"
            | "hid.dll"
            | "cabinet.dll"
            | "dwmapi.dll"
            | "shcore.dll"
            | "shlwapi.dll"
            | "rpcrt4.dll"
            | "coml2.dll"
            | "combase.dll"
            | "propsys.dll"
            | "setupapi.dll"
    ) || lower.starts_with("libwinpthread")
        // What `combase.dll` is called by programs that name the API set.
        || lower.starts_with("api-ms-win-core-com-")
        || lower.starts_with("libstdc++")
        || lower.starts_with("libgcc_s")
        || lower.starts_with("vcruntime")
        || lower.starts_with("msvcp")
        || lower.starts_with("concrt")
        || lower.starts_with("vcomp")
        // Redistributed with the apps that need it: Microsoft's compiler, when
        // one ships it, takes more HLSL than the host's.
        || lower.starts_with("d3dcompiler_")
}

fn normalize_override_key(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let base = trimmed
        .rsplit_once(['\\', '/'])
        .map_or(trimmed, |(_, name)| name);
    let mut lower = base.to_ascii_lowercase();
    let has_pe_ext = lower.ends_with(".dll")
        || lower.ends_with(".ocx")
        || lower.ends_with(".drv")
        || lower.ends_with(".cpl");
    if lower != "*" && !lower.is_empty() && !has_pe_ext {
        lower.push_str(".dll");
    }
    lower
}

fn parse_policy_value(raw: &str) -> Option<DllLoadPolicy> {
    let mut tokens = raw
        .split(',')
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty());
    let first = tokens.next()?;
    let second = tokens.next();
    match (first.as_str(), second.as_deref()) {
        ("n" | "native", None) => Some(DllLoadPolicy::NativeOnly),
        ("b" | "builtin", None) => Some(DllLoadPolicy::BuiltinOnly),
        ("n" | "native", Some("b" | "builtin")) => Some(DllLoadPolicy::NativeThenBuiltin),
        ("b" | "builtin", Some("n" | "native")) => Some(DllLoadPolicy::BuiltinThenNative),
        _ => None,
    }
}

/// Parse a `WIE_DLL_OVERRIDES` specification (`name=policy;name2=policy2`).
///
/// Policies match Wine's syntax: `native` (`n`), `builtin` (`b`),
/// `native,builtin` (`n,b`), `builtin,native` (`b,n`). `*` sets a fallback
/// default for libraries not named explicitly.
#[must_use]
pub fn parse_dll_overrides(spec: &str) -> Vec<(String, DllLoadPolicy)> {
    let mut out = Vec::new();
    for entry in spec.split(';') {
        let entry = entry.trim();
        let Some((lhs, rhs)) = entry.split_once('=') else {
            continue;
        };
        let Some(policy) = parse_policy_value(rhs) else {
            continue;
        };
        for name in lhs.split(',') {
            let key = normalize_override_key(name);
            if !key.is_empty() {
                out.push((key, policy));
            }
        }
    }
    out
}

fn env_dll_overrides() -> &'static [(String, DllLoadPolicy)] {
    static OVERRIDES: std::sync::OnceLock<Vec<(String, DllLoadPolicy)>> =
        std::sync::OnceLock::new();
    OVERRIDES
        .get_or_init(|| {
            std::env::var("WIE_DLL_OVERRIDES")
                .map(|spec| parse_dll_overrides(&spec))
                .unwrap_or_default()
        })
        .as_slice()
}

/// Effective [`DllLoadPolicy`] for `library`, consulting `WIE_DLL_OVERRIDES`
/// first and then the three-tier hybrid default:
/// - OS-boundary DLLs (`kernel32`, `ntdll`, `user32`, `gdi32`, `ws2_32`, …): `BuiltinOnly`
/// - Pure user-mode/runtime DLLs (`ucrtbase`, `vcruntime`, `propsys`, …): `NativeThenBuiltin`
/// - Application/third-party DLLs: `NativeOnly`
#[must_use]
pub fn dll_load_policy(library: &str) -> DllLoadPolicy {
    dll_load_policy_with_overrides(library, env_dll_overrides())
}

#[must_use]
pub(crate) fn dll_load_policy_with_overrides(
    library: &str,
    overrides: &[(String, DllLoadPolicy)],
) -> DllLoadPolicy {
    let key = normalize_override_key(library);
    let mut wildcard = None;
    for (pattern, policy) in overrides {
        if pattern == &key {
            return *policy;
        }
        if pattern == "*" {
            wildcard = Some(*policy);
        }
    }
    if let Some(policy) = wildcard {
        return policy;
    }
    if is_hybrid_user_mode_library(&key) {
        DllLoadPolicy::NativeThenBuiltin
    } else if is_winapi_library(&key) {
        DllLoadPolicy::BuiltinOnly
    } else {
        DllLoadPolicy::NativeOnly
    }
}

/// True when `library` should try loading a real PE DLL from disk before using
/// WIE's host stubs.
#[must_use]
pub fn prefers_native_dll(library: &str) -> bool {
    dll_load_policy(library).prefers_native()
}

/// The library that serves `library!name`: `library`, but the C runtime for the
/// `memcpy` and other C functions that `ntdll.dll` has too.
#[must_use]
pub fn import_library<'a>(library: &'a str, name: &str) -> &'a str {
    let c_name = name.starts_with(|first: char| first.is_ascii_lowercase() || first == '_');
    if c_name && library.eq_ignore_ascii_case("ntdll.dll") && !is_winapi_implemented(library, name)
    {
        "ucrtbase.dll"
    } else {
        library
    }
}

/// Export name a hosted DLL publishes at `ordinal`, when it publishes ordinals.
///
/// A guest import library may bind an export by ordinal instead of by name
/// (MSVC's `ws2_32.lib` does for the Winsock 1.1 entry points), so the IAT slot
/// arrives as `ORDINAL n`. WIE's dispatch is name-keyed, so the loader asks here
/// before giving up on the slot.
///
/// `None` for every DLL that publishes no ordinal table: falling back to the
/// `ORDINAL n` spelling keeps that failure visible instead of binding some
/// unrelated export.
#[must_use]
pub fn resolve_ordinal_export(library: &str, ordinal: u16) -> Option<&'static str> {
    match library.to_ascii_lowercase().as_str() {
        "ws2_32.dll" => crate::ws2_32::ordinal_export(ordinal),
        "d3d12.dll" if ordinal == 101 => Some("D3D12CreateDevice"),
        "d3d12.dll" if ordinal == 102 => Some("D3D12GetDebugInterface"),
        "d2d1.dll" if ordinal == 1 => Some("D2D1CreateFactory"),
        "mmdevapi.dll" if ordinal == 17 => Some("ActivateAudioInterfaceAsync"),
        "dcomp.dll" if ordinal == 1038 => Some("DCompPrivate1038"),
        "dcomp.dll" if ordinal == 1040 => Some("DCompPrivate1040"),
        "api-ms-win-rtcore-ntuser-private-l1-1-1.dll" if ordinal == 2503 => {
            Some("NtUserPrivate2503")
        }
        "api-ms-win-rtcore-ntuser-private-l1-1-1.dll" if ordinal == 2505 => {
            Some("NtUserPrivate2505")
        }
        "ext-ms-win-ntuser-private-l1-1-1.dll" if ordinal == 2546 => Some("NtUserPrivate2546"),
        "user32.dll" if ordinal == 2557 => Some("NtUserPrivate2557"),
        "winspool.drv" if ordinal == 203 => Some("GetDefaultPrinterW"),
        _ => None,
    }
}

pub fn is_winapi_implemented(library: &str, name: &str) -> bool {
    let library = builtin_export_library(library, name);
    if resolve_winapi_id(library, name).is_some()
        || super::find_free_handler(library, name).is_some()
    {
        return true;
    }
    let n = name.to_ascii_lowercase();
    let n = n.as_str();
    match library.to_ascii_lowercase().as_str() {
        "shlwapi.dll" => crate::shlwapi::EXPORTS.contains(&n),
        "user32.dll" => {
            crate::user32::EXPORTS.contains(&n) || crate::user32::COMPAT_EXPORTS.contains(&n)
        }
        "gdi32.dll" => [
            crate::gdi32::EXPORTS,
            crate::gdi32::SHAPE_EXPORTS,
            crate::gdi32::COMPAT_EXPORTS,
        ]
        .iter()
        .any(|exports| exports.contains(&n)),
        "win32u.dll" => crate::win32u::EXPORTS.contains(&n),
        "mscoree.dll" | "mscorwks.dll" | "clr.dll" | "rometadata.dll" => {
            crate::clr::RUNTIME_EXPORTS.contains(&n)
        }
        "fusion.dll" => crate::clr::FUSION_EXPORTS.contains(&n),
        "winmm.dll" => crate::winmm::EXPORTS.contains(&n),
        "rpcrt4.dll" => crate::rpcrt4::EXPORTS.contains(&n),
        "ole32.dll" => crate::ole32::EXPORTS.contains(&n),
        "advapi32.dll" => {
            crate::advapi32::EXPORTS.contains(&n) || crate::advapi32::COMPAT_EXPORTS.contains(&n)
        }
        "kernel32.dll" => {
            crate::kernel32::EXPORTS.contains(&n)
                || crate::kernel32::EXTRA_EXPORTS.contains(&n)
                || crate::kernel32::COMPAT_EXPORTS.contains(&n)
        }
        "ws2_32.dll" => crate::ws2_32::EXPORTS.contains(&n),
        "msimg32.dll" => crate::msimg32::EXPORTS.contains(&n),
        "imm32.dll" => crate::imm32::EXPORTS.contains(&n),
        "setupapi.dll" | "cfgmgr32.dll" => crate::setupapi::EXPORTS.contains(&n),
        "wininet.dll" => crate::wininet::is_export(n),
        "winhttp.dll" => crate::winhttp::EXPORTS.contains(&n),
        "ntdll.dll" => crate::ntdll::is_export(n),
        "opengl32.dll" => crate::opengl32::is_export(n),
        "dinput8.dll" => crate::dinput::EXPORTS.contains(&n),
        "iphlpapi.dll" | "nsi.dll" | "icmp.dll" => crate::iphlpapi::EXPORTS.contains(&n),
        "dnsapi.dll" => crate::dnsapi::EXPORTS.contains(&n),
        "secur32.dll" | "sspicli.dll" | "schannel.dll" => crate::secur32::EXPORTS.contains(&n),
        "netapi32.dll" => crate::netapi32::EXPORTS.contains(&n),
        "bcrypt.dll" | "bcryptprimitives.dll" => crate::bcrypt::EXPORTS.contains(&n),
        "avrt.dll" | "mmdevapi.dll" | "audioses.dll" | "dsound.dll" => {
            crate::audio::EXPORTS.contains(&n)
        }
        "winspool.drv" | "winspool.dll" => crate::winspool::EXPORTS.contains(&n),
        "wlanapi.dll" | "bluetoothapis.dll" | "winscard.dll" | "odbc32.dll" => {
            crate::device_stubs::EXPORTS.contains(&n)
        }
        "ctapi32.dll" => crate::ctapi32::EXPORTS.contains(&n),
        "conpty.dll" => crate::console::conpty::EXPORTS.contains(&n),
        "dxcore.dll" => crate::dxcore::EXPORTS.contains(&n),
        "msv1_0.dll" | "kerberos.dll" => crate::auth_packages::EXPORTS.contains(&n),
        "qcap.dll" => crate::qcap::EXPORTS.contains(&n),
        "graphicscapture.dll" => crate::graphicscapture::EXPORTS.contains(&n),
        "localspl.dll" => crate::localspl::EXPORTS.contains(&n),
        "mapi32.dll" => crate::mapi32::EXPORTS.contains(&n),
        "httpapi.dll" => crate::httpapi::EXPORTS.contains(&n),
        "icu.dll" | "icuuc.dll" => crate::icu::EXPORTS.contains(&n),
        "webview2loader.dll" => crate::webview2::EXPORTS.contains(&n),
        "embeddedbrowserwebview.dll" => crate::webview2::runtime::EXPORTS.contains(&n),
        "wpcap.dll" => crate::wpcap::EXPORTS.contains(&n),
        "dcomp.dll" => crate::dcomp::EXPORTS.contains(&n),
        "opencl.dll" => crate::opencl::EXPORTS.contains(&n),
        lib if lib.starts_with("d3dcompiler_") => crate::d3dcompiler::EXPORTS.contains(&n),
        "dxgi.dll" => crate::dxgi::EXPORTS.contains(&n),
        "d3d9.dll" => crate::d3d9::EXPORTS.contains(&n),
        "d3d11.dll" => crate::d3d11::EXPORTS.contains(&n),
        "d3d10.dll" | "d3d10_1.dll" | "d3d10core.dll" => crate::d3d10::EXPORTS.contains(&n),
        "dwrite.dll" => crate::dwrite::EXPORTS.contains(&n),
        "d2d1.dll" => crate::d2d1::EXPORTS.contains(&n),
        lib if lib.starts_with("xaudio2_")
            || lib.starts_with("x3daudio")
            || lib.starts_with("xapofx") =>
        {
            crate::xaudio2::EXPORTS.contains(&n)
        }
        "mfplat.dll" | "mf.dll" | "mfreadwrite.dll" | "mfplay.dll" | "evr.dll" | "dxva2.dll"
        | "winedmo.dll" | "winegstreamer.dll" => crate::mf::EXPORTS.contains(&n),
        "vulkan-1.dll" | "winevulkan.dll" => crate::vulkan::EXPORTS.contains(&n),
        "d3d12.dll" => crate::d3d12::EXPORTS.contains(&n),
        "d3d12core.dll" => crate::d3d12::CORE_EXPORTS.contains(&n),
        lib if crate::winrt::is_winrt_library(lib) => crate::winrt::is_export(lib, n),
        _ => false,
    }
}

/// Every export name `library` publishes, in the spelling the tables store.
///
/// A guest that walks a module's `IMAGE_EXPORT_DIRECTORY` compares *bytes*: it
/// binary-searches `AddressOfNames` with a `strcmp`, so the spelling in the
/// image is the only spelling that resolves. This is the list the synthetic
/// image of a host-served module is built from (`kernel32::module`), and it
/// reads the same three sources dispatch does — the dense name rows, the soft
/// census, and the modules whose exports are predicates (`ntdll`, `wininet`,
/// `opengl32`, WinRT).
///
/// `ntdll.dll` also contributes [`crate::ntdll::NTDLL_UNIMPLEMENTED_EXPORTS`]:
/// names Windows exports, WIE does not implement, and a guest resolves anyway.
#[must_use]
pub(crate) fn builtin_export_names(library: &str) -> Vec<&'static str> {
    let lower = library.to_ascii_lowercase();
    let lower = lower.as_str();
    let mut names: Vec<&'static str> = WINAPI_NAME_ROWS
        .iter()
        .filter(|(lib, _export, _id)| *lib == lower)
        .map(|(_lib, export, _id)| *export)
        .collect();
    for (lib, exports) in SOFT_EXPORTS {
        if *lib == lower {
            names.extend_from_slice(exports);
        }
    }
    match lower {
        "ntdll.dll" => {
            names.extend_from_slice(crate::ntdll::NTDL_EXPORTS);
            names.extend_from_slice(crate::ntdll::NTDLL_UNIMPLEMENTED_EXPORTS);
        }
        "wininet.dll" => names.extend(
            crate::wininet::WININET_EXPORTS
                .iter()
                .map(|(name, _)| *name),
        ),
        "opengl32.dll" => {
            names.extend_from_slice(crate::opengl32::OPENGL32_EXPORT_NAMES);
            let new = crate::gl::DISPATCH.iter().map(|(name, _)| *name);
            names.extend(new.filter(|name| !crate::opengl32::is_legacy(name)));
        }
        _ => {}
    }
    if crate::winrt::is_winrt_library(lower) {
        names.extend(crate::winrt::export_names(lower));
    }
    names
}

/// Every soft (string-dispatched) export census, paired with the library it
/// belongs to — the single table the cross-registry drift guard walks.
///
/// One row per `(library, census list)` pair, in the same order as the arms of
/// [`is_winapi_implemented`]. Every list is a module's `EXPORTS` const, so the
/// table cannot drift from the oracle: both read the same constant. The guard
/// in `dispatch_table/census_tests` sweeps each list against the dispatch arms
/// that are supposed to claim it.
pub(crate) const SOFT_EXPORTS: &[(&str, &[&str])] = &[
    ("shlwapi.dll", crate::shlwapi::EXPORTS),
    ("user32.dll", crate::user32::EXPORTS),
    ("user32.dll", crate::user32::COMPAT_EXPORTS),
    ("gdi32.dll", crate::gdi32::EXPORTS),
    ("gdi32.dll", crate::gdi32::SHAPE_EXPORTS),
    ("gdi32.dll", crate::gdi32::COMPAT_EXPORTS),
    ("win32u.dll", crate::win32u::EXPORTS),
    ("mscoree.dll", crate::clr::RUNTIME_EXPORTS),
    ("mscorwks.dll", crate::clr::RUNTIME_EXPORTS),
    ("clr.dll", crate::clr::RUNTIME_EXPORTS),
    ("rometadata.dll", crate::clr::RUNTIME_EXPORTS),
    ("fusion.dll", crate::clr::FUSION_EXPORTS),
    ("d3d9.dll", crate::d3d9::EXPORTS),
    ("d3d11.dll", crate::d3d11::EXPORTS),
    ("d3d10.dll", crate::d3d10::EXPORTS),
    ("d3d10_1.dll", crate::d3d10::EXPORTS),
    ("d3d10core.dll", crate::d3d10::EXPORTS),
    ("winmm.dll", crate::winmm::EXPORTS),
    ("advapi32.dll", crate::advapi32::EXPORTS),
    ("advapi32.dll", crate::advapi32::COMPAT_EXPORTS),
    ("kernel32.dll", crate::kernel32::EXPORTS),
    ("kernel32.dll", crate::kernel32::COMPAT_EXPORTS),
    ("ws2_32.dll", crate::ws2_32::EXPORTS),
    ("msimg32.dll", crate::msimg32::EXPORTS),
    ("imm32.dll", crate::imm32::EXPORTS),
    ("winhttp.dll", crate::winhttp::EXPORTS),
    ("setupapi.dll", crate::setupapi::EXPORTS),
    ("cfgmgr32.dll", crate::setupapi::EXPORTS),
    ("dinput8.dll", crate::dinput::EXPORTS),
    ("iphlpapi.dll", crate::iphlpapi::EXPORTS),
    ("dnsapi.dll", crate::dnsapi::EXPORTS),
    ("secur32.dll", crate::secur32::EXPORTS),
    ("netapi32.dll", crate::netapi32::EXPORTS),
    ("bcrypt.dll", crate::bcrypt::EXPORTS),
    ("avrt.dll", crate::audio::EXPORTS),
    ("winspool.drv", crate::winspool::EXPORTS),
    ("wlanapi.dll", crate::device_stubs::EXPORTS),
    ("ctapi32.dll", crate::ctapi32::EXPORTS),
    ("conpty.dll", crate::console::conpty::EXPORTS),
    ("dxcore.dll", crate::dxcore::EXPORTS),
    ("msv1_0.dll", crate::auth_packages::EXPORTS),
    ("qcap.dll", crate::qcap::EXPORTS),
    ("graphicscapture.dll", crate::graphicscapture::EXPORTS),
    ("localspl.dll", crate::localspl::EXPORTS),
    ("mapi32.dll", crate::mapi32::EXPORTS),
    ("httpapi.dll", crate::httpapi::EXPORTS),
    ("icu.dll", crate::icu::EXPORTS),
    ("icuuc.dll", crate::icu::EXPORTS),
    ("webview2loader.dll", crate::webview2::EXPORTS),
    (
        "embeddedbrowserwebview.dll",
        crate::webview2::runtime::EXPORTS,
    ),
    ("wpcap.dll", crate::wpcap::EXPORTS),
    ("dcomp.dll", crate::dcomp::EXPORTS),
    ("opencl.dll", crate::opencl::EXPORTS),
    ("d3dcompiler_47.dll", crate::d3dcompiler::EXPORTS),
    ("dxgi.dll", crate::dxgi::EXPORTS),
    ("dwrite.dll", crate::dwrite::EXPORTS),
    ("d2d1.dll", crate::d2d1::EXPORTS),
    ("xaudio2_9.dll", crate::xaudio2::EXPORTS),
    ("mfplat.dll", crate::mf::EXPORTS),
    ("vulkan-1.dll", crate::vulkan::EXPORTS),
    ("d3d12.dll", crate::d3d12::EXPORTS),
    ("d3d12core.dll", crate::d3d12::CORE_EXPORTS),
];

/// The soft export censuses, under the name the drift guard walks.
#[cfg(test)]
pub(crate) const SOFT_EXPORT_CENSUS: &[(&str, &[&str])] = SOFT_EXPORTS;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winapi_library_classification_keeps_guest_dlls_out() {
        // Dense table, string dispatch, mingw runtime.
        for lib in [
            "KERNEL32.dll",
            "kernel32.dll",
            "USER32.dll",
            "gdi32.dll",
            "winmm.dll",
            "ws2_32.dll",
            "ntdll.dll",
            "opengl32.dll",
            "version.dll",
            "d3d9.dll",
            "setupapi.dll",
            "cfgmgr32.dll",
            "wininet.dll",
            "winhttp.dll",
            "libwinpthread-1.dll",
            "libstdc++-6.dll",
        ] {
            assert!(is_winapi_library(lib), "{lib} should classify as WinAPI");
        }
        // Guest DLLs are not WinAPI libraries — they are loadable modules.
        for lib in [
            "SDL2.dll",
            "SDL2_mixer.dll",
            "libogg-0.dll",
            "libopus-0.dll",
            "dll_static_import_funcs.dll",
            "my_plugin.dll",
            // The runtimes are Wine's guest DLLs.
            "msvcrt.dll",
            "ucrtbase.dll",
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "LIBOGG-0.DLL",
            // The COM/OLE stack is Wine's guest code (no builtin fallback).
            "ole32.dll",
            "oleaut32.dll",
            // Visual styles are Wine's PE code: WIE keeps no stub for them, so
            // `uxtheme` loads from disk only.
            "uxtheme.dll",
            // The shell, also by the name of its API set.
            "shell32.dll",
            "ext-ms-win-shell32-shellfolders-l1-1-0.dll",
            // URL handling is Wine's `urlmon` PE DLL (`CreateUri`,
            // `CoInternetParseUrl`, `URLDownloadToFile`); there is no host
            // fallback.
            "urlmon.dll",
            // The common controls are Wine's PE code too: `comctl32` loads
            // from disk only, so a guest without it gets no toolbar, status
            // bar or image list rather than a WIE imitation.
            "comctl32.dll",
            // The common dialogs are Wine's PE code as well — `ChooseFont`,
            // `ChooseColor`, `FindText` and `PrintDlg` all run inside the guest
            // now, so `comdlg32` loads from disk only and a guest without it
            // gets no common dialogs rather than WIE's imitation. The open/save
            // panels are the exception: `host_exports` serves those four exports
            // host-side (native macOS panels) out of this same module.
            "comdlg32.dll",
            "Comdlg32.DLL",
        ] {
            assert!(
                !is_winapi_library(lib),
                "{lib} should classify as guest DLL"
            );
        }
    }

    /// Every library that can carry a dispatched export must classify as a
    /// WinAPI library — otherwise pass 1 would treat a genuine WinAPI import
    /// as a loadable guest DLL and pass 2 would search for (and potentially
    /// load) a host file that is not app payload.
    ///
    /// Enforces the coupling between the dispatch surface and
    /// [`is_winapi_library`]: adding a dense row for a new DLL, or a
    /// string-dispatch arm, without classifying the library fails here.
    #[test]
    fn every_dispatched_library_is_winapi_classified() {
        // Dense dispatch rows: every WinApiId's library must classify as WinAPI.
        for raw in 0..crate::dispatch_table::WINAPI_ID_COUNT {
            let raw = u16::try_from(raw).expect("count fits u16");
            let Some(id) = WinApiId::from_u16(raw) else {
                continue;
            };
            let (lib, _name) = winapi_id_export(id).expect("every discriminant has a row");
            assert!(
                is_winapi_library(lib),
                "dense row library {lib} must classify as WinAPI"
            );
        }
        // String-dispatch DLLs without dense rows (dispatch_winapi arms).
        for lib in [
            "ws2_32.dll",
            "msimg32.dll",
            "imm32.dll",
            "setupapi.dll",
            "cfgmgr32.dll",
            "wininet.dll",
            "ntdll.dll",
            "opengl32.dll",
            "winhttp.dll",
        ] {
            assert!(is_winapi_library(lib), "{lib} must classify as WinAPI");
        }
        // The mingw runtime DLLs.
        for lib in ["libwinpthread-1.dll", "libstdc++-6.dll"] {
            assert!(is_winapi_library(lib), "{lib} must classify as WinAPI");
        }
    }

    /// Every `WinApiId` discriminant resolves to exactly one `(library, name)`
    /// row that maps straight back to the same id (the two holes are skipped).
    /// Catches a row added to the wrong DLL, a missing row, or an id mismatch
    /// after an enum append.
    #[test]
    fn every_discriminant_round_trips_through_the_name_table() {
        for raw in 0..crate::dispatch_table::WINAPI_ID_COUNT {
            let raw = u16::try_from(raw).expect("count fits u16");
            let Some(id) = WinApiId::from_u16(raw) else {
                continue;
            };
            let (lib, name) = winapi_id_export(id).unwrap_or_else(|| panic!("no row for {id:?}"));
            assert_eq!(
                resolve_winapi_id(lib, name),
                Some(id),
                "{lib}!{name} must resolve back to {id:?}"
            );
        }
    }

    /// The cached sorted table is the generated row list in strictly ascending
    /// key order — same row count, no two rows sharing a `(library, export)`
    /// key. A collision would make the binary search return an arbitrary one of
    /// the colliding rows, which per-discriminant resolution could not detect.
    #[test]
    fn the_sorted_name_table_is_the_generated_rows_with_unique_keys() {
        let rows = sorted_name_rows();
        assert_eq!(rows.len(), WINAPI_NAME_ROWS.len());
        assert!(
            rows.windows(2)
                .all(|pair| cmp_fold_ascii(pair[0].0, pair[1].0)
                    .then_with(|| cmp_fold_ascii(pair[0].1, pair[1].1))
                    .is_lt()),
            "sorted name rows must have strictly ascending (library, export) keys"
        );
    }

    /// Resolution is ASCII-case-insensitive in the library and the export, and a
    /// miss is any pair the table does not carry — including a real export
    /// looked up under the wrong library.
    #[test]
    fn resolve_winapi_id_matches_any_case_and_misses_cleanly() {
        for (lib, name) in [
            ("kernel32.dll", "getversionexa"),
            ("KERNEL32.DLL", "getversionexa"),
            ("kernel32.dll", "GetVersionExA"),
            ("Kernel32.Dll", "GETVERSIONEXA"),
        ] {
            assert_eq!(
                resolve_winapi_id(lib, name),
                Some(WinApiId::Kernel32Getversionexa),
                "{lib}!{name} must resolve case-insensitively"
            );
        }
        // The bare `getdlgitem` alias resolves through the same search.
        assert_eq!(
            resolve_winapi_id("USER32.DLL", "GetDlgItem"),
            Some(WinApiId::User32Getdlgitema)
        );
        // Misses: an unknown export, a real export under the wrong library, and
        // the empty strings (which sort before every row).
        assert_eq!(resolve_winapi_id("user32.dll", "NoSuchExport"), None);
        assert_eq!(resolve_winapi_id("kernel32.dll", "getdlgitem"), None);
        assert_eq!(resolve_winapi_id("", ""), None);
        assert_eq!(resolve_winapi_id("kernel32.dll", ""), None);
        assert_eq!(resolve_winapi_id("", "getversionexa"), None);
    }

    /// Pins the exact pre-split correspondence: each discriminant's row is the
    /// one it had before the split. Expected values derive from the variant
    /// identifier (lowercased suffix after the DLL prefix, `::` before D3D9
    /// interface methods) plus the historical exceptions, so any rename,
    /// retarget, or move of a row fails here.
    #[test]
    fn name_rows_pin_the_original_dense_order() {
        for raw in 0..crate::dispatch_table::WINAPI_ID_COUNT {
            let raw = u16::try_from(raw).expect("count fits u16");
            let Some(id) = WinApiId::from_u16(raw) else {
                continue;
            };
            let (lib, name) = winapi_id_export(id).expect("every discriminant has a row");
            let (exp_lib, exp_name) = expected_export(id);
            assert_eq!(
                (lib, name),
                (exp_lib.as_str(), exp_name.as_str()),
                "row for {id:?} drifted from the original table"
            );
        }
        // The bare `GetDlgItem` alias shares the ANSI id and must still resolve.
        assert_eq!(
            resolve_winapi_id("user32.dll", "getdlgitema"),
            Some(WinApiId::User32Getdlgitema)
        );
    }

    /// Expected `(library, name)` for a variant, derived from its identifier.
    fn expected_export(id: WinApiId) -> (String, String) {
        // Historical exceptions: the stored row deviates from the identifier.
        let exception = match id {
            WinApiId::Kernel32Removefirectoryw => Some(("kernel32.dll", "removedirectoryw")),
            WinApiId::Kernel32Removefirectorya => Some(("kernel32.dll", "removedirectorya")),
            WinApiId::User32Validateirect => Some(("user32.dll", "validaterect")),
            WinApiId::Gdi32Drawtexta => Some(("user32.dll", "drawtexta")),
            WinApiId::Gdi32Drawtextw => Some(("user32.dll", "drawtextw")),
            WinApiId::User32Getdlgitema => Some(("user32.dll", "getdlgitem")),
            _ => None,
        };
        if let Some((lib, name)) = exception {
            return (lib.to_owned(), name.to_owned());
        }
        // General rule: strip the DLL prefix, lowercase the suffix, and insert
        // `::` at the camel-case boundary of a D3D9 interface method.
        const DLL_PREFIXES: &[&str] = &[
            "Kernel32", "User32", "Gdi32", "Advapi32", "Comctl32", "Shell32", "Uxtheme", "Winmm",
            "D3d9", "Version",
        ];
        let debug = format!("{id:?}");
        let (prefix, suffix) = DLL_PREFIXES
            .iter()
            .find_map(|p| debug.strip_prefix(p).map(|rest| (*p, rest)))
            .expect("variant starts with a known DLL prefix");
        let library = format!("{}.dll", prefix.to_ascii_lowercase());
        let bytes = suffix.as_bytes();
        let split = (0..bytes.len().saturating_sub(1)).rev().find(|&i| {
            let lower_or_digit = bytes[i].is_ascii_lowercase() || bytes[i].is_ascii_digit();
            lower_or_digit && bytes[i + 1].is_ascii_uppercase()
        });
        let name = match split {
            Some(i) => format!(
                "{}::{}",
                suffix[..=i].to_ascii_lowercase(),
                suffix[i + 1..].to_ascii_lowercase()
            ),
            None => suffix.to_ascii_lowercase(),
        };
        (library, name)
    }

    #[test]
    fn kernelbase_exports_resolve_to_the_builtin_that_serves_them() {
        assert_eq!(
            builtin_export_library("KERNELBASE.dll", "GetModuleHandleW"),
            "kernel32.dll"
        );
        assert_eq!(
            builtin_export_library("kernelbase.dll", "RegOpenKeyExW"),
            "advapi32.dll"
        );
        assert_eq!(
            builtin_export_library("kernelbase.dll", "GetFileVersionInfoW"),
            "version.dll"
        );
        assert_eq!(
            builtin_export_library("kernelbase.dll", "NoSuchExport"),
            "kernelbase.dll"
        );
        assert_eq!(
            builtin_export_library("user32.dll", "GetModuleHandleW"),
            "user32.dll"
        );
        assert!(is_winapi_implemented("kernelbase.dll", "GetModuleHandleW"));
        assert!(!is_winapi_implemented("kernelbase.dll", "NoSuchExport"));
        assert_eq!(
            dll_load_policy_with_overrides("kernelbase.dll", &[]),
            DllLoadPolicy::BuiltinOnly
        );
    }

    #[test]
    fn hybrid_boundary_default_tiers() {
        // Tier 1: OS-boundary DLLs stay host-pinned by default.
        for lib in [
            "kernel32.dll",
            "ntdll.dll",
            "user32.dll",
            "gdi32.dll",
            "ws2_32.dll",
            "opengl32.dll",
            "api-ms-win-core-synch-l1-2-0.dll",
        ] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::BuiltinOnly,
                "{lib} must default to BuiltinOnly"
            );
        }
        // Tier 2: pure user-mode/runtime DLLs prefer native PE when present,
        // falling back to WIE's host implementation otherwise.
        for lib in [
            "ucrtbase.dll",
            "msvcrt.dll",
            "vcruntime140.dll",
            "msvcp140.dll",
            "libstdc++-6.dll",
            "libwinpthread-1.dll",
        ] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::NativeThenBuiltin,
                "{lib} must default to NativeThenBuiltin"
            );
        }
        // Tier 3: application / third-party DLLs load native only. The COM/OLE
        // stack joined this tier once Wine's `ole32`/`oleaut32` PE DLLs
        // replaced WIE's builtin stubs, `uxtheme` with Wine's 11.0 build of it,
        // and `comctl32` with Wine's common controls — there is no host
        // fallback for any of them any more.
        for lib in [
            "SDL2.dll",
            "zlib1.dll",
            "ole32.dll",
            "oleaut32.dll",
            "OLE32.DLL",
            "uxtheme.dll",
            "urlmon.dll",
            "comctl32.dll",
            "comdlg32.dll",
            // The debug helpers are Wine's PE code as well: `dbghelp` reads the
            // PEB, the loader data and the module list of a live target, and
            // `imagehlp` is its sibling PE export set.
            "dbghelp.dll",
            "imagehlp.dll",
            // `crypt32` is Wine's PE code too; its CryptoAPI CSP entry points
            // forward to `advapi32`, which is where WIE serves them.
            "crypt32.dll",
        ] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::NativeOnly,
                "{lib} must default to NativeOnly"
            );
        }
    }

    /// The MSVC C++17/20 runtime split, the Concurrency Runtime and the OpenMP
    /// runtime are Wine PE DLLs, not OS-boundary DLLs: each prefers the guest
    /// copy and falls back to WIE's host exports.
    #[test]
    fn msvc_cxx_and_concurrency_runtime_dlls_are_hybrid() {
        for lib in [
            "concrt140.dll",
            "msvcp140_1.dll",
            "msvcp140_2.dll",
            "msvcp140_atomic_wait.dll",
            "msvcp140_codecvt_ids.dll",
            "vcomp140.dll",
            "VCOMP140.DLL",
        ] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::NativeThenBuiltin,
                "{lib} must default to NativeThenBuiltin"
            );
        }
    }

    #[test]
    fn tier_two_leaf_dlls_are_hybrid() {
        // Pure user-mode leaf DLLs: Wine's PE builds run inside the VM, and
        // WIE's host exports cover the ones a program reaches without a guest
        // copy present.
        for lib in [
            "msimg32.dll",
            "hid.dll",
            "cabinet.dll",
            "version.dll",
            "dwmapi.dll",
            "setupapi.dll",
            "SETUPAPI.DLL",
        ] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::NativeThenBuiltin,
                "{lib} must default to NativeThenBuiltin"
            );
        }
        for lib in [
            "bcrypt.dll",
            "bcryptprimitives.dll",
            "iphlpapi.dll",
            "dnsapi.dll",
            "secur32.dll",
            "netapi32.dll",
            "winspool.drv",
            "mmdevapi.dll",
            "dsound.dll",
        ] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::BuiltinOnly,
                "{lib} must default to BuiltinOnly"
            );
        }
    }

    /// The shell utility layer (`shcore`, `shlwapi`) is user-mode code, not an
    /// OS boundary: Wine's PE builds run inside the VM and WIE has no host
    /// exports for them, so a missing guest copy is a load failure rather than
    /// a silent fallback.
    #[test]
    fn shell_utility_dlls_are_hybrid() {
        for lib in ["shcore.dll", "shlwapi.dll", "SHLWAPI.DLL"] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::NativeThenBuiltin,
                "{lib} must default to NativeThenBuiltin"
            );
        }
    }

    /// The COM/OLE foundation below `ole32`/`oleaut32` (`rpcrt4`, `coml2`,
    /// `combase`, `propsys`) is user-mode code: Wine's PE builds run inside the
    /// VM, and WIE has no host exports for them, so a missing guest copy is a
    /// load failure rather than a silent fallback.
    #[test]
    fn com_ole_foundation_stack_is_hybrid() {
        for lib in [
            "rpcrt4.dll",
            "coml2.dll",
            "combase.dll",
            "propsys.dll",
            "COMBase.DLL",
            "api-ms-win-core-com-l1-1-0.dll",
            "PROPSYS.DLL",
        ] {
            assert_eq!(
                dll_load_policy_with_overrides(lib, &[]),
                DllLoadPolicy::NativeThenBuiltin,
                "{lib} must default to NativeThenBuiltin"
            );
        }
    }

    #[test]
    fn dll_overrides_parse_and_precedence() {
        let overrides = parse_dll_overrides(
            "ucrtbase=builtin; comctl32,ole32=n; kernel32.dll=b,n; *=native,builtin",
        );
        assert_eq!(
            dll_load_policy_with_overrides("UCRTBASE.DLL", &overrides),
            DllLoadPolicy::BuiltinOnly
        );
        assert_eq!(
            dll_load_policy_with_overrides("comctl32.dll", &overrides),
            DllLoadPolicy::NativeOnly
        );
        assert_eq!(
            dll_load_policy_with_overrides("C:\\Windows\\System32\\ole32.dll", &overrides),
            DllLoadPolicy::NativeOnly
        );
        assert_eq!(
            dll_load_policy_with_overrides("kernel32", &overrides),
            DllLoadPolicy::BuiltinThenNative
        );
        assert_eq!(
            dll_load_policy_with_overrides("user32.dll", &overrides),
            DllLoadPolicy::NativeThenBuiltin
        );
    }
}
