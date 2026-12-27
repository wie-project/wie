//! The .NET / CLR hosting DLLs: `mscoree.dll`, `mscorwks.dll`, `clr.dll` and
//! `fusion.dll`.
//!
//! A managed `.NET` application is an ordinary PE image whose code is CIL, so
//! the guest CPU cannot run it — it needs a runtime. On Windows that runtime is
//! reached through a handful of DLLs:
//!
//! | DLL | what a guest asks it for |
//! |---|---|
//! | `mscoree.dll` | the shim: `_CorExeMain` (the entry the CLR header's `EntryPointToken` bootstraps), `CLRCreateInstance`, `CorBindToRuntime*`, and the `ICLRMetaHost` → `ICLRRuntimeInfo` → `ICLRRuntimeHost` chain |
//! | `mscorwks.dll` / `clr.dll` | the runtime proper; on Windows its exports forward into `mscoree`, so both names answer the same surface here |
//! | `fusion.dll` | assembly binding: `CreateAssemblyNameObject`, the GAC (`IAssemblyCache`), and assembly enumeration |
//!
//! [`wie_clr`] is the ECMA-335 runtime itself (metadata, CIL, heap). This module
//! is the Windows-facing half: it parses the guest image with `wie-pe`, hands
//! the IL to [`wie_clr::ClrVm`], and serves the runtime's needs from the
//! emulator through [`bridge::WieHostBridge`].
//!
//! # Why the hosting interfaces are on the extended-COM window
//!
//! `ICLRMetaHost` and friends are `interface`-style COM objects that a guest
//! calls through a vtable, and every vtable slot must be a host-stop address
//! `wie-runtime` can name. The dense COM window is full, so these live on
//! [`EXT_COM_CLR_BASE`] — `0x0600..=0x06FF`, which
//! [`crate::fake_va::ext_com_library_and_prefix`] already routes to
//! `"mscoree.dll"` with `"ICLR_{iface:04X}::Slot{slot:03}"` names.
//!
//! `fusion.dll`'s three interfaces ride the same window (ids `0x0610..=0x061F`)
//! for the same reason, and because on real Windows `fusion.dll` is a thin
//! forwarder onto the CLR hosting shim. The interface id — not the prefix — is
//! what routes a slot, which is why [`dispatch_mscoree`] matches on the id and
//! only then hands the call to [`mscoree`] or [`fusion`].
//!
//! # Where things live
//!
//! | file | responsibility |
//! |---|---|
//! | this module | the shared HRESULTs, interface ids, `ClrState`, and the slot router |
//! | [`mscoree`] | the three runtime DLLs' exports and the four hosting interfaces |
//! | [`fusion`] | binding: names, the GAC layout, and the three fusion interfaces |
//! | [`runner`] | running IL: entry-point signatures, `string[]` arguments, exit codes |
//! | [`bridge`] | the CLR's [`wie_clr::HostBridge`] over WIE's console, VFS and WinAPI dispatch |
//!
//! # Deliberate limits
//!
//! * `Main()` and `Main(string[])` entry points run; anything else is reported
//!   as an unsupported entry point rather than guessed at.
//! * Assembly binding probes the GAC layout and the application directory; it
//!   does not evaluate publisher policy, binding redirects or version ranges.
//! * `LoadLibraryShim` fails: WIE has no runtime DLL binaries to hand out a
//!   module handle for, and a fake handle would only move the failure to the
//!   `GetProcAddress` that follows.
//! * A P/Invoke cannot marshal a *managed* argument (a `string`, array or
//!   object), because reading the managed heap mid-call would need the VM the
//!   bridge is running under. Such an argument is refused by name.

pub(crate) mod bridge;
mod fusion;
mod mscoree;
mod runner;
pub use runner::called_libraries;
#[cfg(test)]
pub(crate) mod synthetic;
#[cfg(test)]
mod tests;

/// The CLR version this host reports, matching the metadata `v4` assemblies
/// carry and the directory the framework lives in.
pub(crate) const RUNTIME_VERSION: &str = "v4.0.30319";

