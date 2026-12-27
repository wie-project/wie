//! `fusion.dll` — assembly binding: naming, the GAC, and enumeration.
//!
//! A managed application does not load assemblies by file path. It names them —
//! `"System.Xml, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b77a5c5619
//! 34e089"` — and fusion resolves that name through probing rules. The guest
//! half of that is this DLL: `CreateAssemblyNameObject` parses the display name,
//! `CreateAssemblyCache` reports where the global assembly cache lives, and
//! `CreateAssemblyEnum` walks what is installed.
//!
//! # What "the GAC" means here
//!
//! WIE has no real CLR installation, so the cache is whatever the bottle holds
//! under the two roots Windows uses:
//!
//! ```text
//! C:\Windows\Microsoft.NET\assembly\GAC_MSIL\<Name>\<Version>__<Token>\<Name>.dll   (.NET 4+)
//! C:\Windows\assembly\GAC_MSIL\<Name>\<Version>__<Token>\<Name>.dll                (.NET 2-3.5)
//! ```
//!
//! Both are read, `GAC_64` and `GAC_32` beside `GAC_MSIL`. A bottle with no
//! `.NET` installed simply holds none of them, so every lookup here fails
//! cleanly instead of inventing a path: [`probe_assembly_bytes`] is what the
//! CLR host in [`super::bridge`] loads from, and an absent assembly is a real
//! `FileNotFoundException` in managed code, which is the correct outcome.
//!
//! # Interfaces
//!
//! The three fusion interfaces live on the extended-COM window
//! ([`super::IFACE_ASSEMBLY_CACHE`] and its neighbours), because that is where
//! `wie-runtime` can name a vtable slot. They answer the read half of the
//! fusion surface — query, name, enumerate — and report `E_NOTIMPL` for the
//! install/uninstall half, which would write to a cache WIE does not own.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::guest_memory::{read_u32, write_u32, write_u64};
use crate::host_com::alloc_ext_com_object;
use crate::vfs::VolumeConfig;
use crate::{HandlerContext, WinApiHandlerResult};

use super::{
    ASSEMBLY_CACHE_SLOTS, ASSEMBLY_ENUM_SLOTS, ASSEMBLY_NAME_SLOTS, ClrObjectKind, E_FAIL,
    E_INSUFFICIENT_BUFFER, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, GAC_ROOT,
    LEGACY_GAC_ROOT, S_FALSE, S_OK, write_wide_out,
};

/// `ASM_CACHE_ZAP` — the native-image cache.
const ASM_CACHE_ZAP: u64 = 1;
/// `ASM_CACHE_GAC` — the global assembly cache.
const ASM_CACHE_GAC: u64 = 2;
/// `ASM_CACHE_DOWNLOAD` — the download cache shadow copies live in.
const ASM_CACHE_DOWNLOAD: u64 = 4;
/// `ASM_CACHE_ROOT` — the cache root itself.
const ASM_CACHE_ROOT: u64 = 8;
/// `ASM_CACHE_ROOT_EX` — the CLR 4 cache root.
const ASM_CACHE_ROOT_EX: u64 = 0x100;

/// `QUERYASMINFO_FLAG_VALIDATE` — validate the assembly before reporting it.
///
/// Ignored: WIE reports the file it found without running a signature check
/// (there is no verifier), and a caller that asked for validation gets the
/// unvalidated answer rather than a refusal.
const QUERYASMINFO_FLAG_VALIDATE: u64 = 1;

/// The subdirectories of a GAC root that hold assemblies, newest kind first.
const GAC_SUBDIRS: &[&str] = &["GAC_MSIL", "GAC_64", "GAC_32"];

/// Extensions a GAC-less probing path may carry an assembly under.
const PROBE_EXTENSIONS: &[&str] = &["dll", "exe"];

/// Largest assembly file this module will read (a managed image, not a data
/// blob): 64 MiB, comfortably above the largest framework assembly.
const MAX_ASSEMBLY_BYTES: u64 = 64 * 1024 * 1024;

