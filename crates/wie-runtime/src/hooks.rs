//! Fake API registration and dense VA decode for the runtime hook range.

use anyhow::Result;
use foldhash::{HashMap, HashSet, HashSetExt};
use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use wie_winapi::port::{
    ApiHandler, ComIface, ComMethod, FakeVa, FreeHandler, SOFT_UNRESOLVED_COUNT, WinApiId,
    WinApiTraits, builtin_export_library, decode_ext_com, decode_fake_va, encode_export,
    encode_unresolved, ext_com_library_and_prefix, ext_com_method_name, find_free_handler,
    find_handler, resolve_winapi_id, winapi_id_export,
};

/// Runtime fake API dispatch entry (IAT soft slots + trace metadata).
#[derive(Debug, Clone)]
pub struct RuntimeFakeApiEntry {
    /// Dense encoded stop VA in the fake range that lands control here.
    pub fake_target_va: u64,

    /// Library the import came from (ASCII, case preserved).
    pub library: Arc<str>,

    /// Imported export name.
    pub name: Arc<str>,

    /// Guest VA of the backing IAT slot (0 when not IAT-resolved).
    pub iat_slot_va: u64,

    /// Pre-resolved dense handler id; `None` for soft/string dispatch.
    pub winapi_id: Option<WinApiId>,

    /// The handler itself, for an export without a dense id whose library names
    /// one function per export.
    pub(crate) handler: Option<ApiHandler>,

    /// The handler, for an export that runs without the state lock.
    pub(crate) free: Option<FreeHandler>,

    /// Hot-path classification resolved once at table build.
    pub traits: WinApiTraits,

    /// Pre-computed guest stub kind, if this entry can run entirely in-guest.
    /// Avoids re-classifying during stub planting.
    pub(crate) stub_kind: Option<crate::guest_stubs::GuestStubKind>,
}

/// Soft (unresolved) table: indexed by dense soft payload, plus a lowercase
/// `(library, name)` → index side-map so `intern` is O(1) instead of O(n).
///
/// Init cost was O(n²) in import count (linear scan for every intern call);
/// on large mingw / MSVC CRT bundles this was a measurable startup drag.
///
/// A clone is a handle to the same table: the `LoadLibrary` resolver interns
/// names while the dispatcher decodes their slots, so both must see one.
#[derive(Debug, Default, Clone)]
pub(crate) struct SoftApiTable {
    rows: Arc<RwLock<SoftRows>>,
}

#[derive(Debug, Default)]
struct SoftRows {
    /// The first rows, which other guest processes may share.
    common: Arc<Names>,
    /// The rows after them.
    own: Names,
}

#[derive(Debug, Default)]
struct Names {
    entries: Vec<RuntimeFakeApiEntry>,
    /// Lowercase `(library, name)` → index in the whole table.
    ///
    /// Only used by [`SoftApiTable::intern`]; stops are decoded by dense index.
    lookup: HashMap<SoftApiKey, u16>,
}

impl SoftRows {
    fn len(&self) -> usize {
        self.common.entries.len() + self.own.entries.len()
    }

    fn get(&self, index: usize) -> Option<&RuntimeFakeApiEntry> {
        match index.checked_sub(self.common.entries.len()) {
            None => self.common.entries.get(index),
            Some(index) => self.own.entries.get(index),
        }
    }

    fn find(&self, key: &SoftApiKey) -> Option<&RuntimeFakeApiEntry> {
        let common = self.common.lookup.get(key);
        let index = common.or_else(|| self.own.lookup.get(key))?;
        self.get(usize::from(*index))
    }

    fn iter(&self) -> impl Iterator<Item = &RuntimeFakeApiEntry> {
        self.common.entries.iter().chain(&self.own.entries)
    }
}

impl SoftApiTable {
    /// Look up a soft entry by dense index.
    #[must_use]
    pub(crate) fn get(&self, index: u16) -> Option<RuntimeFakeApiEntry> {
        let rows = self.rows.read().unwrap_or_else(PoisonError::into_inner);
        rows.get(usize::from(index)).cloned()
    }