/// The guest directory `GetCORSystemDirectory` and `ICLRRuntimeInfo::
/// GetRuntimeDirectory` answer with.
///
/// `Framework64` rather than `Framework`: WIE is a 64-bit host, and the guest
/// images it runs are PE64.
pub(crate) const RUNTIME_DIRECTORY: &str = r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319";

/// The CLR 4 GAC root (`.NET Framework 4` and later layout).
pub(crate) const GAC_ROOT: &str = r"C:\Windows\Microsoft.NET\assembly";

/// The CLR 2 GAC root: pre-4 assemblies, and where `IAssemblyCache` looks when
/// the CLR 4 root has no match.
pub(crate) const LEGACY_GAC_ROOT: &str = r"C:\Windows\assembly";

pub(crate) use fusion::EXPORTS as FUSION_EXPORTS;
pub(crate) use mscoree::EXPORTS as RUNTIME_EXPORTS;

use anyhow::{Context as _, Result};
use foldhash::HashMap;
use wie_cpu::CpuEngine;

use crate::fake_va::EXT_COM_CLR_BASE;
use crate::guest_memory::{read_u32, write_u32};
use crate::{HandlerContext, WinApiHandlerResult};

// ── HRESULTs ───────────────────────────────────────────────────────────
//
// The CLR surface answers HRESULTs, not Win32 error codes, so these are the
// values a managed host checks. Named rather than inlined because every handler
// below returns one of them.

/// `S_OK`.
pub(crate) const S_OK: u64 = 0x0000_0000;
/// `S_FALSE` — an enumeration ran out of rows.
pub(crate) const S_FALSE: u64 = 0x0000_0001;
/// `E_NOTIMPL`.
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER`.
pub(crate) const E_POINTER: u64 = 0x8000_4003;
/// `E_FAIL`.
pub(crate) const E_FAIL: u64 = 0x8000_4005;
/// `E_INVALIDARG`.
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_OUTOFMEMORY`.
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// `HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER)` — the "call again with a
/// bigger buffer" answer the CLR buffer protocols are built on.
pub(crate) const E_INSUFFICIENT_BUFFER: u64 = 0x8007_007A;
/// `CLASS_E_CLASSNOTAVAILABLE`.
pub(crate) const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;

/// Upper bound on a guest wide string this module reads (65,536 units).
const MAX_WIDE_UNITS: usize = 0x1_0000;

/// `text` as UTF-16 units followed by the terminating NUL.
pub(crate) fn wide_units(text: &str) -> Vec<u16> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    units
}

/// Write `units` into `buffer` when `capacity` (in characters, NUL included)
/// is large enough.
pub(crate) fn write_wide_units(
    engine: &mut dyn CpuEngine,
    units: &[u16],
    buffer: u64,
    capacity: usize,
) -> Result<u64> {
    if buffer == 0 || capacity < units.len() {
        return Ok(E_INSUFFICIENT_BUFFER);
    }
    let mut bytes = Vec::with_capacity(units.len().saturating_mul(2));
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    crate::guest_memory::write_bytes(engine, buffer, &bytes)?;
    Ok(S_OK)
}

/// Write `text` plus its terminating NUL into a caller-supplied wide buffer.
///
/// The CLR's buffer protocol, used by `GetCORVersion`, `GetCORSystemDirectory`,
/// `ICLRRuntimeInfo::GetVersionString`, `IAssemblyName::GetDisplayName` and
/// `GetCachePath` alike: the capacity travels in the `DWORD` the caller points
/// at, measured in characters *including* the NUL; the same word receives the
/// character count actually needed, so a caller can retry after
/// [`E_INSUFFICIENT_BUFFER`].
///
/// `buffer == 0` is a legal size query, which is why it is not an error.
pub(crate) fn write_wide_out(
    engine: &mut dyn CpuEngine,
    text: &str,
    buffer: u64,
    cch_ptr: u64,
) -> Result<u64> {
    if cch_ptr == 0 {
        return Ok(E_POINTER);
    }
    let capacity = usize::try_from(read_u32(engine, cch_ptr)?).unwrap_or(0);
    let units = wide_units(text);
    write_u32(
        engine,
        cch_ptr,
        u32::try_from(units.len()).context("wide string length fits u32")?,
    )?;
    write_wide_units(engine, &units, buffer, capacity)
}