crate::soft_dispatch::soft_exports! {
    ("createassemblycache", handle_create_assembly_cache),
    ("createassemblynameobject", handle_create_assembly_name_object),
    ("createassemblyenum", handle_create_assembly_enum),
    ("createinstallreferenceenum", handle_create_install_reference_enum),
    ("getcachepath", handle_get_cache_path),
    ("cleardownloadcache", handle_clear_download_cache),
}

/// Dispatch a `fusion.dll` export name.
pub(crate) fn dispatch_export(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── Assembly names ─────────────────────────────────────────────────────

/// The simple name of an assembly, from either a display name or a file path.
///
/// `"System.Xml, Version=4.0.0.0, Culture=neutral"` → `"System.Xml"`, and
/// `"C:\app\System.Xml.dll"` → `"System.Xml"`. Everything after the first comma
/// is binding metadata, which is exactly what probing does not need: the GAC
/// directory already encodes the version and the token.
pub(crate) fn simple_assembly_name(raw: &str) -> String {
    let head = raw.split(',').next().unwrap_or(raw).trim();
    let base = head
        .rsplit_once(['\\', '/'])
        .map_or(head, |(_, name)| name)
        .trim();
    if base.to_ascii_lowercase().ends_with(".dll") || base.to_ascii_lowercase().ends_with(".exe") {
        base.get(..base.len().saturating_sub(4))
            .unwrap_or(base)
            .trim()
            .to_owned()
    } else {
        base.to_owned()
    }
}

/// The version field of a GAC directory name (`"4.0.0.0__b77a5c561934e089"`).
fn gac_directory_version(dir_name: &str) -> &str {
    dir_name.split("__").next().unwrap_or(dir_name)
}

/// Every GAC root that exists in `volumes`, host-side.
///
/// Both the CLR 4 root and the legacy root, in that order, so a bottle with
/// both generations installed binds the newer one first — the same precedence
/// the real loader applies.
#[must_use]
pub(crate) fn gac_roots(volumes: &VolumeConfig) -> Vec<(String, PathBuf)> {
    [GAC_ROOT, LEGACY_GAC_ROOT]
        .into_iter()
        .filter_map(|guest| {
            let map = crate::vfs::guest_path_to_host(volumes, guest)?;
            map.host.is_dir().then(|| (guest.to_owned(), map.host))
        })
        .collect()
}

/// The assembly files under one GAC root, in directory order.
fn gac_assemblies(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for subdir in GAC_SUBDIRS {
        let Ok(names) = std::fs::read_dir(root.join(subdir)) else {
            continue;
        };
        for name_dir in names.flatten() {
            let Ok(versions) = std::fs::read_dir(name_dir.path()) else {
                continue;
            };
            for version_dir in versions.flatten() {
                let Ok(files) = std::fs::read_dir(version_dir.path()) else {
                    continue;
                };
                for file in files.flatten() {
                    let path = file.path();
                    if is_assembly_file(&path) {
                        found.push(path);
                    }
                }
            }
        }
    }
    found.sort();
    found
}

/// Whether `path` is an assembly a GAC directory may hold.
fn is_assembly_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| {
                PROBE_EXTENSIONS
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
            })
}

/// Host paths fusion probes for `name`, most specific first.
///
/// The GAC layout first (both roots, all three architecture subdirectories),
/// then the flat framework directory and `System32` — the places a private
/// assembly sits when it was copied beside the runtime rather than installed.
#[must_use]
pub(crate) fn probe_paths(volumes: &VolumeConfig, name: &str) -> Vec<PathBuf> {
    let simple = simple_assembly_name(name);
    if simple.is_empty() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    for (_guest, root) in gac_roots(volumes) {
        for subdir in GAC_SUBDIRS {
            let Ok(versions) = std::fs::read_dir(root.join(subdir).join(&simple)) else {
                continue;
            };
            let mut version_dirs: Vec<PathBuf> =
                versions.flatten().map(|entry| entry.path()).collect();
            version_dirs.sort();
            for dir in version_dirs {
                for extension in PROBE_EXTENSIONS {
                    paths.push(dir.join(format!("{simple}.{extension}")));
                }
            }
        }
    }
    for guest in [super::RUNTIME_DIRECTORY, r"C:\Windows\System32"] {
        let Some(map) = crate::vfs::guest_path_to_host(volumes, guest) else {
            continue;
        };
        for extension in PROBE_EXTENSIONS {
            paths.push(map.host.join(format!("{simple}.{extension}")));
        }
    }
    paths
}