    /// Every entry interned so far.
    #[must_use]
    pub(crate) fn snapshot(&self) -> Vec<RuntimeFakeApiEntry> {
        let rows = self.rows.read().unwrap_or_else(PoisonError::into_inner);
        rows.iter().cloned().collect()
    }

    /// Keep the rows so far in the memory of the last guest process that had the
    /// same ones, as the processes of one program do: they are several MB.
    pub(crate) fn share(&self) {
        static LAST: Mutex<Weak<Names>> = Mutex::new(Weak::new());
        let mut rows = self.rows.write().unwrap_or_else(PoisonError::into_inner);
        if !rows.common.entries.is_empty() {
            return;
        }
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        let same = |a: &RuntimeFakeApiEntry, b: &RuntimeFakeApiEntry| {
            // The rest of an entry follows from its names.
            (&a.library, &a.name, a.iat_slot_va) == (&b.library, &b.name, b.iat_slot_va)
        };
        let mine = std::mem::take(&mut rows.own);
        let known = last.upgrade().filter(|known| {
            known.entries.len() == mine.entries.len()
                && std::iter::zip(&known.entries, &mine.entries).all(|(a, b)| same(a, b))
        });
        rows.common = known.unwrap_or_else(|| Arc::new(mine));
        *last = Arc::downgrade(&rows.common);
    }

    /// The VA `(library, name)` already occupies, without interning it.
    ///
    /// A `syscall` stop names its export by SSN, so the session resolves the
    /// name back to the VA the module's synthetic image was built against.
    /// Read-only on purpose: every name such a stub covers was interned when
    /// that image was written, so a miss means the name is not part of this
    /// session rather than something to mint a slot for.
    #[must_use]
    pub(crate) fn va_for(&self, library: &str, name: &str) -> Option<u64> {
        let key = SoftApiKey::new(library, name);
        let rows = self.rows.read().unwrap_or_else(PoisonError::into_inner);
        rows.find(&key).map(|entry| entry.fake_target_va)
    }

    /// Intern `(library, name)` → encoded VA (stable across duplicates).
    pub(crate) fn intern(
        &mut self,
        library: &str,
        name: &str,
        iat_slot_va: u64,
    ) -> Result<(u64, RuntimeFakeApiEntry)> {
        let key = SoftApiKey::new(library, name);
        let mut rows = self.rows.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = rows.find(&key) {
            return Ok((existing.fake_target_va, existing.clone()));
        }

        let idx = rows.len();
        let idx_u16 =
            u16::try_from(idx).map_err(|_| anyhow::anyhow!("soft API table exceeds 65535"))?;
        if idx_u16 >= SOFT_UNRESOLVED_COUNT {
            anyhow::bail!("soft API table exceeds encoding capacity");
        }
        let va = encode_unresolved(idx_u16);
        let entry = fake_api_entry(va, library.to_owned(), name.to_owned(), iat_slot_va);
        rows.own.entries.push(entry.clone());
        rows.own.lookup.insert(key, idx_u16);
        Ok((va, entry))
    }
}

/// Case-insensitive `(library, name)` lookup key for [`SoftApiTable::intern`].
///
/// Both parts are ASCII-lowercased exactly like the old NUL-joined
/// `"library\0name"` string key: `("a", "bc")` stays distinct from
/// `("ab", "c")`, and mixed-case imports still hit the same slot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SoftApiKey {
    library: String,
    name: String,
}

impl SoftApiKey {
    fn new(library: &str, name: &str) -> Self {
        Self {
            library: lowercase_ascii(library),
            name: lowercase_ascii(name),
        }
    }
}

/// ASCII-lowercase `s` (byte-preserving for non-ASCII, as before).
fn lowercase_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// One resolved API name.
///
/// Two shapes cover every stop: the Export/Alias/COM paths borrow the `'static`
/// string slices [`winapi_id_export`] and the COM name tables hand out (a copy,
/// no ref-counting), and the Unresolved (soft-table) path shares the entry's
/// `Arc<str>`. The soft path used to build two fresh `String`s per stop
/// (`Cow::Owned(entry.library.to_string())`); soft entries are what every
/// string-dispatched library produces (`Virtual*`, `Tls*`, shlwapi, ws2_32, …),
/// so that allocation sat on a hot path the table already had the bytes for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApiName {
    /// Borrowed `'static` slice (dense export, COM method table).
    Static(&'static str),
    /// Shared soft-table name — cloning is a refcount bump.
    Shared(Arc<str>),
}