/// Read a NUL-terminated wide string from guest memory.
pub(crate) fn read_wide(engine: &mut dyn CpuEngine, address: u64) -> Result<String> {
    if address == 0 {
        return Ok(String::new());
    }
    crate::guest_string::read_utf16_lossy(engine, address, MAX_WIDE_UNITS)
        .context("guest wide string")
}

// ── Extended-COM interface ids ──────────────────────────────────────────
//
// One id per interface. The values are offsets from `EXT_COM_CLR_BASE` rather
// than raw ids so a reader can see the family layout at a glance, and so the
// fusion half can move without touching the hosting half.

/// `ICLRMetaHost`.
pub(crate) const IFACE_META_HOST: u16 = EXT_COM_CLR_BASE;
/// `ICLRRuntimeInfo`.
pub(crate) const IFACE_RUNTIME_INFO: u16 = EXT_COM_CLR_BASE + 1;
/// `ICLRRuntimeHost`.
pub(crate) const IFACE_RUNTIME_HOST: u16 = EXT_COM_CLR_BASE + 2;
/// `ICorRuntimeHost` — the CLR 2 interface `CorBindToRuntimeEx` also returns.
pub(crate) const IFACE_COR_RUNTIME_HOST: u16 = EXT_COM_CLR_BASE + 3;
/// `IAssemblyCache` (`fusion.dll`).
pub(crate) const IFACE_ASSEMBLY_CACHE: u16 = EXT_COM_CLR_BASE + 0x10;
/// `IAssemblyName` (`fusion.dll`).
pub(crate) const IFACE_ASSEMBLY_NAME: u16 = EXT_COM_CLR_BASE + 0x11;
/// `IAssemblyEnum` (`fusion.dll`).
pub(crate) const IFACE_ASSEMBLY_ENUM: u16 = EXT_COM_CLR_BASE + 0x12;

/// Vtable length of each interface WIE builds.
///
/// The count only has to cover the slots the handlers answer; a slot past it is
/// unreachable rather than wrong, which is why the numbers are the documented
/// vtable sizes and not "highest slot + 1".
pub(crate) const META_HOST_SLOTS: u8 = 10;
pub(crate) const RUNTIME_INFO_SLOTS: u8 = 15;
pub(crate) const RUNTIME_HOST_SLOTS: u8 = 12;
pub(crate) const COR_RUNTIME_HOST_SLOTS: u8 = 20;
pub(crate) const ASSEMBLY_CACHE_SLOTS: u8 = 8;
pub(crate) const ASSEMBLY_NAME_SLOTS: u8 = 15;
pub(crate) const ASSEMBLY_ENUM_SLOTS: u8 = 6;

/// Which interface a host-side CLR COM object is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClrObjectKind {
    /// `ICLRMetaHost`.
    MetaHost,
    /// `ICLRRuntimeInfo`.
    RuntimeInfo,
    /// `ICLRRuntimeHost`.
    RuntimeHost,
    /// `ICorRuntimeHost`.
    CorRuntimeHost,
    /// `IAssemblyCache`.
    AssemblyCache,
    /// `IAssemblyName`.
    AssemblyName,
    /// `IAssemblyEnum`.
    AssemblyEnum,
}

impl ClrObjectKind {
    /// The interface id this object's vtable was built for.
    pub(crate) const fn iface(self) -> u16 {
        match self {
            Self::MetaHost => IFACE_META_HOST,
            Self::RuntimeInfo => IFACE_RUNTIME_INFO,
            Self::RuntimeHost => IFACE_RUNTIME_HOST,
            Self::CorRuntimeHost => IFACE_COR_RUNTIME_HOST,
            Self::AssemblyCache => IFACE_ASSEMBLY_CACHE,
            Self::AssemblyName => IFACE_ASSEMBLY_NAME,
            Self::AssemblyEnum => IFACE_ASSEMBLY_ENUM,
        }
    }
}