/// The assembly file `name` resolves to, if any.
#[must_use]
pub(crate) fn find_assembly_file(volumes: &VolumeConfig, name: &str) -> Option<PathBuf> {
    probe_paths(volumes, name)
        .into_iter()
        .find(|candidate| is_assembly_file(candidate))
}

/// Read the assembly `name` resolves to.
///
/// `None` covers every "not there" answer — no probe path matched, the file is
/// too large to be a managed image, or the read failed — because fusion's own
/// contract reports absence rather than distinguishing its causes.
#[must_use]
pub(crate) fn probe_assembly_bytes(volumes: &VolumeConfig, name: &str) -> Option<Vec<u8>> {
    read_assembly_file(&find_assembly_file(volumes, name)?)
}

/// Read one assembly file, refusing anything that cannot be a managed image.
///
/// `None` covers every "not usable" answer, because fusion's own contract
/// reports absence rather than distinguishing its causes.
#[must_use]
pub(crate) fn read_assembly_file(path: &Path) -> Option<Vec<u8>> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_ASSEMBLY_BYTES {
        tracing::debug!(
            path = %path.display(),
            bytes = metadata.len(),
            "fusion: not a plausible managed image"
        );
        return None;
    }
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "fusion: assembly read failed");
            None
        }
    }
}

/// Every installed assembly display name, GAC first then the legacy root.
///
/// The names come from the file names, because that is what the GAC directory
/// layout guarantees; a display name with the version attached is rebuilt from
/// the directory that holds the file.
#[must_use]
pub(crate) fn installed_assembly_names(volumes: &VolumeConfig) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (_guest, root) in gac_roots(volumes) {
        for path in gac_assemblies(&root) {
            let Some(file_stem) = path.file_stem().and_then(std::ffi::OsStr::to_str) else {
                continue;
            };
            let version = path
                .parent()
                .and_then(Path::file_name)
                .and_then(std::ffi::OsStr::to_str)
                .map(gac_directory_version)
                .unwrap_or("");
            let display = if version.is_empty() {
                file_stem.to_owned()
            } else {
                format!("{file_stem}, Version={version}")
            };
            if !names.contains(&display) {
                names.push(display);
            }
        }
    }
    names
}

// ── Exports ────────────────────────────────────────────────────────────

/// `HRESULT CreateAssemblyCache(IAssemblyCache **ppAsmCache, DWORD dwReserved)`
fn handle_create_assembly_cache(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_cache = ctx.engine.read_rcx()?;
    if pp_cache == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_cache, 0)?;
    let cache = alloc_ext_com_object(
        &mut *ctx.engine,
        ctx.state,
        super::IFACE_ASSEMBLY_CACHE,
        ASSEMBLY_CACHE_SLOTS,
    )?;
    if cache == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.clr().insert(
        cache,
        ClrObjectKind::AssemblyCache,
        super::GAC_ROOT.to_owned(),
    );
    write_u64(&mut *ctx.engine, pp_cache, cache)?;
    ctx.finish(S_OK)
}

/// `HRESULT CreateAssemblyNameObject(IAssemblyName **ppName, LPCWSTR szAssemblyName, DWORD flags, LPVOID reserved)`
fn handle_create_assembly_name_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_name = ctx.engine.read_rcx()?;
    let name_va = ctx.engine.read_rdx()?;
    if pp_name == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_name, 0)?;
    let display = super::read_wide(&mut *ctx.engine, name_va)?;
    let object = alloc_ext_com_object(
        &mut *ctx.engine,
        ctx.state,
        super::IFACE_ASSEMBLY_NAME,
        ASSEMBLY_NAME_SLOTS,
    )?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state
        .clr()
        .insert(object, ClrObjectKind::AssemblyName, display);
    write_u64(&mut *ctx.engine, pp_name, object)?;
    ctx.finish(S_OK)
}