impl ApiName {
    /// The name as a `&str`, for dispatch, journaling and trace formatting.
    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Static(name) => name,
            Self::Shared(name) => name,
        }
    }
}

impl std::ops::Deref for ApiName {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for ApiName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ApiName> for Arc<str> {
    fn from(name: ApiName) -> Self {
        match name {
            ApiName::Static(static_name) => Arc::from(static_name),
            ApiName::Shared(shared) => shared,
        }
    }
}

/// A `Cow<'static, str>` name into an [`ApiName`].
///
/// Keeps the borrowed case (every modelled COM method) allocation-free; the
/// owned case — only the extended-COM tier formats a name per stop — costs what
/// it did before.
fn api_name(name: Cow<'static, str>) -> ApiName {
    match name {
        Cow::Borrowed(borrowed) => ApiName::Static(borrowed),
        Cow::Owned(owned) => ApiName::Shared(Arc::from(owned)),
    }
}

/// Resolved stop target after bit-decode (no HashMap).
#[derive(Debug, Clone)]
pub(crate) struct ResolvedFakeApi {
    pub library: ApiName,
    pub name: ApiName,
    pub winapi_id: Option<WinApiId>,
    pub handler: Option<ApiHandler>,
    pub free: Option<FreeHandler>,
    pub traits: WinApiTraits,
}

pub(crate) fn fake_api_entry(
    fake_target_va: u64,
    library: String,
    name: String,
    iat_slot_va: u64,
) -> RuntimeFakeApiEntry {
    let winapi_id = resolve_winapi_id(&library, &name);
    let handler = match winapi_id {
        Some(_) => None,
        None => find_handler(&library, &name),
    };
    let free = match winapi_id {
        Some(_) => None,
        None => find_free_handler(&library, &name),
    };
    let mut traits = winapi_id.map(WinApiId::traits).unwrap_or_default();
    // ExitProcess: handled specially in the session loop.
    let host = library.to_ascii_lowercase();
    if name.eq_ignore_ascii_case("ExitProcess")
        && (matches!(host.as_str(), "kernel32.dll" | "kernelbase.dll")
            || host.starts_with("api-ms-win-core-processthreads-"))
    {
        traits = WinApiTraits::EMPTY.with_exit_process();
    }
    // Align traits with planted guest stubs even if WinApiId map is incomplete.
    // Cache the stub kind so plant_guest_stubs doesn't re-classify.
    let stub_kind = crate::guest_stubs::classify_guest_stub(
        &library,
        &name,
        &crate::guest_stubs::GuestStubConfig::CLASSIFY_ONLY,
    );
    if stub_kind.is_some() {
        traits.set_guest_stub(true);
        traits.set_noisy(true);
    }

    RuntimeFakeApiEntry {
        fake_target_va,
        library: library.into(),
        name: name.into(),
        iat_slot_va,
        winapi_id,
        handler,
        free,
        traits,
        stub_kind,
    }
}

/// Resolve import to dense fake VA; grows `soft` for non-WinApiId exports.
pub(crate) fn resolve_import_fake_va(
    library: &str,
    name: &str,
    iat_slot_va: u64,
    soft: &mut SoftApiTable,
) -> Result<(u64, RuntimeFakeApiEntry)> {
    let library = builtin_export_library(library, name);
    if let Some(id) = resolve_winapi_id(library, name) {
        let va = encode_export(id);
        return Ok((
            va,
            fake_api_entry(va, library.to_owned(), name.to_owned(), iat_slot_va),
        ));
    }
    soft.intern(library, name, iat_slot_va)
}

/// O(1) decode of a host-stop address into dispatch metadata.
///
/// Hot-path classification (guest stub, noisy, exit process, …) is
/// pre-computed by `fake_api_entry` and embedded in `WinApiId::traits()` for Export
/// entries — no need to re-classify guest stubs on the hot path.
///
/// `library` and `name` borrow from [`winapi_id_export`]'s static strings for
/// the Export/Alias path — zero allocation on every stop.  The Unresolved path
/// converts the soft-table `Arc<str>` to an owned `String` (far less common).
pub(crate) fn resolve_fake_api_at(address: u64, soft: &SoftApiTable) -> Option<ResolvedFakeApi> {
    // The extended-COM window shares one host-stop range with the dense window
    // but no encoding, so it is tried first and decided entirely by address.
    if let Some(ext) = resolve_ext_com(address) {
        return Some(ext);
    }
    let decoded = decode_fake_va(address)?;
    let _ = address; // available for future trace correlation
    match decoded {
        FakeVa::Export(id) | FakeVa::Alias(id) => {
            let (lib, name) = winapi_id_export(id).unwrap_or(("unknown.dll", "unknown"));
            Some(ResolvedFakeApi {
                library: ApiName::Static(lib),
                name: ApiName::Static(name),
                winapi_id: Some(id),
                handler: None,
                free: None,
                traits: id.traits(),
            })
        }
        FakeVa::Unresolved(index) | FakeVa::UnresolvedAlias(index) => {
            // The entry is handed out cloneable so the soft-table read guard can
            // drop; the two names travel as refcount bumps, not copies.
            let entry = soft.get(index)?;
            Some(ResolvedFakeApi {
                library: ApiName::Shared(entry.library),
                name: ApiName::Shared(entry.name),
                winapi_id: entry.winapi_id,
                handler: entry.handler,
                free: entry.free,
                traits: entry.traits,
            })
        }
        FakeVa::Com { iface, method } => resolve_com(iface, method),
        FakeVa::Special(_) => None, // handled by session before resolve
    }
}

/// Resolve a `kind=Com` fake VA to the `(library, method-name)` pair runtime
/// dispatch routes it under.
///
/// The library comes from the interface sum, not from the method name: a
/// `ComMethod` alone is ambiguous, because `QueryInterface` / `AddRef` /
/// `Release` exist on every COM surface WIE implements.
fn resolve_com(iface: ComIface, method: ComMethod) -> Option<ResolvedFakeApi> {
    let name = method.name(iface);
    let library = iface.library();
    let winapi_id = resolve_winapi_id(library, name.as_ref());
    let traits = winapi_id.map(WinApiId::traits).unwrap_or_default();
    Some(ResolvedFakeApi {
        library: ApiName::Static(library),
        name: api_name(name),
        winapi_id,
        handler: None,
        free: None,
        traits,
    })
}

/// Resolve an extended-COM stop (`COM_EXT_BASE` window) to the
/// `(library, method-name)` pair runtime dispatch routes it under.
///
/// The interface id picks the library and the name stem; the name carries that
/// id in hex, so two interfaces of one family differ at every slot
/// (`QueryInterface` exists on all of them). An id no stack owns resolves to
/// `None` — the session then reports an unresolved stop rather than dispatching
/// a Tier 5 call to a handler that cannot exist.
fn resolve_ext_com(address: u64) -> Option<ResolvedFakeApi> {
    let (iface, slot) = decode_ext_com(address)?;
    let name = ext_com_method_name(iface, slot)?;
    let (library, _prefix) = ext_com_library_and_prefix(iface)?;
    let winapi_id = resolve_winapi_id(library, name.as_ref());
    let traits = winapi_id.map(WinApiId::traits).unwrap_or_default();
    Some(ResolvedFakeApi {
        library: ApiName::Static(library),
        name: api_name(name),
        winapi_id,
        handler: None,
        free: None,
        traits,
    })
}

/// Collect every known plantable entry for guest stubs: IAT + `stubbed` + soft
/// table uniques.
///
/// Uses a [`HashSet`] of known VAs for O(n+m) dedup instead of O(n×m) linear scan.
pub(crate) fn collect_stub_entries(
    iat_entries: &[RuntimeFakeApiEntry],
    stubbed: Vec<RuntimeFakeApiEntry>,
    soft: &SoftApiTable,
) -> Vec<RuntimeFakeApiEntry> {
    let soft = soft.snapshot();
    let soft_len = soft.len();
    let mut seen = HashSet::with_capacity(iat_entries.len().max(soft_len));
    let mut out = Vec::with_capacity(iat_entries.len().max(soft_len));

    for e in iat_entries {
        seen.insert(e.fake_target_va);
        out.push(e.clone());
    }
    for e in stubbed.into_iter().chain(soft) {
        if seen.insert(e.fake_target_va) {
            out.push(e);
        }
    }
    out
}

/// DirectInput8 wiring tests.
///
/// These live here rather than next to the code they cover because
/// `session/pump.rs` and `memory.rs` are off-limits to this change, and both
/// facts worth pinning are properties of *this* file's name resolution plus
/// `memory.rs`'s env pair. Two things must stay true:
///
/// 1. Every DirectInput COM vtable stop resolves to the `dinput8.dll` library
///    with a readable trace name, so `dispatch_winapi` reaches
///    `crate::dinput::dispatch_object_method` instead of bailing with
///    "unsupported WinAPI call".
/// 2. `SDL_DIRECTINPUT_ENABLED=0` must stay in the guest environment. It is the
///    reason SDL2 never touches this new DirectInput path; flipping it would
///    push SDL2 onto an unproven implementation, and it is invisible in a diff
///    of the DirectInput code itself — hence the guard.
#[cfg(test)]
mod tests {
    use super::*;
    use wie_winapi::port::{DInput8Iface, DirectInput8Method, DirectInputDevice8Method};