/// One host-side CLR COM object.
///
/// The guest only holds a pointer; everything the handlers need to answer a
/// slot call lives here, keyed by that pointer. `text` is the object's
/// identifying string — the runtime version for a `RuntimeInfo`, the display
/// name for an `AssemblyName` — and `names`/`cursor` are what an
/// `IAssemblyEnum` walks.
#[derive(Debug, Clone)]
pub(crate) struct ClrComObject {
    /// Which interface this is.
    pub(crate) kind: ClrObjectKind,
    /// `AddRef`/`Release` count; the object dies at zero.
    pub(crate) refs: u32,
    /// The object's identifying string (version, display name, or path).
    pub(crate) text: String,
    /// Assembly display names an `IAssemblyEnum` walks.
    pub(crate) names: Vec<String>,
    /// How many of `names` the enum has already handed out.
    pub(crate) cursor: usize,
}

/// Host-side state for the CLR hosting DLLs.
///
/// Lives in the [`crate::state::DllStateMap`] slot `DllId::Clr`, so a guest that
/// never touches `mscoree.dll` never allocates it.
#[derive(Debug)]
pub struct ClrState {
    /// The runtime version every entry point reports.
    version: String,
    /// Set once `ICLRRuntimeHost::Start` (or `CorBindToRuntime*`) ran.
    started: bool,
    /// Set once a managed entry point ran to completion.
    entry_executed: bool,
    /// Live COM objects, keyed by their guest object address.
    objects: HashMap<u64, ClrComObject>,
}

impl Default for ClrState {
    fn default() -> Self {
        Self {
            version: RUNTIME_VERSION.to_owned(),
            started: false,
            entry_executed: false,
            objects: HashMap::default(),
        }
    }
}

impl ClrState {
    /// The runtime version string (`"v4.0.30319"`).
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Whether a runtime host was started.
    #[must_use]
    pub fn started(&self) -> bool {
        self.started
    }

    /// Record that the runtime started.
    pub fn mark_started(&mut self) {
        self.started = true;
    }

    /// Whether a managed entry point already ran.
    #[must_use]
    pub fn entry_executed(&self) -> bool {
        self.entry_executed
    }

    /// Record that a managed entry point ran.
    pub fn mark_entry_executed(&mut self) {
        self.entry_executed = true;
    }

    /// One live object.
    #[must_use]
    pub(crate) fn object(&self, object: u64) -> Option<&ClrComObject> {
        self.objects.get(&object)
    }

    /// One live object, mutably.
    pub(crate) fn object_mut(&mut self, object: u64) -> Option<&mut ClrComObject> {
        self.objects.get_mut(&object)
    }

    /// Record a freshly built object: one reference, no enum rows.
    pub(crate) fn insert(&mut self, object: u64, kind: ClrObjectKind, text: String) {
        self.objects.insert(
            object,
            ClrComObject {
                kind,
                refs: 1,
                text,
                names: Vec::new(),
                cursor: 0,
            },
        );
    }

    /// `AddRef`: the new reference count.
    ///
    /// An unknown object answers 1 rather than 0 so a guest that AddRefs a
    /// pointer WIE never handed out cannot be told it reached zero.
    pub(crate) fn add_ref(&mut self, object: u64) -> u32 {
        let Some(entry) = self.objects.get_mut(&object) else {
            return 1;
        };
        entry.refs = entry.refs.saturating_add(1);
        entry.refs
    }

    /// `Release`: the remaining count, with the object dropped at zero.
    pub(crate) fn release(&mut self, object: u64) -> u32 {
        let Some(entry) = self.objects.get_mut(&object) else {
            return 0;
        };
        entry.refs = entry.refs.saturating_sub(1);
        let remaining = entry.refs;
        if remaining == 0 {
            self.objects.remove(&object);
        }
        remaining
    }
}

// ── Interface ids ──────────────────────────────────────────────────────
//
// `GUID` in memory is `{ u32, u16, u16, u8[8] }` little-endian, so each array
// below is the wire form of the documented `{…}` spelling.

/// `IID_IUnknown` — the `QueryInterface` answer every object must give.
pub(crate) use crate::host_com::IID_IUNKNOWN;

/// `IID_ICLRMetaHost` = `{D332DB9E-B9B3-4125-8207-A14884F53216}`.
pub(crate) const IID_ICLR_META_HOST: [u8; 16] = [
    0x9E, 0xDB, 0x32, 0xD3, 0xB3, 0xB9, 0x25, 0x41, 0x82, 0x07, 0xA1, 0x48, 0x84, 0xF5, 0x32, 0x16,
];