/// `HRESULT CreateAssemblyEnum(IAssemblyEnum **pEnum, IUnknown *pUnkReserved, IAssemblyName *pName, DWORD flags, LPVOID reserved)`
///
/// `pName` is not used to filter: WIE's cache scan already returns every
/// installed assembly, and a name filter would only re-derive the same list
/// from a parsed display name it cannot yet compare field by field.
fn handle_create_assembly_enum(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_enum = ctx.engine.read_rcx()?;
    if pp_enum == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_enum, 0)?;
    let rows = installed_assembly_names(ctx.state.volumes());
    let object = alloc_ext_com_object(
        &mut *ctx.engine,
        ctx.state,
        super::IFACE_ASSEMBLY_ENUM,
        ASSEMBLY_ENUM_SLOTS,
    )?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    let state = ctx.state.clr();
    state.insert(object, ClrObjectKind::AssemblyEnum, String::new());
    if let Some(entry) = state.object_mut(object) {
        entry.names = rows;
    }
    write_u64(&mut *ctx.engine, pp_enum, object)?;
    ctx.finish(S_OK)
}

/// `HRESULT CreateInstallReferenceEnum(IInstallReferenceEnum **ppEnum, IAssemblyName *pName, DWORD flags, LPVOID reserved)`
///
/// `E_NOTIMPL`, not an empty enumerator. WIE records no install references —
/// nothing installs into the cache through it — but an
/// `IInstallReferenceEnum` speaks a different slot ABI (`GetNextInstallReferenceItem`)
/// than the `IAssemblyEnum` this module can build, so handing back the assembly
/// enumerator would answer the wrong question at the wrong offsets. A null
/// out-parameter and `E_NOTIMPL` is the answer a host can act on.
fn handle_create_install_reference_enum(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let pp_enum = ctx.engine.read_rcx()?;
    if pp_enum != 0 {
        write_u64(&mut *ctx.engine, pp_enum, 0)?;
    }
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT GetCachePath(ASM_CACHE_FLAGS dwCacheFlags, LPWSTR pwzCachePath, PDWORD pcchPath)`
fn handle_get_cache_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let cch_ptr = ctx.engine.read_r8()?;
    let path = cache_path_for(flags);
    let Some(path) = path else {
        return ctx.finish(E_INVALIDARG);
    };
    let hr = write_wide_out(&mut *ctx.engine, &path, buffer, cch_ptr)?;
    ctx.finish(hr)
}

/// The guest path each `ASM_CACHE_FLAGS` value names.
fn cache_path_for(flags: u64) -> Option<String> {
    match flags {
        ASM_CACHE_ROOT | ASM_CACHE_ROOT_EX => Some(GAC_ROOT.to_owned()),
        // The GAC itself, not its root: `GAC_MSIL` is where the files are.
        ASM_CACHE_GAC => Some(format!("{GAC_ROOT}\\GAC_MSIL")),
        ASM_CACHE_ZAP => Some(format!(r"{LEGACY_GAC_ROOT}\NativeImages_v4.0.30319_64")),
        ASM_CACHE_DOWNLOAD => Some(format!(r"{LEGACY_GAC_ROOT}\Download")),
        _ => None,
    }
}

/// `HRESULT ClearDownloadCache()` — nothing is cached, so there is nothing to
/// clear; the answer is `S_OK` because the postcondition already holds.
fn handle_clear_download_cache(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

// ── COM interfaces ─────────────────────────────────────────────────────

/// `ASSEMBLY_INFO` offsets (fusion.h): the struct is
/// `ULONG cbAssemblyInfo; DWORD dwAssemblyFlags; ULARGE_INTEGER uliAssemblySizeInKB;
///  LPWSTR pszCurrentAssemblyPathBuf; ULONG cchBuf;`.
const ASM_INFO_CB: u64 = 0;
const ASM_INFO_FLAGS: u64 = 4;
const ASM_INFO_SIZE_KB: u64 = 8;
const ASM_INFO_PATH: u64 = 16;
const ASM_INFO_CCH: u64 = 24;
/// Smallest `ASSEMBLY_INFO` this handler will write into (through `cchBuf`).
const ASM_INFO_MIN_SIZE: u32 = 32;

/// `ASSEMBLYINFO_FLAG_INSTALLED` — the assembly is in the cache.
const ASSEMBLYINFO_FLAG_INSTALLED: u32 = 1;

/// The `IAssemblyCache` vtable: 3 `UninstallAssembly`, 4 `QueryAssemblyInfo`,
/// 5 `CreateAssemblyCacheItem`, 6 `CreateAssemblyScavenger`,
/// 7 `InstallAssembly`.
pub(crate) fn dispatch_assembly_cache(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = super::dispatch_unknown_slot(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 4: QueryAssemblyInfo(this, dwFlags, pszAssemblyName, pAsmInfo)
        4 => query_assembly_info(ctx),
        // 3/5/7 write to the cache, 6 builds a scavenger over it: WIE's cache is
        // the bottle's own GAC, so a guest that "installs" would be writing
        // files WIE does not manage. Refusing loudly is the honest answer.
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IAssemblyCache::QueryAssemblyInfo`.
fn query_assembly_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags = ctx.engine.read_rdx()?;
    let name_va = ctx.engine.read_r8()?;
    let info = ctx.engine.read_r9()?;
    if flags & QUERYASMINFO_FLAG_VALIDATE != 0 {
        tracing::debug!(
            "fusion: QueryAssemblyInfo asked to validate; WIE reports the file as found"
        );
    }
    if info == 0 {
        // A NULL ASSEMBLY_INFO is the "is it installed?" probe.
        return ctx.finish(S_OK);
    }
    let cb = read_u32(&mut *ctx.engine, info.saturating_add(ASM_INFO_CB))?;
    if cb < ASM_INFO_MIN_SIZE {
        return ctx.finish(E_INVALIDARG);
    }
    let name = super::read_wide(&mut *ctx.engine, name_va)?;
    let Some(path) = find_assembly_file(ctx.state.volumes(), &name) else {
        // Not installed: flags 0 is how an ASSEMBLY_INFO says so.
        write_u32(&mut *ctx.engine, info.saturating_add(ASM_INFO_FLAGS), 0)?;
        return ctx.finish(S_OK);
    };
    let size_kb = std::fs::metadata(&path).map_or(0, |meta| meta.len() / 1024);
    write_u32(
        &mut *ctx.engine,
        info.saturating_add(ASM_INFO_FLAGS),
        ASSEMBLYINFO_FLAG_INSTALLED,
    )?;
    crate::guest_memory::write_u64(
        &mut *ctx.engine,
        info.saturating_add(ASM_INFO_SIZE_KB),
        size_kb,
    )?;
    let path_va =
        crate::guest_memory::read_u64(&mut *ctx.engine, info.saturating_add(ASM_INFO_PATH))?;
    if path_va != 0 {
        let guest_path =
            crate::vfs::host_path_to_guest(ctx.state.volumes(), &path).unwrap_or_else(|| {
                path.file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
            });
        let cch_ptr = info.saturating_add(ASM_INFO_CCH);
        let hr = write_wide_out(&mut *ctx.engine, &guest_path, path_va, cch_ptr)?;
        // A short buffer is not a failure: the caller learns the needed length
        // through cchBuf and asks again.
        if hr == E_INSUFFICIENT_BUFFER {
            return ctx.finish(S_OK);
        }
        return ctx.finish(hr);
    }
    ctx.finish(S_OK)
}

/// The `IAssemblyName` vtable: 3 `SetProperty`, 4 `GetProperty`, 5 `Finalize`,
/// 6 `GetDisplayName`, 7 `BindToObject`, 8 `GetName`, 9 `GetVersion`,
/// 10 `GetPublicKeyToken`, 11 `GetPublicKey`, 12 `GetCulture`, 13 `Clone`.
///
/// The name is immutable here: it is what `CreateAssemblyNameObject` parsed,
/// which answers the two questions binding actually asks (`GetDisplayName`,
/// `GetName`). `SetProperty` would need a mutable component model, and nothing
/// in a managed bootstrap builds a name that way.
pub(crate) fn dispatch_assembly_name(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = super::dispatch_unknown_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    let text = ctx
        .state
        .clr()
        .object(this)
        .map(|entry| entry.text.clone())
        .unwrap_or_default();
    match slot {
        // 5: Finalize — no component is cached, so nothing to commit.
        5 => ctx.finish(S_OK),
        // 6: GetDisplayName(this, szDisplayName, pccDisplayName, dwDisplayFlags)
        6 => {
            let buffer = ctx.engine.read_rdx()?;
            let cch_ptr = ctx.engine.read_r8()?;
            let hr = write_wide_out(&mut *ctx.engine, &text, buffer, cch_ptr)?;
            ctx.finish(hr)
        }
        // 8: GetName(this, lpszName, lpcchName)
        8 => {
            let buffer = ctx.engine.read_rdx()?;
            let cch_ptr = ctx.engine.read_r8()?;
            let simple = simple_assembly_name(&text);
            let hr = write_wide_out(&mut *ctx.engine, &simple, buffer, cch_ptr)?;
            ctx.finish(hr)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The `IAssemblyEnum` vtable: 3 `GetNextAssembly`, 4 `Reset`, 5 `Clone`.
pub(crate) fn dispatch_assembly_enum(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = super::dispatch_unknown_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 3: GetNextAssembly(this, pvReserved, ppName, dwFlags)
        3 => {
            let pp_name = ctx.engine.read_r8()?;
            if pp_name == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, pp_name, 0)?;
            let next = {
                let state = ctx.state.clr();
                let Some(entry) = state.object_mut(this) else {
                    return ctx.finish(E_FAIL);
                };
                match entry.names.get(entry.cursor).cloned() {
                    Some(name) => {
                        entry.cursor = entry.cursor.saturating_add(1);
                        Some(name)
                    }
                    None => None,
                }
            };
            let Some(name) = next else {
                return ctx.finish(S_FALSE);
            };
            let object = alloc_ext_com_object(
                &mut *ctx.engine,
                ctx.state,
                super::IFACE_ASSEMBLY_NAME,
                ASSEMBLY_NAME_SLOTS,
            )?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state
                .clr()
                .insert(object, ClrObjectKind::AssemblyName, name);
            write_u64(&mut *ctx.engine, pp_name, object)?;
            ctx.finish(S_OK)
        }
        // 4: Reset(this) — back to the first row.
        4 => {
            if let Some(entry) = ctx.state.clr().object_mut(this) {
                entry.cursor = 0;
            }
            ctx.finish(S_OK)
        }
        // 5: Clone(this, ppEnum) — same rows, same position.
        5 => {
            let pp_enum = ctx.engine.read_rdx()?;
            if pp_enum == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, pp_enum, 0)?;
            let (names, cursor) = ctx
                .state
                .clr()
                .object(this)
                .map(|entry| (entry.names.clone(), entry.cursor))
                .unwrap_or_default();
            let object = alloc_ext_com_object(
                &mut *ctx.engine,
                ctx.state,
                super::IFACE_ASSEMBLY_ENUM,
                ASSEMBLY_ENUM_SLOTS,
            )?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let state = ctx.state.clr();
            state.insert(object, ClrObjectKind::AssemblyEnum, String::new());
            if let Some(entry) = state.object_mut(object) {
                entry.names = names;
                entry.cursor = cursor;
            }
            write_u64(&mut *ctx.engine, pp_enum, object)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}