    use crate::memory::build_default_environment_strings_w;

    /// Two processes that start with the same names share them, and each keeps
    /// its own later ones at the same indices as without that.
    #[test]
    fn equal_tables_share_their_rows_and_grow_apart() {
        let start = |names: &[&str]| {
            let mut table = SoftApiTable::default();
            for name in names {
                let _row = table.intern("share-test.dll", name, 0).expect("room");
            }
            table.share();
            table
        };
        let common = |table: &SoftApiTable| Arc::as_ptr(&table.rows.read().expect("lock").common);
        let (mut a, mut b) = (start(&["One", "Two"]), start(&["One", "Two"]));
        assert_eq!(common(&a), common(&b));
        assert_ne!(common(&a), common(&start(&["One", "Three"])));

        let (one, _) = a.intern("SHARE-TEST.dll", "one", 0).expect("known");
        assert_eq!(a.va_for("share-test.dll", "One"), Some(one));
        let (four, _) = a.intern("share-test.dll", "Four", 0).expect("room");
        let (five, _) = b.intern("share-test.dll", "Five", 0).expect("room");
        assert_eq!(four, five, "the first index after the shared rows");
        let name = |table: &SoftApiTable| table.get(2).map(|entry| entry.name.to_string());
        assert_eq!(name(&a).as_deref(), Some("Four"));
        assert_eq!(name(&b).as_deref(), Some("Five"));
        assert_eq!(a.va_for("share-test.dll", "Five"), None);
        assert_eq!(b.snapshot().len(), 3);
    }