/// `IID_ICLRRuntimeInfo` = `{BD39D1D2-BA2F-486A-89B0-B4B0CB466891}`.
pub(crate) const IID_ICLR_RUNTIME_INFO: [u8; 16] = [
    0xD2, 0xD1, 0x39, 0xBD, 0x2F, 0xBA, 0x6A, 0x48, 0x89, 0xB0, 0xB4, 0xB0, 0xCB, 0x46, 0x68, 0x91,
];

/// `IID_ICLRRuntimeHost` = `{90F1A06E-7712-4762-86B5-7A5EBA6BDB02}`.
pub(crate) const IID_ICLR_RUNTIME_HOST: [u8; 16] = [
    0x6E, 0xA0, 0xF1, 0x90, 0x12, 0x77, 0x62, 0x47, 0x86, 0xB5, 0x7A, 0x5E, 0xBA, 0x6B, 0xDB, 0x02,
];

/// `IID_ICorRuntimeHost` = `{CB2F6722-AB3A-11D2-9C40-00C04FA30A3E}`.
pub(crate) const IID_ICOR_RUNTIME_HOST: [u8; 16] = [
    0x22, 0x67, 0x2F, 0xCB, 0x3A, 0xAB, 0xD2, 0x11, 0x9C, 0x40, 0x00, 0xC0, 0x4F, 0xA3, 0x0A, 0x3E,
];

/// `CLSID_CLRMetaHost` = `{9280188D-0E8E-4867-B30C-7FA83884E8DE}`.
pub(crate) const CLSID_CLR_META_HOST: [u8; 16] = [
    0x8D, 0x18, 0x80, 0x92, 0x8E, 0x0E, 0x67, 0x48, 0xB3, 0x0C, 0x7F, 0xA8, 0x38, 0x84, 0xE8, 0xDE,
];

/// `CLSID_CLRRuntimeHost` = `{90F1A06C-7712-4762-86B5-7A5EBA6BDB02}`.
pub(crate) const CLSID_CLR_RUNTIME_HOST: [u8; 16] = [
    0x6C, 0xA0, 0xF1, 0x90, 0x12, 0x77, 0x62, 0x47, 0x86, 0xB5, 0x7A, 0x5E, 0xBA, 0x6B, 0xDB, 0x02,
];

/// `CLSID_CorRuntimeHost` = `{CB2F6723-AB3A-11D2-9C40-00C04FA30A3E}`.
pub(crate) const CLSID_COR_RUNTIME_HOST: [u8; 16] = [
    0x23, 0x67, 0x2F, 0xCB, 0x3A, 0xAB, 0xD2, 0x11, 0x9C, 0x40, 0x00, 0xC0, 0x4F, 0xA3, 0x0A, 0x3E,
];

/// `IID_IAssemblyCache` = `{E707DCDE-D842-11D2-8F08-00A0C9A6186D}`.
pub(crate) const IID_IASSEMBLY_CACHE: [u8; 16] = [
    0xDE, 0xDC, 0x07, 0xE7, 0x42, 0xD8, 0xD2, 0x11, 0x8F, 0x08, 0x00, 0xA0, 0xC9, 0xA6, 0x18, 0x6D,
];

/// `IID_IAssemblyName` = `{CD193BC0-B4BC-11D2-9833-00C04FC31D2E}`.
pub(crate) const IID_IASSEMBLY_NAME: [u8; 16] = [
    0xC0, 0x3B, 0x19, 0xCD, 0xBC, 0xB4, 0xD2, 0x11, 0x98, 0x33, 0x00, 0xC0, 0x4F, 0xC3, 0x1D, 0x2E,
];