    /// Every modelled `IDirectInput8` / `IDirectInputDevice8` slot must resolve
    /// to `dinput8.dll` with a name the dispatcher recognises. A COM stop that
    /// resolved to the wrong library would silently become an
    /// "unsupported WinAPI call" at run time.
    #[test]
    fn directinput_com_stops_resolve_to_the_dinput8_library() {
        for slot in 0..DirectInput8Method::VTABLE_SLOTS {
            let slot = u8::try_from(slot).expect("slot fits u8");
            let method = ComMethod::decode(ComIface::DInput8(DInput8Iface::DirectInput8), slot);
            let resolved = resolve_com(ComIface::DInput8(DInput8Iface::DirectInput8), method)
                .expect("an IDirectInput8 stop must resolve");
            assert_eq!(
                resolved.library.as_str(),
                "dinput8.dll",
                "IDirectInput8 slot {slot} must resolve under dinput8.dll"
            );
            assert!(
                resolved.name.starts_with("IDirectInput8::"),
                "IDirectInput8 slot {slot} trace name was {:?}",
                resolved.name
            );
        }
        for slot in 0..DirectInputDevice8Method::VTABLE_SLOTS {
            let slot = u8::try_from(slot).expect("slot fits u8");
            let method =
                ComMethod::decode(ComIface::DInput8(DInput8Iface::DirectInputDevice8), slot);
            let resolved = resolve_com(ComIface::DInput8(DInput8Iface::DirectInputDevice8), method)
                .expect("an IDirectInputDevice8 stop must resolve");
            assert_eq!(
                resolved.library.as_str(),
                "dinput8.dll",
                "IDirectInputDevice8 slot {slot} must resolve under dinput8.dll"
            );
            assert!(
                resolved.name.starts_with("IDirectInputDevice8::"),
                "IDirectInputDevice8 slot {slot} trace name was {:?}",
                resolved.name
            );
        }
    }

    /// The export-name contract: `dinput8.dll` is a WinAPI library with
    /// exactly one real export, and **no** COM vtable slot may be offered as a
    /// dll export name.
    ///
    /// The slot names are derived from the real `ComMethod::name()` enums
    /// rather than hand-listed, so this covers every slot WIE models instead of
    /// whatever a list happened to contain. Getting it wrong in either
    /// direction is a real bug: a slot reported as an export gets a soft
    /// placeholder from the loader, and a real export reported as missing makes
    /// a guest's `GetProcAddress` return NULL.
    #[test]
    fn the_served_directinput_methods_are_dispatchable_by_name() {
        use wie_winapi::port::{ComIface, ComMethod};

        assert!(
            wie_winapi::port::is_winapi_library("dinput8.dll"),
            "dinput8.dll must be a WinAPI library or a guest importing it fails to load"
        );
        // The one real export does resolve, so both a static import and
        // `GetProcAddress` land on a handler.
        assert!(
            wie_winapi::port::is_winapi_implemented("dinput8.dll", "DirectInput8Create"),
            "DirectInput8Create must resolve to a real handler"
        );
        assert!(
            !wie_winapi::port::is_winapi_implemented("dinput8.dll", "DllCanUnloadNow"),
            "dinput8.dll exports exactly one name; anything else must not be claimed"
        );

        // No COM slot may be reachable as a dll export name.
        for (iface, slots) in [
            (
                ComIface::DInput8(DInput8Iface::DirectInput8),
                DirectInput8Method::VTABLE_SLOTS,
            ),
            (
                ComIface::DInput8(DInput8Iface::DirectInputDevice8),
                DirectInputDevice8Method::VTABLE_SLOTS,
            ),
        ] {
            for slot in 0..slots {
                let slot = u8::try_from(slot).expect("slot fits u8");
                let name = ComMethod::decode(iface, slot).name(iface);
                assert!(
                    !wie_winapi::port::is_winapi_implemented("dinput8.dll", name.as_ref()),
                    "{name} is a COM vtable slot, not a dll export; it must not be \
                     reported as a resolvable export name"
                );
            }
        }
    }

    /// Every extended-COM window address must land on a host stop and resolve to
    /// `(library, "Iface::SlotNNN")` for dispatch.
    ///
    /// Two properties, both load-bearing: the address lies inside the single
    /// host-stop range the runtime installs (otherwise the guest executes zero
    /// bytes there and corrupts the heap), and `resolve_fake_api_at` turns it
    /// into the pair `dispatch_winapi` needs. A Tier 5 interface that stopped
    /// resolving would surface as "unsupported WinAPI call" at run time.
    #[test]
    fn extended_com_stops_trap_and_resolve_to_their_library() {
        use wie_winapi::port::{COM_EXT_BASE, COM_EXT_SIZE, EXT_COM_D3D11_BASE, encode_ext_com};

        let window = crate::memory::DEFAULT_LAYOUT.fake_api;
        assert_eq!(
            window.base, COM_EXT_BASE,
            "the host-stop range starts at the extended-COM base"
        );
        assert!(
            window.contains(COM_EXT_BASE),
            "the extended window is inside the host-stop range, so its calls trap"
        );
        assert!(
            window.contains(COM_EXT_BASE + COM_EXT_SIZE as u64 - 16),
            "the last extended slot traps too"
        );
        assert!(
            crate::memory::DEFAULT_LAYOUT.fake_api_end() >= COM_EXT_BASE + COM_EXT_SIZE as u64 - 1,
            "the installed hook range covers the whole extended window"
        );

        let soft = SoftApiTable::default();
        // Slot 3 is QueryInterface on every interface, so it is the case that
        // proves the name carries the interface id.
        let va = encode_ext_com(EXT_COM_D3D11_BASE, 3);
        let resolved = resolve_fake_api_at(va, &soft).expect("an extended COM stop must resolve");
        assert_eq!(resolved.library.as_str(), "d3d11.dll");
        assert_eq!(resolved.name.as_str(), "ID3D11_0100::Slot003");
        assert_eq!(
            resolved.winapi_id, None,
            "Tier 5 methods have no dense WinApiId; they dispatch by (library, name)"
        );

        let neighbour = resolve_fake_api_at(encode_ext_com(EXT_COM_D3D11_BASE + 1, 3), &soft)
            .expect("the neighbouring interface resolves too");
        assert_ne!(
            neighbour.name, resolved.name,
            "two interfaces of one family must not share a dispatch name"
        );

        // An id no stack owns is an unresolved stop, not a wrong dispatch.
        assert!(resolve_fake_api_at(encode_ext_com(0x0FFF, 0), &soft).is_none());
        assert!(resolve_fake_api_at(encode_ext_com(0x0000, 0), &soft).is_none());
    }