/// The interfaces each object kind answers a `QueryInterface` for, itself
/// included.
///
/// `IAssemblyEnum` answers only `IUnknown`: it is returned by a function whose
/// prototype already fixes the type, so the IID is never a useful question —
/// and inventing one would be worse than `E_NOINTERFACE`.
pub(crate) const fn answered_iids(kind: ClrObjectKind) -> &'static [[u8; 16]] {
    match kind {
        ClrObjectKind::MetaHost => &[IID_ICLR_META_HOST],
        ClrObjectKind::RuntimeInfo => &[IID_ICLR_RUNTIME_INFO],
        ClrObjectKind::RuntimeHost => &[IID_ICLR_RUNTIME_HOST, IID_ICLR_RUNTIME_INFO],
        ClrObjectKind::CorRuntimeHost => &[IID_ICOR_RUNTIME_HOST],
        ClrObjectKind::AssemblyCache => &[IID_IASSEMBLY_CACHE],
        ClrObjectKind::AssemblyName => &[IID_IASSEMBLY_NAME],
        ClrObjectKind::AssemblyEnum => &[],
    }
}

/// Answer slots 0..=2 (`QueryInterface`, `AddRef`, `Release`) for the host CLR
/// object `ctx` is being called on.
///
/// `Ok(None)` means "not an `IUnknown` slot — the caller's own match decides".
/// Every host CLR object repeats this trio, so it lives here once. Which
/// interfaces the object answers for comes from the record the allocation left
/// in [`ClrState`], not from the caller: a `QueryInterface` on a pointer WIE
/// never handed out must not be able to claim an interface that exists.
pub(crate) fn dispatch_unknown_slot(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let this = ctx.engine.read_rcx()?;
    let kind = ctx.state.clr().object(this).map(|entry| entry.kind);
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            if let (Some(kind), true) = (kind, riid_ptr != 0) {
                let mut iid = [0_u8; 16];
                crate::guest_memory::read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                let answered = iid == IID_IUNKNOWN || answered_iids(kind).contains(&iid);
                if answered {
                    ctx.state.clr().add_ref(this);
                    crate::guest_memory::write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, ppv, 0)?;
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        1 => {
            let refs = ctx.state.clr().add_ref(this);
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        2 => {
            let refs = ctx.state.clr().release(this);
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        _ => Ok(None),
    }
}

/// Split `"ICLR_0602::Slot011"` into `(0x0602, 11)`.
///
/// The name shape is [`crate::fake_va::ext_com_method_name`]'s, so this is the
/// inverse of the encoder rather than a second convention: the hex id is what
/// tells two interfaces of one family apart.
fn parse_clr_slot(name: &str) -> Option<(u16, u8)> {
    let (prefix, rest) = name.split_once("::Slot")?;
    let hex = prefix.strip_prefix("ICLR_")?;
    let iface = u16::from_str_radix(hex, 16).ok()?;
    let slot = rest.parse::<u8>().ok()?;
    Some((iface, slot))
}

/// Dispatch a `mscoree.dll` / `mscorwks.dll` / `clr.dll` name.
///
/// Handles both shapes a guest reaches this module through: an export name, and
/// an extended-COM vtable slot (whose name `wie-runtime` builds from the
/// stop address, so it never appears in an import table).
pub(crate) fn dispatch_mscoree(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let Some((iface, slot)) = parse_clr_slot(name) else {
        return mscoree::dispatch_export(ctx, name);
    };
    match iface {
        IFACE_META_HOST => Ok(Some(mscoree::dispatch_meta_host(ctx, slot)?)),
        IFACE_RUNTIME_INFO => Ok(Some(mscoree::dispatch_runtime_info(ctx, slot)?)),
        IFACE_RUNTIME_HOST => Ok(Some(mscoree::dispatch_runtime_host(ctx, slot)?)),
        IFACE_COR_RUNTIME_HOST => Ok(Some(mscoree::dispatch_cor_runtime_host(ctx, slot)?)),
        IFACE_ASSEMBLY_CACHE => Ok(Some(fusion::dispatch_assembly_cache(ctx, slot)?)),
        IFACE_ASSEMBLY_NAME => Ok(Some(fusion::dispatch_assembly_name(ctx, slot)?)),
        IFACE_ASSEMBLY_ENUM => Ok(Some(fusion::dispatch_assembly_enum(ctx, slot)?)),
        _ => Ok(None),
    }
}

/// Dispatch a `fusion.dll` name.
pub(crate) fn dispatch_fusion(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    fusion::dispatch_export(ctx, name)
}