    /// The dense paths must be untouched by the extended window: exports and
    /// dense COM (host-builtin and D3D9) still resolve exactly as before, and an
    /// address never decodes as both.
    #[test]
    fn extended_com_does_not_change_dense_resolution() {
        use wie_winapi::port::{
            ComIface, ComMethod, EXT_COM_D2D1_BASE, decode_ext_com, encode_export, encode_ext_com,
        };

        let soft = SoftApiTable::default();
        let export = resolve_fake_api_at(encode_export(WinApiId::Kernel32Readfile), &soft)
            .expect("a dense export still resolves");
        assert_eq!(export.winapi_id, Some(WinApiId::Kernel32Readfile));
        assert!(decode_ext_com(encode_export(WinApiId::Kernel32Readfile)).is_none());

        // Iface byte 1 is `IDirect3DDevice9`; slot 57 is `SetRenderState`.
        let device = ComIface::from_byte(1);
        let resolved = resolve_com(device, ComMethod::decode(device, 57))
            .expect("a D3D9 COM stop still resolves");
        assert_eq!(resolved.library.as_str(), "D3D9.dll");
        assert_eq!(resolved.name.as_str(), "IDirect3DDevice9::SetRenderState");

        // …and the extended decoder leaves that same dense address alone.
        let ext = encode_ext_com(EXT_COM_D2D1_BASE, 6);
        assert!(
            decode_fake_va(ext).is_none(),
            "extended slots are not dense"
        );
        assert_eq!(decode_ext_com(ext), Some((EXT_COM_D2D1_BASE, 6)));
    }

    /// `SDL_DIRECTINPUT_ENABLED=0` must stay in the guest environment block.
    ///
    /// SDL2 is the guest that motivated the DirectInput lane, and this hint is
    /// the only thing keeping `SDL_InitSubSystem(SDL_INIT_VIDEO)` off the
    /// DirectInput joystick driver. It is invisible in a diff of the DirectInput
    /// code, so without this guard a well-meaning "let's try the new path"
    /// commit could flip it silently.
    #[test]
    fn sdl_directinput_stays_disabled_in_the_guest_environment() {
        let bytes = build_default_environment_strings_w()
            .expect("the default environment block must build");
        // The block is a run of NUL-terminated UTF-16 strings (dinput.h has
        // nothing to do with it — this is the plain Win32 env block), so split
        // on the NULs rather than stopping at the first one.
        let mut entries: Vec<String> = Vec::new();
        let mut current = String::new();
        for pair in bytes.as_chunks::<2>().0 {
            match char::from_u32(u32::from(u16::from_le_bytes(*pair))) {
                Some('\0') if current.is_empty() => {}
                Some('\0') => {
                    entries.push(std::mem::take(&mut current));
                }
                Some(unit) => current.push(unit),
                None => {}
            }
        }
        assert!(
            entries
                .iter()
                .any(|entry| entry == "SDL_DIRECTINPUT_ENABLED=0"),
            "the default env block must keep SDL_DIRECTINPUT_ENABLED=0; got: {entries:?}"
        );
    }
}
