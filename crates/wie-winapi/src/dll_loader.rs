//! Real DLL loader for WIE: reads PE DLL files from host, maps into guest
//! memory, relocates, resolves imports, calls DllMain.
//!
//! ## Module handle space
//!
//! Real loaded modules use handles starting at `REAL_MODULE_HANDLE_BASE`
//! (above the fake handle range `0x6100_xxxx`). Fake modules (kernel32,
//! user32, etc.) keep their existing handles — the loader skips them.

use foldhash::{HashSet, HashSetExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, bail};
use wie_cpu::CpuEngine;
use wie_pe::rva_to_file_offset;

/// The named exports of a DLL, by lower-case name: offsets from its image base.
///
/// One string and one sorted list, because a program loads tens of thousands.
#[derive(Debug, Clone, Default)]
pub struct ExportNames {
    text: String,
    /// Where each name is in `text`, and the offset.
    names: Vec<(std::ops::Range<u32>, u64)>,
}

impl ExportNames {
    fn text<'a>(text: &'a str, at: &std::ops::Range<u32>) -> &'a str {
        text.get(at.start as usize..at.end as usize).unwrap_or("")
    }

    fn append(&mut self, name: &str) -> std::ops::Range<u32> {
        let start = self.text.len() as u32;
        self.text.push_str(name);
        let end = self.text.len() as u32;
        if let Some(added) = self.text.get_mut(start as usize..) {
            added.make_ascii_lowercase();
        }
        start..end
    }

    /// Of two names that differ in case only, the later one counts.
    fn from_unsorted<'a>(exports: impl Iterator<Item = (&'a str, u64)>) -> Self {
        let mut all = Self::default();
        for (name, offset) in exports {
            let at = all.append(name);
            all.names.push((at, offset));
        }
        let Self { text, names } = &mut all;
        names.reverse();
        names.sort_by(|(a, _), (b, _)| Self::text(text, a).cmp(Self::text(text, b)));
        names.dedup_by(|(a, _), (b, _)| Self::text(text, a) == Self::text(text, b));
        all.text.shrink_to_fit();
        all.names.shrink_to_fit();
        all
    }

    fn find(&self, name: &str) -> std::result::Result<usize, usize> {
        self.names
            .binary_search_by(|(at, _)| Self::text(&self.text, at).cmp(name))
    }

    /// The offset of the export with this lower-case name.
    fn get(&self, name: &str) -> Option<u64> {
        self.names.get(self.find(name).ok()?).map(|&(_, at)| at)
    }

    fn insert(&mut self, name: &str, offset: u64) {
        match self.find(&name.to_ascii_lowercase()) {
            Ok(found) => {
                if let Some(export) = self.names.get_mut(found) {
                    export.1 = offset;
                }
            }
            Err(place) => {
                let at = self.append(name);
                self.names.insert(place, (at, offset));
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&str, u64)> {
        let names = self.names.iter();
        names.map(|(at, offset)| (Self::text(&self.text, at), *offset))
    }
}

/// Parsed export directory contents.
#[derive(Debug, Default)]
pub struct DllExports {
    /// Name → RVA (relative to image_base).
    pub by_name: ExportNames,
    /// RVA by ordinal, from `ordinal_base` on; 0 for none.
    pub by_ordinal: Vec<u64>,
    /// Ordinal base from the export directory.
    pub ordinal_base: u16,
    /// Exports that another module serves.
    pub forwards: Vec<ExportForward>,
}

/// One forwarded export: the PE entry names `module.function` (or
/// `module.#ordinal`) in place of an address.
#[derive(Debug, Clone)]
pub struct ExportForward {
    /// Export name, absent for an ordinal-only export.
    pub name: Option<String>,
    /// Ordinal, already offset by the ordinal base.
    pub ordinal: u16,
    /// The forwarder string.
    pub target: String,
}

/// Windows aligns image bases to 64 KiB.
const ALLOCATION_GRANULARITY: u64 = 0x1_0000;

/// `IMAGE_FILE_RELOCS_STRIPPED`: the image may only load at its preferred base.
const IMAGE_FILE_RELOCS_STRIPPED: u16 = 0x0001;

/// Base address for real loaded module handles and relocated DLL images.
///
/// Dedicated 64-bit DLL arena (`0x0000_6000_0000_0000 .. 0x0000_6FFF_0000_0000`,
/// ~16 TiB), well above low 32-bit regions (stack, TEB/PEB at `0x7EFD_0000`,
/// exe/heap) and strictly below `FAKE_API_BASE` (`0x0000_7000_0000_0000`).
pub const REAL_MODULE_HANDLE_BASE: u64 = 0x0000_6000_0000_0000;

/// Exclusive upper bound of the dedicated DLL VA arena (leaves 4 GiB guard
/// below `FAKE_API_BASE = 0x0000_7000_0000_0000`).
const DLL_VA_ARENA_END: u64 = 0x0000_6FFF_0000_0000;

/// One real loaded DLL module.
#[derive(Debug, Clone)]
pub struct LoadedModule {
    /// Module handle (also the guest base of the module data structure).
    pub handle: u64,
    /// Absolute guest VA where the PE image is mapped.
    pub image_base: u64,
    /// Size of the mapped image (SizeOfImage).
    pub image_size: usize,
    /// Entry point RVA (zero for DLLs with no entry point).
    pub entry_rva: u64,
    /// Module base name for diagnostics ("user32.dll").
    pub name: String,
    /// Full guest path used to load the module.
    pub guest_path: String,
    /// Host filesystem path where the DLL was found.
    pub host_path: std::path::PathBuf,
    /// Reference count (LoadLibrary increments, FreeLibrary decrements).
    pub ref_count: u64,
    /// Pinned against `FreeLibrary`: the module is a static (IAT) dependency
    /// of the exe, so its image must stay mapped for the process lifetime
    /// (the exe's IAT slots point into it). `FreeLibrary` succeeds but never
    /// unloads such a module.
    pub static_dependency: bool,
    /// Parsed export directory: name → RVA (relative to image_base).
    exports_by_name: ExportNames,
    /// RVA by ordinal, from `ordinal_base` on; 0 for none.
    exports_by_ordinal: Vec<u64>,
    /// Ordinal base from the export directory.
    ordinal_base: u16,
    /// Parsed `RT_DIALOG` templates from the module's `.rsrc` section
    /// (best-effort; empty when the module has none). Dialog machinery
    /// (DialogBoxParam) resolves an `hInstance`+id against this list.
    pub dialogs: Vec<wie_pe::resources::DialogTemplate>,
}

impl LoadedModule {
    /// Look up an export by name, returning the absolute guest VA.
    ///
    /// Exports are stored with lowercase keys (Windows PE convention). A
    /// by-ordinal import carries no name, so the PE readers spell it
    /// `ORDINAL <n>` (decimal in [`crate::dll_loader`], `0x`-prefixed hex from
    /// the delay-load thunk); that spelling resolves through the ordinal table
    /// instead. Wine's `comdlg32` imports the shell32 PIDL helpers this way, so
    /// without it those slots keep the soft placeholder and stop the guest.
    pub fn get_export_va(&self, name: &str) -> Option<u64> {
        if let Some(ordinal) = ordinal_export_name(name) {
            return self.get_export_va_by_ordinal(ordinal);
        }
        let rva = if name.len() <= 128 && name.is_ascii() {
            let mut buf = [0u8; 128];
            for (dst, src) in buf.iter_mut().zip(name.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            let key = core::str::from_utf8(&buf[..name.len()]).ok()?;
            self.exports_by_name.get(key)?
        } else {
            self.exports_by_name.get(&name.to_ascii_lowercase())?
        };
        // RVA 0 indicates a forwarder or unsupported export.
        if rva == 0 {
            return None;
        }
        Some(self.image_base.wrapping_add(rva))
    }

    /// Look up an export by ordinal, returning the absolute guest VA.
    pub fn get_export_va_by_ordinal(&self, ordinal: u16) -> Option<u64> {
        let index = usize::from(ordinal.wrapping_sub(self.ordinal_base));
        let rva = self.exports_by_ordinal.get(index).copied()?;
        if rva == 0 {
            return None;
        }
        Some(self.image_base.wrapping_add(rva))
    }

    /// The name of the export at `va` when a host handler serves it.
    ///
    /// Host exports are keyed by name, but import libraries may bind by ordinal
    /// (`comctl32.lib` does for `TaskDialogIndirect`).
    pub(crate) fn host_export_at(&self, va: u64) -> Option<&str> {
        self.exports_by_name
            .iter()
            .filter(|(_, rva)| self.image_base.wrapping_add(*rva) == va)
            .map(|(name, _)| name)
            .find(|name| crate::host_exports::is_host_export(&self.name, name))
    }
}

/// The ordinal an `ORDINAL <n>` export-lookup name spells, in either
/// spelling the PE readers produce (decimal, or `0x`-prefixed hex).
fn ordinal_export_name(name: &str) -> Option<u16> {
    const PREFIX: usize = "ordinal ".len();
    if !name.get(..PREFIX)?.eq_ignore_ascii_case("ordinal ") {
        return None;
    }
    let digits = name.get(PREFIX..)?.trim();
    match digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        Some(hex) => u16::from_str_radix(hex, 16).ok(),
        None => digits.parse().ok(),
    }
}

/// One statically-loaded guest DLL awaiting `DllMain(PROCESS_ATTACH)` before
/// the exe entry point runs.
///
/// Windows calls each static dependency's `DllMain` in load order (dependencies
/// before dependents); the session pump executes the recorded calls and treats
/// a `FALSE` result as a failed process init.
#[derive(Debug, Clone)]
pub struct StaticDllMain {
    /// Guest image base.
    pub image_base: u64,
    /// Entry point RVA (nonzero — modules without `DllMain` are not recorded).
    pub entry_rva: u64,
    /// First argument: `hinstDLL`, or the class name of a
    /// [`crate::dll_lifecycle::queue_attach`] class registration.
    pub first_arg: u64,
    /// Module base name for the failure diagnostic ("sdl2.dll").
    pub name: String,
}

/// Read a u32 from a slice at a given offset (little-endian).
/// Caller MUST verify `off + 4 <= buf.len()`.
fn read_u32_le(slice: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([slice[at], slice[at + 1], slice[at + 2], slice[at + 3]])
}

/// Read a u16 from a slice at a given offset (little-endian).
/// Caller MUST verify `off + 2 <= buf.len()`.
fn read_u16_le(slice: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([slice[at], slice[at + 1]])
}

/// Read an i32 from a slice at a given offset (little-endian).
/// Caller MUST verify `off + 4 <= buf.len()`.
fn read_i32_le(slice: &[u8], at: usize) -> i32 {
    i32::from_le_bytes([slice[at], slice[at + 1], slice[at + 2], slice[at + 3]])
}

/// Read an i64 from a slice at a given offset (little-endian).
/// Caller MUST verify `off + 8 <= buf.len()`.
fn read_i64_le(slice: &[u8], at: usize) -> i64 {
    i64::from_le_bytes([
        slice[at],
        slice[at + 1],
        slice[at + 2],
        slice[at + 3],
        slice[at + 4],
        slice[at + 5],
        slice[at + 6],
        slice[at + 7],
    ])
}

/// Parse the export directory of a parsed PE image.
///
/// Returns `DllExports::default()` when the image has no export directory.
/// Export names are lowercased for case-insensitive lookup.
///
/// `pe_bytes` must be the raw file bytes (not the mapped image).
pub fn parse_dll_exports(pe: &goblin::pe::PE<'_>, pe_bytes: &[u8]) -> Result<DllExports> {
    let header = pe
        .header
        .optional_header
        .as_ref()
        .context("no optional header")?;
    let data_dirs = &header.data_directories;
    let Some(export_dir) = data_dirs.get_export_table() else {
        return Ok(DllExports::default());
    };

    if export_dir.virtual_address == 0 {
        return Ok(DllExports::default());
    }

    // Read the export directory table from the file.
    let export_rva = export_dir.virtual_address;
    let export_offset = rva_to_file_offset(pe, export_rva)
        .with_context(|| format!("export dir RVA {export_rva:#x} outside file"))?;

    // Parse the IMAGE_EXPORT_DIRECTORY (40 bytes total).
    let export_slice = pe_bytes.get(export_offset..).unwrap_or(&[]);

    // Read fields manually from the IMAGE_EXPORT_DIRECTORY structure (Win64).
    // Layout (all little-endian, from ntimage.h / MSDN):
    //   +0x00: u32 Characteristics (reserved)
    //   +0x04: u32 TimeDateStamp
    //   +0x08: u16 MajorVersion
    //   +0x0a: u16 MinorVersion
    //   +0x0c: u32 Name (RVA of DLL name)
    //   +0x10: u32 Base (ordinal base)
    //   +0x14: u32 NumberOfFunctions
    //   +0x18: u32 NumberOfNames
    //   +0x1c: u32 AddressOfFunctions (RVA of export address table)
    //   +0x20: u32 AddressOfNames (RVA of name pointer table)
    //   +0x24: u32 AddressOfNameOrdinals (RVA of ordinal table)
    if export_slice.len() < 40 {
        bail!("export directory too short: {} bytes", export_slice.len());
    }

    let _name_rva = read_u32_le(export_slice, 0x0c);
    let ordinal_base = read_u32_le(export_slice, 0x10);
    let number_of_functions = read_u32_le(export_slice, 0x14);
    let number_of_names = read_u32_le(export_slice, 0x18);
    let address_table_rva = read_u32_le(export_slice, 0x1c);
    let name_pointer_rva = read_u32_le(export_slice, 0x20);
    let ordinal_table_rva = read_u32_le(export_slice, 0x24);

    let num_functions = usize::try_from(number_of_functions).unwrap_or(0);
    let num_names = usize::try_from(number_of_names).unwrap_or(0);

    let mut names = Vec::with_capacity(num_names);

    // Compute the export directory's RVA range to detect forwarders.
    // A forwarder has an RVA that points into the export directory itself
    // (where the forwarder string lives). The address maps are zeroed for
    // those; `forwards` records them for the loader to resolve.
    let export_dir_end = u64::from(export_rva).saturating_add(u64::from(export_dir.size));

    // Build the address table in host memory by reading 4-byte RVA entries
    // from the file (each entry is an RVA or 0 for unused/forwarder).
    let address_table: Vec<u64> = (0..num_functions)
        .map(|i| {
            let entry_index = u32::try_from(i).unwrap_or(0);
            let entry_file_off = rva_to_file_offset(
                pe,
                address_table_rva.wrapping_add(entry_index.wrapping_mul(4)),
            )
            .ok();
            match entry_file_off {
                Some(off) if off.saturating_add(4) <= pe_bytes.len() => {
                    u64::from(read_u32_le(pe_bytes, off))
                }
                _ => 0,
            }
        })
        .collect();
    let is_forward = |rva: u64| rva >= u64::from(export_rva) && rva < export_dir_end;
    let forward_target = |index: usize| {
        let rva = address_table
            .get(index)
            .copied()
            .filter(|&rva| is_forward(rva))?;
        let offset = rva_to_file_offset(pe, u32::try_from(rva).ok()?).ok()?;
        let text = pe_bytes.get(offset..)?;
        let end = text.iter().position(|&byte| byte == 0)?;
        std::str::from_utf8(text.get(..end)?)
            .ok()
            .map(str::to_owned)
    };
    let mut forwards = Vec::new();

    // Read name-pointer table entries.
    for i in 0..num_names {
        let entry_index = u32::try_from(i).unwrap_or(0);
        // Read ordinal entry: AddressOfNameOrdinals is an array of u16.
        let ordinal_file_off = rva_to_file_offset(
            pe,
            ordinal_table_rva.wrapping_add(entry_index.wrapping_mul(2)),
        )
        .ok();
        let name_ptr_file_off = rva_to_file_offset(
            pe,
            name_pointer_rva.wrapping_add(entry_index.wrapping_mul(4)),
        )
        .ok();

        if let (Some(ord_off), Some(np_off)) = (ordinal_file_off, name_ptr_file_off) {
            if ord_off.saturating_add(2) > pe_bytes.len()
                || np_off.saturating_add(4) > pe_bytes.len()
            {
                continue;
            }
            let name_rva = u64::from(read_u32_le(pe_bytes, np_off));
            let ordinal_idx = read_u16_le(pe_bytes, ord_off);

            let ordinal = u16::try_from(ordinal_base)
                .unwrap_or(0)
                .wrapping_add(ordinal_idx);
            let address = address_table
                .get(usize::from(ordinal_idx))
                .copied()
                .unwrap_or(0);
            let function_rva = if is_forward(address) { 0 } else { address };

            // Read the export name (C string at name_rva in file).
            if let Ok(name_off) = rva_to_file_offset(pe, u32::try_from(name_rva).unwrap_or(0)) {
                let name_slice = pe_bytes.get(name_off..).unwrap_or(&[]);
                let end = name_slice.iter().position(|&b| b == 0).unwrap_or(0);
                let name_bytes = name_slice.get(..end).unwrap_or(&[]);
                if !name_bytes.is_empty()
                    && let Ok(name) = std::str::from_utf8(name_bytes)
                {
                    if let Some(target) = forward_target(usize::from(ordinal_idx)) {
                        forwards.push(ExportForward {
                            name: Some(name.to_owned()),
                            ordinal,
                            target,
                        });
                    }
                    // Forwarders and unused slots are 0 and excluded here.
                    if function_rva != 0 {
                        names.push((name, function_rva));
                    }
                }
            }
        }
    }

    // The ordinals cover EVERY export, not just the named ones: Wine's
    // `comctl32.dll` exports its MRU entry points (`#151`–`#157`, the ones
    // `SHAddToRecentDocs` delay-loads) by ordinal alone, and an ordinal import
    // must resolve against them. Forwarders are stored with RVA 0 and handled
    // separately.
    let by_ordinal = address_table
        .iter()
        .map(|&address| if is_forward(address) { 0 } else { address })
        .collect();

    Ok(DllExports {
        by_name: ExportNames::from_unsorted(names.into_iter()),
        by_ordinal,
        ordinal_base: u16::try_from(ordinal_base).unwrap_or(0),
        forwards,
    })
}

/// Map API-sets and debug aliases that have no file of their own to the
/// concrete guest DLL that exports them.
pub(crate) fn crt_alias_target(normalized_name: &str) -> Option<&'static str> {
    if normalized_name == "ucrtbase.dll" {
        return None;
    }
    if normalized_name.starts_with("api-ms-win-crt-") || normalized_name == "ucrtbased.dll" {
        return Some("ucrtbase.dll");
    }
    if normalized_name.starts_with("api-ms-win-core-com-")
        || normalized_name.starts_with("api-ms-win-core-winrt-")
    {
        return Some("combase.dll");
    }
    if normalized_name.starts_with("ext-ms-win-shell32-") {
        return Some("shell32.dll");
    }
    if normalized_name.starts_with("api-ms-win-shcore-") {
        return Some("shcore.dll");
    }
    // The power API set is `powrprof.dll` on Windows. WIE serves its two
    // exports host-side on `ntdll` (they are `NtPowerInformation` in different
    // clothes), so the set has to answer with the module those handlers are
    // keyed on: the aliased name is what `GetProcAddress` resolves against, and
    // a set that cannot be loaded at all is fatal to a delay-load rather than a
    // missing function.
    if normalized_name.starts_with("api-ms-win-power-base-") {
        return Some("ntdll.dll");
    }
    if normalized_name == "bthprops.cpl" {
        return Some("bluetoothapis.dll");
    }
    if normalized_name.starts_with("api-ms-win-shell-") {
        return Some("shell32.dll");
    }
    if normalized_name.starts_with("api-ms-win-core-shlwapi-")
        || normalized_name.starts_with("api-ms-win-downlevel-shlwapi-")
    {
        return Some("shlwapi.dll");
    }
    if normalized_name.starts_with("api-ms-win-downlevel-ole32-") {
        return Some("ole32.dll");
    }
    if normalized_name.starts_with("api-ms-win-downlevel-version-") {
        return Some("version.dll");
    }
    None
}

/// Normalize a DLL name: strip path, lowercase, ensure `.dll` extension unless
/// it already carries another PE module extension (`.ocx`, `.drv`, `.cpl`).
pub(crate) fn normalize_dll_name(name: &str) -> String {
    let clean = name.trim().trim_matches('"');
    let basename = clean
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(clean)
        .to_ascii_lowercase();
    let has_pe_ext = std::path::Path::new(&basename)
        .extension()
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("dll")
                || ext.eq_ignore_ascii_case("ocx")
                || ext.eq_ignore_ascii_case("drv")
                || ext.eq_ignore_ascii_case("cpl")
        });
    if !has_pe_ext {
        format!("{basename}.dll")
    } else {
        basename
    }
}

/// Build the list of directories to search for a DLL, in order.
///
/// Standard Windows search order (subset):
/// 1. Application directory (directory of the main module)
/// 2. System directory (C:\Windows\System32)
/// 3. Windows directory (C:\Windows)
/// 4. Current directory
///
/// Each guest directory is resolved to a host path via the volume config.
/// The directory part of a **guest** path.
///
/// `std::path::Path::parent` looks tempting and is wrong here: these are Windows
/// paths, and on the host a backslash is an ordinary character, so
/// `Path::new("C:\\App\\game.exe").parent()` is the empty path and the
/// application directory silently drops out of the search order. That is what a
/// failing test showed — the list held only `System32` and `Windows`, and DLLs
/// beside the executable were found only by the last-resort host fallback.
fn guest_parent_dir(path: &str) -> Option<&str> {
    let clean = path.trim().trim_matches('"');
    let separator_index = clean.rfind(['\\', '/'])?;
    Some(&clean[..separator_index])
}

fn search_directories(
    main_module_path: &str,
    volumes: &crate::vfs::VolumeConfig,
) -> Vec<std::path::PathBuf> {
    use crate::vfs::guest_path_to_host;

    let mut dirs: Vec<std::path::PathBuf> = Vec::new();

    let mut push_if_new = |path: std::path::PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };

    // 1. Application directory.
    if let Some(parent) = guest_parent_dir(main_module_path)
        && let Some(map) = guest_path_to_host(volumes, parent)
    {
        push_if_new(map.host);
    }

    // 2. System directory (C:\Windows\System32).
    if let Some(map) = guest_path_to_host(volumes, crate::vfs::GUEST_SYSTEM_DIR) {
        push_if_new(map.host);
    }

    // 3. Windows directory (C:\Windows).
    if let Some(map) = guest_path_to_host(volumes, crate::vfs::GUEST_WINDOWS_DIR) {
        push_if_new(map.host);
    }

    // 4. Current directory (same as app dir, may already be added).
    if let Some(parent) = guest_parent_dir(main_module_path)
        && let Some(map) = guest_path_to_host(volumes, parent)
    {
        push_if_new(map.host);
    }

    dirs
}

/// What [`search_directories_cached`]'s answer depends on.
///
/// Every input `search_directories` reads: the executable's guest path and both
/// volume roots (the `C:` root falls back to the global app-data bottle, which
/// is process-constant).
type SearchDirsKey = (String, Option<PathBuf>, Option<PathBuf>);

/// The last computed search-directory list and the key it was computed for.
///
/// # What this does and does not cache
///
/// It caches **the question, never the answer**: which directories the search
/// order visits for a given bottle and executable, never whether a given DLL
/// exists in them. Every `resolve_dll_path` call still stats every candidate, so
/// a file the guest creates is found by its very next `LoadLibrary` — the
/// guest's entitlement to change what the search order finds is untouched. That
/// distinction is what makes caching here safe when caching a *handle* would
/// not be.
///
/// It is worth doing because the cost was surprising: attribution put 93 % of
/// `LoadLibraryW`'s 69 µs on rebuilding this four-element list (64 µs a call,
/// 15 618 calls in 90 s), against 1.4 µs for each candidate `is_file()`.
static SEARCH_DIRS_CACHE: Mutex<Option<(SearchDirsKey, Arc<Vec<PathBuf>>)>> = Mutex::new(None);

/// [`search_directories`], memoised on its full input.
fn search_directories_cached(
    main_module_path: &str,
    volumes: &crate::vfs::VolumeConfig,
) -> Arc<Vec<PathBuf>> {
    let Ok(mut cache) = SEARCH_DIRS_CACHE.lock() else {
        // A poisoned cache must not fail the call: recompute and move on.
        return Arc::new(search_directories(main_module_path, volumes));
    };
    // Compare against the stored key without building a new one: allocating the
    // key here would put back three allocations per call, and allocations are
    // most of what this stage is. A new key is only built on a miss.
    if let Some((cached_key, dirs)) = cache.as_ref()
        && cached_key.0 == main_module_path
        && cached_key.1 == volumes.bottle_root
        && cached_key.2 == volumes.drive_d_root
    {
        return Arc::clone(dirs);
    }
    let dirs = Arc::new(search_directories(main_module_path, volumes));
    *cache = Some((
        (
            main_module_path.to_owned(),
            volumes.bottle_root.clone(),
            volumes.drive_d_root.clone(),
        ),
        Arc::clone(&dirs),
    ));
    dirs
}

/// [`resolve_dll_path`] for the running process, with its activation
/// context applied: a manifest that depends on Common Controls 6 sends
/// `comctl32.dll` to the side-by-side copy, as Windows and Wine do — only that
/// one exports `TaskDialog`/`TaskDialogIndirect`. Without the copy in the
/// bottle the normal search runs.
pub fn resolve_process_dll_path(
    state: &crate::WinApiState,
    dll_name: &str,
) -> Option<std::path::PathBuf> {
    let search = |name: &str| {
        resolve_dll_path(
            name,
            &state.process.main_module_path,
            &state.file_io.volumes,
            state.process.main_module_host_dir.as_deref(),
        )
    };
    if state.process.common_controls_v6 && normalize_dll_name(dll_name) == "comctl32.dll" {
        let side_by_side = format!(
            "C:\\windows\\WinSxS\\{}\\comctl32.dll",
            crate::vfs::COMCTL32_V6_ASSEMBLY
        );
        if let Some(host) = search(&side_by_side) {
            return Some(host);
        }
    }
    search(dll_name).or_else(|| {
        let set = state.module_state.dll_directory.iter();
        let added = set.chain(state.module_state.dll_directories.iter().flatten());
        added
            .filter(|_| !dll_name.contains(['\\', '/', ':']))
            .find_map(|directory| search(&format!("{directory}\\{dll_name}")))
    })
}

/// The guest path of a DLL that lies in one of the folders the program added to
/// the search.
pub(crate) fn loaded_from(state: &crate::WinApiState, host: &std::path::Path) -> Option<String> {
    let set = state.module_state.dll_directory.iter();
    let mut added = set.chain(state.module_state.dll_directories.iter().flatten());
    let name = host.file_name()?.to_str()?;
    let folder = added.find(|folder| {
        crate::vfs::guest_path_to_host(&state.file_io.volumes, folder)
            .is_some_and(|map| Some(map.host.as_path()) == host.parent())
    })?;
    Some(format!("{}\\{name}", folder.trim_end_matches(['\\', '/'])))
}

/// Search for a DLL file across standard Windows search locations.
///
/// Returns the host path of the best match, or `None` if not found.
///
/// `dll_name` is the name as passed by the guest (e.g. "myplugin.dll"
/// or "C:\\App\\lib.dll" or just "sqlite3").
pub fn resolve_dll_path(
    dll_name: &str,
    main_module_path: &str,
    volumes: &crate::vfs::VolumeConfig,
    main_module_host_dir: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let clean = dll_name.trim().trim_matches('"');
    if clean.is_empty() {
        return None;
    }

    let search_name = normalize_dll_name(clean);

    // If the name contains a path separator or drive letter, resolve it directly.
    if clean.contains('\\') || clean.contains('/') || clean.contains(':') {
        // Try direct guest-path resolution.
        if let Some(map) = crate::vfs::guest_path_to_host(volumes, clean)
            && map.host.is_file()
        {
            return Some(map.host);
        }
        // Check if the clean path already ends with the target name
        // (case-insensitive to handle e.g. "LIB.DLL" → "lib.dll").
        if clean.to_ascii_lowercase().ends_with(&search_name) {
            return None;
        }
        // Try appending .dll to the original path.
        let with_ext = format!("{clean}.dll");
        if let Some(map) = crate::vfs::guest_path_to_host(volumes, &with_ext)
            && map.host.is_file()
        {
            return Some(map.host);
        }
        return None;
    }

    // Search standard locations.
    let dirs = crate::kernel32::load_stages::timed_search_dirs(|| {
        search_directories_cached(main_module_path, volumes)
    });
    for dir in dirs.iter() {
        let candidate = dir.join(&search_name);
        if crate::kernel32::load_stages::timed_probe(|| candidate.is_file()) {
            return Some(candidate);
        }
    }

    // Fallback: search the host directory of the main executable directly.
    // This handles micro-exes and other scenarios without a bottle root.
    if let Some(host_dir) = main_module_host_dir {
        let candidate = host_dir.join(&search_name);
        if crate::kernel32::load_stages::timed_probe(|| candidate.is_file()) {
            return Some(candidate);
        }
    }

    // Windows API-set / CRT forwarding: `api-ms-win-crt-*.dll`, `msvcrt.dll`,
    // `vcruntime140*.dll`, etc. resolve to `ucrtbase.dll` when not present
    // under their own name.
    if let Some(alias) = crt_alias_target(&search_name) {
        for dir in dirs.iter() {
            let candidate = dir.join(alias);
            if crate::kernel32::load_stages::timed_probe(|| candidate.is_file()) {
                return Some(candidate);
            }
        }
    }

    // The pre-run fetch covers import tables only; a runtime DLL reached
    // through LoadLibrary alone can still be missing from the cache.
    // Warn once per DLL name so polling loops (e.g. SDL/gamepad probing hid/xinput)
    // do not spam the log infinitely.
    if let Some(dll) = crate::vfs::managed_guest_dll(&search_name) {
        if record_missing_guest_dll_warning(dll.name) {
            tracing::warn!(
                "{} not cached (dynamic LoadLibrary) — run `wie dlls fetch {}` if needed",
                dll.name,
                dll.name
            );
        } else {
            tracing::debug!("{} not cached (dynamic LoadLibrary)", dll.name);
        }
    }
    None
}

/// Record a missing managed guest DLL name and return `true` only on the first
/// occurrence in this process.
fn record_missing_guest_dll_warning(name: &'static str) -> bool {
    static WARNED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let set = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(name)
}

/// Apply PE base relocations when a DLL is loaded at a different base than
/// its preferred ImageBase.
///
/// `pe_bytes` is the raw file bytes: both the relocation directory and the
/// original slot values come from file offsets, so no part of the loaded image
/// has to be read back. `image_len` is the mapped `SizeOfImage`; a fixup that
/// falls past it is dropped, because a malformed file must not patch memory
/// outside its own image. `patch` receives each relocated slot — 4 or 8 bytes
/// at an image offset — and writes it wherever the image lives.
///
/// `delta` = actual_base - preferred_base. Zero means no relocation needed.
///
/// ## Supported relocation types (PE64/x64)
/// - `IMAGE_REL_BASED_ABSOLUTE` (0): no-op alignment padding
/// - `IMAGE_REL_BASED_HIGHLOW` (3): 4-byte delta (PE32 / x86)
/// - `IMAGE_REL_BASED_DIR64` (10): 8-byte delta (x64 native)
///
/// All other types return an error (unsupported).
pub fn apply_relocations(
    pe: &goblin::pe::PE<'_>,
    pe_bytes: &[u8],
    image_len: usize,
    delta: i64,
    patch: &mut dyn FnMut(usize, &[u8]) -> Result<()>,
) -> Result<()> {
    if delta == 0 {
        return Ok(()); // Loaded at preferred base — no relocation needed.
    }

    // Locate the base relocation directory (.reloc).
    let Some(header) = pe.header.optional_header.as_ref() else {
        bail!("no optional header for relocation processing");
    };
    let reloc_dir = header
        .data_directories
        .get_base_relocation_table()
        .filter(|dir| dir.virtual_address != 0 && dir.size != 0);
    let Some(reloc_dir) = reloc_dir else {
        // An absent or empty relocation directory means 0 fixups: an image
        // whose code and data are all RIP-relative needs none, so the linker
        // emits no `.reloc` and leaves IMAGE_FILE_RELOCS_STRIPPED clear — the
        // image *is* relocatable, there is simply nothing to patch. A stripped
        // image is the one that has to stay at its preferred base.
        if pe.header.coff_header.characteristics & IMAGE_FILE_RELOCS_STRIPPED != 0 {
            bail!("DLL has relocations stripped; cannot load at a different base");
        }
        return Ok(());
    };

    // Map the relocation data from file offsets.
    let reloc_offset = rva_to_file_offset(pe, reloc_dir.virtual_address)
        .context("relocation table RVA outside file")?;
    let reloc_size =
        usize::try_from(reloc_dir.size).context("relocation size does not fit usize")?;
    let reloc_data = pe_bytes
        .get(reloc_offset..)
        .and_then(|data| data.get(..reloc_size))
        .context("relocation data extends beyond file")?;

    let mut offset = 0_usize;

    loop {
        if offset.saturating_add(8) > reloc_data.len() {
            break;
        }

        let page_rva = read_u32_le(reloc_data, offset);
        let block_size = read_u32_le(reloc_data, offset.wrapping_add(4));
        let block_size_usize = usize::try_from(block_size).unwrap_or(0);

        if block_size_usize == 0 {
            break;
        }
        if block_size_usize < 8 {
            bail!("invalid relocation block size: {block_size_usize}");
        }

        let entry_count = (block_size_usize - 8) / 2;
        let entries_base = offset.wrapping_add(8);

        let entries = reloc_data.get(entries_base..).unwrap_or(&[]);
        // The old loop bailed when the first entry could not even start within
        // the data (a block declared exactly at the end). An empty tail must
        // keep bailing — not silently skip the block.
        if entries.is_empty() && entry_count > 0 {
            bail!("relocation entry at offset {entries_base:#x} exceeds block data");
        }
        for (i, chunk) in entries.chunks(2).take(entry_count).enumerate() {
            // A short chunk means the block's last entry overruns the
            // relocation data — the same condition the old per-entry bounds
            // check `entry_off + 2 > len` bailed on.
            if chunk.len() != 2 {
                bail!(
                    "relocation entry at offset {:#x} exceeds block data",
                    entries_base.wrapping_add(i.wrapping_mul(2))
                );
            }
            let entry = u16::from_le_bytes([
                chunk.first().copied().unwrap_or(0),
                chunk.get(1).copied().unwrap_or(0),
            ]);
            let type_ = entry >> 12;
            let rva_offset = u32::from(entry & 0x0fff);
            let target_rva = page_rva.wrapping_add(rva_offset);

            match type_ {
                0 => {
                    // IMAGE_REL_BASED_ABSOLUTE — no-op alignment padding.
                }
                3 => {
                    // IMAGE_REL_BASED_HIGHLOW — 32-bit delta (4-byte field).
                    let Ok(target_file_off) = rva_to_file_offset(pe, target_rva) else {
                        continue;
                    };
                    if target_file_off.saturating_add(4) > pe_bytes.len() {
                        continue;
                    }
                    let original = read_i32_le(pe_bytes, target_file_off);
                    let adjusted = original.wrapping_add(i32::try_from(delta).unwrap_or(0));
                    let image_off = usize::try_from(target_rva).unwrap_or(0);
                    if image_off.saturating_add(4) > image_len {
                        continue;
                    }
                    patch(image_off, &adjusted.to_le_bytes())?;
                }
                10 => {
                    // IMAGE_REL_BASED_DIR64 — 64-bit delta (8-byte field).
                    let Ok(target_file_off) = rva_to_file_offset(pe, target_rva) else {
                        continue;
                    };
                    if target_file_off.saturating_add(8) > pe_bytes.len() {
                        continue;
                    }
                    let original = read_i64_le(pe_bytes, target_file_off);
                    let adjusted = original.wrapping_add(delta);
                    let image_off = usize::try_from(target_rva).unwrap_or(0);
                    if image_off.saturating_add(8) > image_len {
                        continue;
                    }
                    patch(image_off, &adjusted.to_le_bytes())?;
                }
                _ => {
                    bail!("unsupported relocation type {type_} at RVA {target_rva:#x}");
                }
            }
        }

        offset = offset.wrapping_add(block_size_usize);
        if offset >= reloc_data.len() {
            break;
        }
    }

    Ok(())
}

/// The guest page the last fixups were on, patched here and written back whole:
/// a page has up to 512 of them, one behind the other.
#[derive(Default)]
struct PatchedPage {
    start: u64,
    /// Empty until the first fixup.
    bytes: Vec<u8>,
}

impl PatchedPage {
    fn patch(
        &mut self,
        engine: &mut dyn CpuEngine,
        va: u64,
        slot: &[u8],
    ) -> std::result::Result<(), wie_cpu::CpuError> {
        let at = (va % PAGE_SIZE) as usize;
        if self.bytes.is_empty() || self.start != va - at as u64 {
            self.write_back(engine)?;
            self.start = va - at as u64;
            self.bytes.resize(PAGE_SIZE as usize, 0);
            engine.mem_read(self.start, &mut self.bytes)?;
        }
        if let Some(place) = self.bytes.get_mut(at..at + slot.len()) {
            place.copy_from_slice(slot);
            return Ok(());
        }
        // It goes on behind the page.
        self.write_back(engine)?;
        engine.mem_write(va, slot)
    }

    fn write_back(
        &mut self,
        engine: &mut dyn CpuEngine,
    ) -> std::result::Result<(), wie_cpu::CpuError> {
        if !self.bytes.is_empty() {
            engine.mem_write(self.start, &self.bytes)?;
            self.bytes.clear();
        }
        Ok(())
    }
}

/// Result of loading a DLL into guest memory.
#[derive(Debug)]
pub struct DllLoadResult {
    /// The name the module is registered under, in `loaded_modules`.
    pub name: String,
    /// Module handle.
    pub handle: u64,
    /// Entry point RVA (zero for DLLs with no entry point).
    pub entry_rva: u64,
    /// Guest image base where the DLL was mapped.
    pub image_base: u64,
    /// Names of DLLs this module depends on (for recursive loading).
    pub dependencies: Vec<String>,
    /// Exports still to be resolved by [`bind_forwards`].
    pub forwards: Vec<ExportForward>,
    /// Section map plan with final protects, as applied to the loaded image.
    ///
    /// Callers that patch IAT slots after [`load_dll`] returns (static
    /// guest-DLL imports) must relax the slot pages, then restore them from
    /// this plan — see [`bind_guest_imports`], which restores only the span it
    /// relaxed.
    pub map_plan: wie_pe::PeMapPlan,
}

/// Guest page size: the granule `VirtualProtect` works in.
const PAGE_SIZE: u64 = 0x1000;

/// Page-aligned `(first_page, last_page, protect)` entries a plan resolves to,
/// in apply order: the headers first, then each section, so a section that
/// overlaps the header pages wins.
fn plan_protect_entries(plan: &wie_pe::PeMapPlan) -> Vec<(u64, u64, u32)> {
    let headers = std::iter::once((
        0,
        u64::from(plan.header_size),
        wie_pe::PeMapPlan::header_protect(),
    ));
    let sections = plan.sections.iter().map(|sec| {
        (
            u64::from(sec.va),
            u64::from(sec.virtual_size),
            sec.final_protect,
        )
    });
    headers
        .chain(sections)
        .filter_map(|(rva, len, protect)| {
            wie_pe::page_align_image_range(rva, len, plan.size_of_image)
                .map(|(start, end)| (start / PAGE_SIZE, end / PAGE_SIZE, protect))
        })
        .collect()
}

/// The `(va, len, protect)` `VirtualProtect` runs a plan resolves to over the
/// image-relative pages `[first_page, last_page)` of an image mapped at
/// `image_base`.
///
/// Every page takes the protect of the last entry covering it — the headers'
/// `PAGE_READONLY` or the section's characteristics-derived protect. A page no
/// entry covers (a hole in the section layout, or the tail of `SizeOfImage`) is
/// `PAGE_NOACCESS`, so `VirtualQuery` still sees image space there. Neighbouring
/// pages that agree coalesce into one run.
///
/// Derived per page on purpose. The earlier shape protected the whole image
/// `PAGE_NOACCESS` first and then re-protected the headers and sections, which
/// reached this same end state by unmapping and remapping every valid page of
/// the image — a redundant stage-1 flush per page in the VM backend.
fn image_protect_runs(
    plan: &wie_pe::PeMapPlan,
    image_base: u64,
    first_page: u64,
    last_page: u64,
) -> Vec<(u64, usize, u32)> {
    let image_pages = plan.size_of_image.div_ceil(PAGE_SIZE);
    let last = last_page.min(image_pages);
    let first = first_page.min(last);
    let Ok(page_count) = usize::try_from(last - first) else {
        return Vec::new();
    };
    let mut protects = vec![wie_cpu::protect::PAGE_NOACCESS; page_count];
    for (entry_first, entry_last, protect) in plan_protect_entries(plan) {
        let lo = entry_first.max(first);
        let hi = entry_last.min(last);
        if hi <= lo {
            continue;
        }
        let (Ok(lo), Ok(hi)) = (
            usize::try_from(lo.saturating_sub(first)),
            usize::try_from(hi.saturating_sub(first)),
        ) else {
            continue;
        };
        if let Some(pages) = protects.get_mut(lo..hi) {
            pages.fill(protect);
        }
    }

    let mut runs = Vec::new();
    let mut page = 0;
    while let Some(&protect) = protects.get(page) {
        let mut end = page + 1;
        while protects.get(end).is_some_and(|next| *next == protect) {
            end += 1;
        }
        let Ok(pages) = u64::try_from(end - page) else {
            break;
        };
        let Ok(len) = usize::try_from(pages * PAGE_SIZE) else {
            break;
        };
        let Ok(offset) = u64::try_from(page) else {
            break;
        };
        let va = image_base.saturating_add(first.saturating_add(offset).saturating_mul(PAGE_SIZE));
        runs.push((va, len, protect));
        page = end;
    }
    runs
}

/// Apply the plan's protects over the image-relative pages
/// `[first_page, last_page)`.
fn apply_image_protects(
    engine: &mut dyn CpuEngine,
    plan: &wie_pe::PeMapPlan,
    image_base: u64,
    first_page: u64,
    last_page: u64,
) -> Result<()> {
    for (va, len, protect) in image_protect_runs(plan, image_base, first_page, last_page) {
        engine
            .virtual_protect(va, len, protect)
            .with_context(|| format!("image protect {va:#x}+{len:#x} (protect {protect:#x})"))?;
    }
    Ok(())
}

/// Apply PE section-level page protections from a map plan at a given base.
///
/// Shared by `wie-runtime::session` (main PE image) and this loader (guest
/// DLLs): headers → RO, each section → characteristics-derived protect, and only
/// the gap pages → `PAGE_NOACCESS`. `image_base` is explicit because a DLL may
/// load at an alternative base (the plan holds the preferred base).
pub fn apply_pe_section_protects(
    engine: &mut dyn CpuEngine,
    plan: &wie_pe::PeMapPlan,
    image_base: u64,
) -> Result<()> {
    if plan.size_of_image == 0 {
        return Ok(());
    }
    let pages = plan.size_of_image.div_ceil(PAGE_SIZE);
    apply_image_protects(engine, plan, image_base, 0, pages)
}

/// Restore the plan's protects over the single span a caller relaxed.
///
/// The span is rounded outwards to page boundaries (the direction
/// `VirtualProtect` itself rounds in) and clamped to the image, so a restore
/// re-protects exactly the pages a load-time protect left in place instead of
/// walking the whole image again.
fn restore_image_span(
    engine: &mut dyn CpuEngine,
    plan: &wie_pe::PeMapPlan,
    image_base: u64,
    span: std::ops::Range<u64>,
) -> Result<()> {
    let (first, last) = span_page_range(plan, image_base, span);
    apply_image_protects(engine, plan, image_base, first, last)
}

/// Image-relative page range a `VirtualProtect` of `span` covers.
fn span_page_range(
    plan: &wie_pe::PeMapPlan,
    image_base: u64,
    span: std::ops::Range<u64>,
) -> (u64, u64) {
    let image_pages = plan.size_of_image.div_ceil(PAGE_SIZE);
    let first = span.start.saturating_sub(image_base) / PAGE_SIZE;
    let last = span
        .end
        .saturating_sub(image_base)
        .div_ceil(PAGE_SIZE)
        .min(image_pages);
    (first.min(last), last)
}

/// Load a PE DLL file from the host path into guest memory.
///
/// ## Steps performed
/// 1. Map and parse the PE DLL file.
/// 2. Generate a unique module handle.
/// 3. Map guest memory for the image (temporary RWX).
/// 4. Copy headers and sections into guest memory.
/// 5. Apply base relocations if loading at a non-preferred address.
/// 6. Resolve imports via the provided callback.
/// 7. Parse exports and build the module descriptor.
/// 8. Apply final section-level page protections.
///
/// `resolve_import` is called for each IAT slot: `(library, name, iat_slot_va)`
/// returns the fake-API VA to write into the slot. The caller (wie-runtime)
/// provides the actual resolution via `SoftApiTable`.
/// Return `true` iff the entire `[base, base + span)` guest VA range is
/// `MEM_FREE` (walking every VAD region intersecting the span).
fn is_va_range_free(engine: &dyn CpuEngine, base: u64, span: u64) -> bool {
    if base == 0 || span == 0 {
        return false;
    }
    let Some(end) = base.checked_add(span) else {
        return false;
    };
    let mut cursor = base;
    while cursor < end {
        let info = engine.virtual_query(cursor);
        if info.state != wie_cpu::MEM_FREE {
            return false;
        }
        let step = info.region_size.max(0x1000);
        match cursor.checked_add(step) {
            Some(next) if next > cursor => cursor = next,
            _ => break,
        }
    }
    true
}

/// Allocate a collision-free, 64 KiB-aligned guest VA for a DLL image of
/// `span` bytes inside `[REAL_MODULE_HANDLE_BASE, DLL_VA_ARENA_END)`.
fn allocate_dll_va(
    engine: &dyn CpuEngine,
    state: &mut crate::WinApiState,
    span: u64,
) -> Result<u64> {
    let mut candidate = state
        .module_state
        .next_module_handle
        .as_u64()
        .max(REAL_MODULE_HANDLE_BASE)
        .next_multiple_of(ALLOCATION_GRANULARITY);
    while let Some(end) = candidate.checked_add(span)
        && end <= DLL_VA_ARENA_END
    {
        if is_va_range_free(engine, candidate, span) {
            state.module_state.next_module_handle = crate::ModuleHandle::from(end);
            return Ok(candidate);
        }
        let info = engine.virtual_query(candidate);
        let skip = info.region_size.max(ALLOCATION_GRANULARITY);
        candidate = candidate
            .saturating_add(skip)
            .next_multiple_of(ALLOCATION_GRANULARITY);
    }
    bail!("exhausted dedicated DLL VA arena ({span:#x} bytes requested)")
}

pub fn load_dll(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    host_path: &std::path::Path,
    guest_path: &str,
    resolve_import: &mut dyn FnMut(&str, &str, u64) -> Result<u64>,
) -> Result<DllLoadResult> {
    // Step 1: Map and parse. The mapping is dropped when this function
    // returns, after the last read of the bytes (the unwind-table install):
    // nothing else keeps the file's contents alive.
    let mut pe_file = crate::image_file::ImageFile::map(host_path)?;
    let widened = wie_pe::assembly_as_pe64(&pe_file);
    if let Some(widened) = widened {
        pe_file = widened.into();
    }
    let pe_bytes: &[u8] = &pe_file;
    let pe = goblin::pe::PE::parse(pe_bytes).context("failed to parse PE DLL")?;

    if !pe.is_64 {
        bail!("expected PE64 DLL, got PE32");
    }

    // One parse feeds identity, the map plan, the imports and the exports:
    // every helper below has a `_from_parsed` form, and the `_from_bytes` ones
    // used to re-parse the same DLL up to four times per load.
    let identity = wie_pe::pe_identity_from_parsed(&pe, host_path, pe_bytes)
        .context("failed to parse PE identity")?;
    let preferred_base = identity.image_base;
    let size_of_image =
        usize::try_from(identity.size_of_image).context("size_of_image does not fit usize")?;
    let entry_rva = identity.entry_rva;

    // Step 2 & 3: Map guest memory. Try preferred base only when the entire
    // `[preferred_base, preferred_base + span)` range is free; otherwise
    // allocate a collision-free 64 KiB-aligned VA in the dedicated 16 TiB
    // DLL arena (`REAL_MODULE_HANDLE_BASE .. DLL_VA_ARENA_END`).
    let span = u64::try_from(size_of_image)
        .context("size_of_image does not fit u64")?
        .max(1)
        .next_multiple_of(ALLOCATION_GRANULARITY);
    // .NET reads an assembly at its handle, and only the arena makes the two one.
    let is_assembly = wie_pe::clr_header_from_parsed(&pe, pe_bytes).is_ok_and(|clr| clr.is_some());
    let preferred_free = !is_assembly
        && preferred_base >= ALLOCATION_GRANULARITY
        && is_va_range_free(engine, preferred_base, span);
    let laid_out = crate::image_layout::find(host_path, &pe_file, size_of_image);
    // Whether the memory has the headers and sections already.
    let map = |engine: &mut dyn CpuEngine, base| -> Result<bool, wie_cpu::CpuError> {
        const ALL: wie_cpu::RwxPerms = wie_cpu::RwxPerms::ALL;
        if let Some(file) = &laid_out
            && engine.mem_map_image_file(base, size_of_image, ALL, file)?
        {
            return Ok(true);
        }
        engine.mem_map_image(base, size_of_image, ALL)?;
        Ok(false)
    };
    let at_preferred = preferred_free
        .then(|| map(engine, preferred_base).ok())
        .flatten();
    let (image_base, filled) = match at_preferred {
        Some(filled) => (preferred_base, filled),
        None => {
            let alt_base = allocate_dll_va(engine, state, span)?;
            let filled = map(engine, alt_base)
                .context("failed to map DLL image memory at dedicated DLL arena base")?;
            (alt_base, filled)
        }
    };
    // Module handle: when relocated into the DLL arena, `handle == image_base`
    // (matching Windows HMODULE semantics); when loaded at a low preferred
    // base, allocate a distinct handle above `REAL_MODULE_HANDLE_BASE`.
    let handle = if image_base >= REAL_MODULE_HANDLE_BASE {
        image_base
    } else {
        allocate_dll_va(engine, state, ALLOCATION_GRANULARITY)?
    };

    // Delta is intentionally wrapping: image_base and preferred_base are
    // close in address space; the signed difference fits in i64 for real PEs.
    let delta = image_base as i64 - preferred_base as i64;

    // Step 4: Build the map plan for section protections.
    let map_plan =
        wie_pe::pe_map_plan_from_parsed(&pe, pe_bytes).context("failed to build DLL map plan")?;

    // Write headers to guest memory.
    let header_size = usize::try_from(identity.size_of_headers)
        .context("size_of_headers")?
        .min(pe_bytes.len());
    if header_size > 0 && !filled {
        engine
            .mem_write(image_base, pe_bytes.get(..header_size).unwrap_or(&[]))
            .context("failed to write DLL headers")?;
    }

    // Write sections directly into guest memory.
    for section in pe.sections.iter().filter(|_| !filled) {
        let virtual_address = u64::from(section.virtual_address);
        let raw_offset =
            usize::try_from(section.pointer_to_raw_data).context("section raw offset")?;
        let raw_size = usize::try_from(section.size_of_raw_data).context("section raw size")?;
        let virtual_size = usize::try_from(section.virtual_size).unwrap_or(0);

        let va = image_base.wrapping_add(virtual_address);

        if raw_size > 0 {
            let end = raw_offset.saturating_add(raw_size).min(pe_bytes.len());
            let section_data = pe_bytes.get(raw_offset..end).unwrap_or(&[]);
            engine.mem_write(va, section_data).with_context(|| {
                format!("failed to write section {}", section.name().unwrap_or("?"))
            })?;
        }

        // Zero-fill the BSS tail (virtual_size > raw_size) in fixed 64 KiB
        // chunks without heap allocation.
        static ZERO_CHUNK: [u8; 64 * 1024] = [0_u8; 64 * 1024];
        let raw_size_rounded = raw_size.max(1);
        if virtual_size > raw_size_rounded {
            let mut fill_va = va.wrapping_add(u64::try_from(raw_size_rounded).unwrap_or(0));
            let mut remaining = virtual_size.saturating_sub(raw_size_rounded);
            while remaining > 0 {
                let chunk = remaining.min(ZERO_CHUNK.len());
                engine
                    .mem_write(fill_va, &ZERO_CHUNK[..chunk])
                    .with_context(|| {
                        format!(
                            "failed to zero-fill section {}",
                            section.name().unwrap_or("?")
                        )
                    })?;
                fill_va = fill_va.wrapping_add(chunk as u64);
                remaining -= chunk;
            }
        }
    }

    // Step 5: Apply relocations if needed. The fixups are 4- and 8-byte slots
    // whose original values come from the file, so they go straight into guest
    // memory: staging the image through a local buffer cost a `SizeOfImage`
    // allocation plus a full read-back and write-back (9.2 MiB for
    // `shell32.dll`) to patch a couple of thousand slots.
    if delta != 0 {
        let mut page = PatchedPage::default();
        apply_relocations(
            &pe,
            pe_bytes,
            size_of_image,
            delta,
            &mut |image_off, patched| {
                page.patch(engine, image_base.wrapping_add(image_off as u64), patched)
                    .context("failed to write relocated DLL slot")
            },
        )?;
        page.write_back(engine)
            .context("failed to write relocated DLL slot")?;
    }

    // Step 6: Resolve imports.
    let imports = wie_pe::inspect_pe_imports_from_parsed(&pe, pe_bytes)
        .context("failed to parse DLL imports")?;
    let mut dependencies: Vec<String> = Vec::with_capacity(8);
    let mut seen_libs: HashSet<String> = HashSet::with_capacity(8);

    for import in &imports {
        let lib_lower = import.library.to_ascii_lowercase();
        if seen_libs.insert(lib_lower) {
            dependencies.push(import.library.clone());
        }

        // An ordinal import names no export; a hosted DLL that publishes
        // ordinals (`ws2_32`) answers with the export name WIE dispatches on.
        let name = if import.name.is_empty() {
            crate::dispatch_table::resolve_ordinal_export(&import.library, import.ordinal)
                .map_or_else(|| format!("ORDINAL {}", import.ordinal), str::to_owned)
        } else {
            import.name.clone()
        };

        let iat_va = image_base.wrapping_add(import.iat_slot_rva);
        let target_va = resolve_import(&import.library, &name, iat_va)
            .with_context(|| format!("failed to resolve import {}!{}", import.library, name))?;
        engine
            .mem_write(iat_va, &target_va.to_le_bytes())
            .context("failed to patch DLL IAT slot")?;
    }

    // Step 7: Parse exports.
    let exports = parse_dll_exports(&pe, pe_bytes).context("failed to parse DLL exports")?;

    let module_name = host_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown.dll")
        .to_ascii_lowercase();

    let module = LoadedModule {
        handle,
        image_base,
        image_size: size_of_image,
        entry_rva,
        name: module_name.clone(),
        guest_path: guest_path.to_owned(),
        host_path: host_path.to_owned(),
        // References count `LoadLibrary` calls; a dependency holds none.
        ref_count: 0,
        static_dependency: false,
        exports_by_name: exports.by_name,
        exports_by_ordinal: exports.by_ordinal,
        ordinal_base: exports.ordinal_base,
        dialogs: wie_pe::resources::parse_dialogs(pe_bytes, &map_plan.sections),
    };

    state
        .module_state
        .loaded_modules
        .insert(module_name.clone(), module);

    // Step 8: Apply section protections.
    apply_pe_section_protects(engine, &map_plan, image_base)
        .context("failed to apply DLL section protects")?;

    // Register this module's unwind table: a C++ throw raised inside the DLL
    // (the CRT's `_CxxThrowException`) has to unwind through its own frames
    // before it can reach the guest's catch handler.
    crate::exception::install_image_unwind_table(state, image_base, &map_plan, pe_bytes);
    let clr = wie_pe::clr_header_from_parsed(&pe, pe_bytes).ok().flatten();
    if clr.is_some_and(|clr| clr.flags & wie_pe::ClrHeader::FLAG_IL_LIBRARY != 0) {
        state.kernel.sync.note_dotnet_image(image_base);
    }

    // Static TLS: a DLL that declares `__declspec(thread)` data is reached
    // through `gs:[0x58]` from its own code, so the loader owes it a process
    // TLS index (written into its `AddressOfIndex` slot) and a data block on
    // every thread — including the ones already running, which is why this
    // registers rather than defers to the next attach.
    if let Some(tls) = wie_pe::pe_tls_directory_from_parsed(&pe, pe_bytes)
        .context("failed to parse DLL TLS directory")?
    {
        crate::tls::register_image(engine, state, image_base, &tls).with_context(|| {
            format!("failed to register static TLS for {}", host_path.display())
        })?;
    }

    Ok(DllLoadResult {
        name: module_name,
        handle,
        entry_rva,
        image_base,
        dependencies,
        forwards: exports.forwards,
        map_plan,
    })
}

// ---------------------------------------------------------------------------
// Static (IAT) guest-DLL resolution
// ---------------------------------------------------------------------------

/// Resolve a static IAT import of a guest DLL to the export's real guest VA.
///
/// Session init calls this once per non-WinAPI static import (SDL2.dll,
/// libogg-0.dll, …) after the [`WinApiState`] exists. `fake_resolve` handles
/// the WinAPI half of a loaded DLL's own imports (dense fake VA or soft-table
/// placeholder); this function handles only the guest-DLL half:
///
/// 1. WinAPI library → `Ok(None)` (the caller keeps its placeholder).
/// 2. Already-loaded module → export lookup.
/// 3. Host search (same order as LoadLibrary) → [`load_dll`].
/// 4. The loaded DLL's own guest-DLL imports recurse via a deferred list:
///    [`load_dll`] holds `engine`/`state` while its callback runs, so nested
///    loads happen after it returns and the nested IAT slots are patched then.
///
/// Returns `Ok(None)` when the library is a WinAPI library, the DLL file is
/// not found, or the export is missing — the caller leaves the pass-1
/// placeholder, so the guest sees the same "unsupported API" stop as before
/// (graceful degradation). `Err` means the DLL exists but could not be loaded.
/// Serve `library!name` from a host handler when the registry claims it.
///
/// Two paths reach a guest DLL's export: this one (static/IAT imports) and
/// `GetProcAddress`. Both must agree, or a guest that looks a symbol up at run
/// time would get the module's code while its static imports got the host's.
///
/// Returns the fake VA to patch into the caller's IAT slot, or `None` to let
/// the module's own code answer. Three conditions, all of them necessary:
///
/// 1. the registry serves `library!name` (see [`crate::host_exports`]);
/// 2. the module is already mapped — the whole point is to redirect *its*
///    export, and the module must still load and run its `DllMain`;
/// 3. the module really exports that name, so a fall-through has somewhere to
///    go. Without this a handler that declined would jump to address 0.
fn host_export_override(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    library: &str,
    name: &str,
    fake_resolve: &mut dyn FnMut(&str, &str, u64) -> anyhow::Result<u64>,
) -> Result<Option<u64>> {
    let norm = normalize_dll_name(library);
    let by_ordinal = ordinal_export_name(name).and_then(|ordinal| {
        let module = state.module_state.loaded_modules.get(&norm)?;
        let va = module.get_export_va_by_ordinal(ordinal)?;
        module.host_export_at(va).map(str::to_owned)
    });
    let name = by_ordinal.as_deref().unwrap_or(name);
    if !crate::host_exports::is_host_export(library, name) {
        return Ok(None);
    }
    let exports = state
        .module_state
        .loaded_modules
        .get(&norm)
        .is_some_and(|module| module.get_export_va(name).is_some());
    if !exports {
        return Ok(None);
    }
    // Slot 0: the fake entry's `iat_slot_va` is trace metadata only, and this
    // path resolves before the caller patches the slot.
    let fake_va = fake_resolve(library, name, 0)?;
    crate::host_exports::record_export_site(engine, state, library, name, fake_va);
    Ok(Some(fake_va))
}

/// Resolve the forwarded exports of a freshly loaded module, so static imports
/// and `GetProcAddress` find them like any other.
///
/// A forward to a runtime or guest DLL loads that module; one to a host library
/// resolves through `fake_resolve`. An unresolvable forward stays missing.
pub(crate) fn bind_forwards(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    result: &DllLoadResult,
    fake_resolve: &mut dyn FnMut(&str, &str, u64) -> anyhow::Result<u64>,
    static_dll_mains: &mut Vec<StaticDllMain>,
) -> Result<()> {
    for forward in &result.forwards {
        let Some((module, function)) = forward.target.rsplit_once('.') else {
            continue;
        };
        let library = normalize_dll_name(&format!("{module}.dll"));
        let function = function
            .strip_prefix('#')
            .map_or_else(|| function.to_owned(), |n| format!("ORDINAL {n}"));
        let address = if crate::dispatch_table::prefers_native_dll(&library) {
            resolve_static_guest_import(
                engine,
                state,
                &library,
                &function,
                fake_resolve,
                static_dll_mains,
            )?
        } else {
            Some(fake_resolve(&library, &function, 0)?)
        };
        let Some(address) = address else {
            continue;
        };
        let Some(loaded) = state.module_state.loaded_modules.get_mut(&result.name) else {
            continue;
        };
        // Export maps hold offsets from the module base; a target in another
        // module is one that wraps.
        let offset = address.wrapping_sub(loaded.image_base);
        if let Some(name) = &forward.name {
            loaded.exports_by_name.insert(name, offset);
        }
        let index = usize::from(forward.ordinal.wrapping_sub(loaded.ordinal_base));
        if let Some(export) = loaded.exports_by_ordinal.get_mut(index) {
            *export = offset;
        }
    }
    Ok(())
}

/// Point the guest-DLL imports of a freshly loaded module at the exports they
/// name, loading the dependencies as needed.
///
/// `slots` spans the IAT entries of `imports`. `load_dll` has already applied
/// the section protects (the IAT is READONLY), so the span is relaxed, patched
/// and re-protected. A failed nested load leaves a placeholder in that slot: the
/// parent still loads and its own exports remain usable.
pub(crate) fn bind_guest_imports(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    result: &DllLoadResult,
    nested: Vec<(String, String, u64)>,
    slots: std::ops::Range<u64>,
    fake_resolve: &mut dyn FnMut(&str, &str, u64) -> anyhow::Result<u64>,
    static_dll_mains: &mut Vec<StaticDllMain>,
) -> Result<()> {
    let slot_span = slots.end.saturating_sub(slots.start);
    engine
        .virtual_protect(
            slots.start,
            usize::try_from(slot_span).context("nested IAT span too large")?,
            wie_cpu::protect::PAGE_READWRITE,
        )
        .context("failed to relax nested IAT span for static import patching")?;

    let patch_result = (|| -> Result<()> {
        for (lib, imp, slot) in nested {
            let bound = resolve_static_guest_import(
                engine,
                state,
                &lib,
                &imp,
                fake_resolve,
                static_dll_mains,
            );
            let bound = bound.unwrap_or_else(|e| {
                tracing::warn!(
                    target: "wiegui",
                    lib, imp,
                    error = %format!("{e:#}"),
                    "nested static guest import load failed; using a placeholder"
                );
                None
            });
            let va = match bound {
                Some(va) => va,
                None => fake_resolve(&lib, &imp, slot)?,
            };
            engine
                .mem_write(slot, &va.to_le_bytes())
                .with_context(|| format!("failed to patch nested static import {lib}!{imp}"))?;
        }
        Ok(())
    })();
    let restored = restore_image_span(engine, &result.map_plan, result.image_base, slots)
        .context("failed to restore the relaxed nested IAT span after static patching");
    if let Err(patch_err) = patch_result {
        if let Err(restore_err) = restored {
            tracing::warn!(
                target: "wiegui",
                error = %format!("{restore_err:#}"),
                "failed to restore DLL section protects after nested patch error"
            );
        }
        return Err(patch_err);
    }
    restored?;
    Ok(())
}

pub fn resolve_static_guest_import(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    library: &str,
    name: &str,
    fake_resolve: &mut dyn FnMut(&str, &str, u64) -> anyhow::Result<u64>,
    static_dll_mains: &mut Vec<StaticDllMain>,
) -> Result<Option<u64>> {
    // Host-pinned OS-boundary DLLs (kernel32/ntdll/user32/…) stay on WIE's
    // dispatch unless overridden via `WIE_DLL_OVERRIDES`; hybrid user-mode DLLs
    // and app DLLs try loading a real PE binary from disk first.
    if !crate::dispatch_table::prefers_native_dll(library) {
        return Ok(None);
    }

    let norm = normalize_dll_name(library);

    // Already loaded (a dependency resolved earlier in pass 2): export lookup,
    // unless a host handler serves this export.
    if let Some(module) = state.module_state.loaded_modules.get(&norm) {
        let export_va = module.get_export_va(name);
        if let Some(fake_va) = host_export_override(engine, state, library, name, fake_resolve)? {
            return Ok(Some(fake_va));
        }
        return Ok(export_va);
    }

    // Host search: app dir → guest system dirs → drive_c, then the main
    // module's host dir fallback — the same order LoadLibrary uses.
    let Some(host) = resolve_process_dll_path(state, library) else {
        return Ok(None);
    };

    // API-set / CRT alias deduplication: if `api-ms-win-crt-*.dll` resolved to
    // an already-loaded `ucrtbase.dll`, reuse that module instead of mapping it
    // a second time.
    let resolved_key = host
        .file_name()
        .and_then(|n| n.to_str())
        .map(normalize_dll_name)
        .unwrap_or_else(|| norm.clone());
    if let Some(module) = state.module_state.loaded_modules.get(&resolved_key) {
        let export_va = module.get_export_va(name);
        if let Some(fake_va) = host_export_override(engine, state, library, name, fake_resolve)? {
            return Ok(Some(fake_va));
        }
        return Ok(export_va);
    }

    let guest_cwd = state.file_io.cwd_utf8();
    let guest_path = loaded_from(state, &host).unwrap_or_else(|| {
        crate::kernel32::resolve_windows_dll_path(
            &resolved_key,
            &state.process.main_module_path,
            &guest_cwd,
        )
    });

    // Load the DLL. Its own imports go through the callback: WinAPI libraries
    // resolve via `fake_resolve` (dense or placeholder, as in LoadLibrary);
    // guest-DLL imports are deferred so the recursion below can run after
    // `load_dll` releases its borrow of `engine`/`state`.
    let mut nested: Vec<(String, String, u64)> = Vec::new();
    let mut nested_first: Option<u64> = None;
    let mut nested_last: Option<u64> = None;
    let result = load_dll(engine, state, &host, &guest_path, &mut |lib, imp, slot| {
        let lib = crate::dispatch_table::import_library(lib, imp);
        if !crate::dispatch_table::prefers_native_dll(lib) {
            return fake_resolve(lib, imp, slot);
        }
        nested.push((lib.to_owned(), imp.to_owned(), slot));
        let slot_end = slot.saturating_add(8);
        nested_first = Some(nested_first.map_or(slot, |first| first.min(slot)));
        nested_last = Some(nested_last.map_or(slot_end, |last| last.max(slot_end)));
        // Bound below, or given a placeholder there.
        Ok(0)
    })
    .with_context(|| format!("failed to load guest DLL {}", host.display()))?;

    bind_forwards(engine, state, &result, fake_resolve, static_dll_mains)?;

    tracing::info!(
        target: "wiegui",
        name = %norm,
        path = %host.display(),
        image_base = format!("{:#x}", result.image_base),
        "loaded static guest DLL"
    );

    if let (Some(first_slot), Some(last_slot)) = (nested_first, nested_last) {
        bind_guest_imports(
            engine,
            state,
            &result,
            nested,
            first_slot..last_slot,
            fake_resolve,
            static_dll_mains,
        )?;
    }

    crate::dll_lifecycle::record_dependencies(state, &result);
    // Queued after the dependencies, so theirs run first.
    crate::dll_lifecycle::queue_attach(engine, state, &result, static_dll_mains);

    if let Some(fake_va) = host_export_override(engine, state, library, name, fake_resolve)? {
        return Ok(Some(fake_va));
    }
    // The registered module, after forwards were bound into it.
    Ok(state
        .module_state
        .loaded_modules
        .get(&result.name)
        .and_then(|module| module.get_export_va(name)))
}

// ---------------------------------------------------------------------------
// DllMain support
// ---------------------------------------------------------------------------

/// Reason codes for DllMain (Microsoft Learn: dllmain.h).
pub const DLL_PROCESS_ATTACH: u32 = 1;
pub const DLL_THREAD_ATTACH: u32 = 2;
pub const DLL_THREAD_DETACH: u32 = 3;
pub const DLL_PROCESS_DETACH: u32 = 0;

/// Set up guest CPU state to call a DLL's entry point (DllMain).
///
/// This function pushes a return address, sets the calling convention
/// registers (RCX/RDX/R8), and updates RIP to the DLL entry point.
/// The caller (runtime session) must execute guest code until the
/// return address is hit, then handle the result.
///
/// # DllMain signature (Win64)
/// ```text
/// BOOL WINAPI DllMain(HINSTANCE hinstDLL, DWORD fdwReason, LPVOID lpvReserved);
/// ```
///
/// # Arguments
/// * `engine` - CPU engine to modify guest state.
/// * `main` - The DLL, its entry point (RVA zero → nothing to call) and argument.
/// * `reason` - DllMain reason code (DLL_PROCESS_ATTACH, etc.).
/// * `reserved` - Reserved parameter (0 for dynamic loads, 1 for static).
/// * `fake_return_va` - A fake VA in the host-stop hook range that the
///   runtime will intercept when DllMain returns.
///
/// # Returns
/// * `Ok(())` if the call state was prepared (or if the DLL has no entry point).
/// * `Err` if guest state could not be modified.
pub fn prepare_dll_main_call(
    engine: &mut dyn CpuEngine,
    main: &StaticDllMain,
    reason: u32,
    reserved: u64,
    fake_return_va: u64,
) -> Result<()> {
    if main.entry_rva == 0 {
        return Ok(()); // No entry point — nothing to call.
    }

    let entry_va = main.image_base.wrapping_add(main.entry_rva);

    // Push the fake return address onto the guest stack.
    let rsp = engine
        .read_rsp()
        .context("failed to read RSP for DllMain")?;
    let new_rsp = rsp.wrapping_sub(8);
    engine
        .mem_write(new_rsp, &fake_return_va.to_le_bytes())
        .context("failed to push DllMain return address")?;
    engine
        .write_rsp(new_rsp)
        .context("failed to write RSP for DllMain")?;

    // Set calling convention registers (Microsoft x64 calling convention).
    engine
        .write_rcx(main.first_arg)
        .context("failed to write RCX (hinstDLL) for DllMain")?;
    engine
        .write_rdx(u64::from(reason))
        .context("failed to write RDX (fdwReason) for DllMain")?;
    engine
        .write_r8(reserved)
        .context("failed to write R8 (lpvReserved) for DllMain")?;

    // Set RIP to the DLL entry point.
    engine
        .write_rip(entry_va)
        .context("failed to write RIP for DllMain")?;

    Ok(())
}

#[cfg(all(test, debug_assertions))]
mod cache_tests {
    //! The memoised search-directory list, and the guest-visible property it
    //! must not break: a DLL that appears between two lookups is found.

    use super::{resolve_dll_path, search_directories, search_directories_cached};
    use crate::vfs::VolumeConfig;
    use std::path::PathBuf;

    /// A bottle whose `drive_c/App` directory exists, unique per test thread.
    fn temp_bottle(label: &str) -> (PathBuf, VolumeConfig) {
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let bottle = std::env::temp_dir().join(format!(
            "wie-dllcache-{label}-{}-{thread}",
            std::process::id()
        ));
        let app_dir = bottle.join("drive_c/App");
        std::fs::create_dir_all(&app_dir).expect("mkdir bottle App");
        let volumes = VolumeConfig {
            bottle_root: Some(bottle.clone()),
            drive_d_root: None,
        };
        (app_dir, volumes)
    }

    /// The cache returns exactly what recomputing would.
    #[test]
    fn the_cached_directory_list_matches_a_fresh_computation() {
        let (_app, volumes) = temp_bottle("same");
        let fresh = search_directories("C:\\App\\game.exe", &volumes);
        let first = search_directories_cached("C:\\App\\game.exe", &volumes);
        let second = search_directories_cached("C:\\App\\game.exe", &volumes);
        assert_eq!(*first, fresh, "the cached list must equal a fresh one");
        assert_eq!(*second, fresh, "and stay equal across calls");
    }

    /// A different executable means a different app directory, so the key must
    /// not hand back the previous answer.
    #[test]
    fn a_different_executable_path_gets_its_own_list() {
        let (_app, volumes) = temp_bottle("keyed");
        let first = search_directories_cached("C:\\App\\game.exe", &volumes);
        let other = search_directories_cached("C:\\Games\\other.exe", &volumes);
        assert_ne!(
            *first, *other,
            "the app directory is part of the key, not a constant"
        );
        assert_eq!(
            *other,
            search_directories("C:\\Games\\other.exe", &volumes),
            "and a key change recomputes rather than reusing"
        );
    }

    /// Windows searches the application directory before the system directories,
    /// and two DLLs of the same name resolve by that order. It was silently
    /// broken (the app directory was absent from the list entirely), so the
    /// order is pinned here rather than assumed.
    #[test]
    fn the_application_directory_wins_over_the_system_directory() {
        let (app, volumes) = temp_bottle("order");
        let system = app.parent().expect("drive_c").join("Windows/System32");
        std::fs::create_dir_all(&system).expect("mkdir System32");
        std::fs::write(app.join("plugin.dll"), b"MZ-app").expect("app dll");
        std::fs::write(system.join("plugin.dll"), b"MZ-system").expect("system dll");
        assert_eq!(
            resolve_dll_path("plugin.dll", "C:\\App\\game.exe", &volumes, None),
            Some(app.join("plugin.dll")),
            "the application directory is searched before System32"
        );
    }

    /// **The guest-visible property.** The cache memoises *which directories are
    /// searched*, never *whether the DLL is there*: a file created between two
    /// lookups must be found by the second. A handle cache that skipped the
    /// lookup would fail this, which is exactly why this one does not cache
    /// results.
    #[test]
    fn a_dll_created_between_two_lookups_is_found_by_the_second() {
        let (app, volumes) = temp_bottle("created");
        let main = "C:\\App\\game.exe";
        assert_eq!(
            resolve_dll_path("plugin.dll", main, &volumes, None),
            None,
            "nothing there yet"
        );
        std::fs::write(app.join("plugin.dll"), b"MZ").expect("create the dll");
        assert_eq!(
            resolve_dll_path("plugin.dll", main, &volumes, None),
            Some(app.join("plugin.dll")),
            "a DLL created between two lookups must be found by the second"
        );
    }
}

#[cfg(test)]
mod relocation_tests {
    //! The relocation gate. A DLL whose code and data are all RIP-relative
    //! ships no base relocation directory at all — 0 fixups, so it loads
    //! anywhere. Only a genuinely stripped image must stay at its preferred
    //! base. `msvcp140_codecvt_ids.dll` is the real case.

    use super::{IMAGE_FILE_RELOCS_STRIPPED, apply_relocations};
    use anyhow::Result;

    const IMAGE_FILE_DLL: u16 = 0x2000;
    const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
    const PE32_PLUS_MAGIC: u16 = 0x020b;
    /// Offset of the PE header: past the DOS stub, which goblin requires to be
    /// non-empty.
    const PE_HEADER_OFFSET: usize = 0x80;
    const COFF_HEADER_SIZE: usize = 20;
    /// Standard fields + PE32+ windows fields + 16 data directories.
    const OPTIONAL_HEADER_SIZE: usize = 0xf0;
    const DATA_DIRECTORY_COUNT: u32 = 16;
    const BASE_RELOCATION_TABLE_INDEX: usize = 5;
    const SECTION_HEADER_SIZE: usize = 40;

    /// A minimal one-section PE32+ image whose base relocation directory reads
    /// `reloc_dir = (virtual_address, size)`.
    fn synthetic_pe(characteristics: u16, reloc_dir: (u32, u32)) -> Vec<u8> {
        let coff = PE_HEADER_OFFSET + 4; // "PE\0\0", then the COFF header
        let optional = coff + COFF_HEADER_SIZE;
        let mut bytes = vec![0_u8; optional + OPTIONAL_HEADER_SIZE + SECTION_HEADER_SIZE];

        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&(PE_HEADER_OFFSET as u32).to_le_bytes());
        bytes[PE_HEADER_OFFSET..coff].copy_from_slice(b"PE\0\0");
        bytes[coff..coff + 2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bytes[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
        bytes[coff + 16..coff + 18].copy_from_slice(&(OPTIONAL_HEADER_SIZE as u16).to_le_bytes());
        bytes[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());

        bytes[optional..optional + 2].copy_from_slice(&PE32_PLUS_MAGIC.to_le_bytes());
        bytes[optional + 108..optional + 112].copy_from_slice(&DATA_DIRECTORY_COUNT.to_le_bytes());
        let dir_offset = optional + 112 + BASE_RELOCATION_TABLE_INDEX * 8;
        bytes[dir_offset..dir_offset + 4].copy_from_slice(&reloc_dir.0.to_le_bytes());
        bytes[dir_offset + 4..dir_offset + 8].copy_from_slice(&reloc_dir.1.to_le_bytes());

        let section = optional + OPTIONAL_HEADER_SIZE;
        bytes[section..section + 5].copy_from_slice(b".text");
        bytes
    }

    /// Relocate the synthetic image away from whatever base it claims.
    fn relocate(bytes: &[u8]) -> Result<()> {
        let pe = goblin::pe::PE::parse(bytes).expect("the synthetic image must parse");
        let mut image = bytes.to_vec();
        let image_len = image.len();
        apply_relocations(&pe, bytes, image_len, 0x1000, &mut |off, patched| {
            if let Some(slot) = image.get_mut(off..off.wrapping_add(patched.len())) {
                slot.copy_from_slice(patched);
            }
            Ok(())
        })
    }

    #[test]
    fn an_absent_relocation_directory_loads_at_any_base() {
        // No `.reloc` and RELOCS_STRIPPED clear: nothing to fix up, so the
        // image is free to move. This is the `codecvt_ids` shape.
        assert!(relocate(&synthetic_pe(IMAGE_FILE_DLL, (0, 0))).is_ok());
        // A directory that is present but empty reaches the code by a different
        // door — goblin only drops the all-zero entry — and must answer the
        // same.
        assert!(relocate(&synthetic_pe(IMAGE_FILE_DLL, (0x1000, 0))).is_ok());
    }

    #[test]
    fn a_stripped_image_is_still_refused() {
        let relocate_error = relocate(&synthetic_pe(
            IMAGE_FILE_DLL | IMAGE_FILE_RELOCS_STRIPPED,
            (0, 0),
        ))
        .expect_err("a stripped image cannot be relocated");
        assert!(
            relocate_error.to_string().contains("relocations stripped"),
            "{relocate_error}"
        );
    }
}

#[cfg(test)]
mod export_name_tests {
    //! The `ORDINAL <n>` export-lookup spelling: a by-ordinal import reaches
    //! the loader with no name at all, and both PE readers that build the
    //! spelling have to resolve through the ordinal table instead of the name
    //! table. Wine's `comdlg32` imports the shell32 PIDL helpers this way.

    use super::{ExportNames, ordinal_export_name};

    #[test]
    fn exports_are_found_by_lower_case_name() {
        let listed = [("Zeta", 1), ("alpha", 2), ("Beta", 3), ("ALPHA", 4)];
        let mut names = ExportNames::from_unsorted(listed.into_iter());
        assert_eq!(names.get("alpha"), Some(4), "the later of two");
        assert_eq!((names.get("zeta"), names.get("beta")), (Some(1), Some(3)));
        assert_eq!((names.get("Beta"), names.get("gamma")), (None, None));

        names.insert("Gamma", 5);
        names.insert("BETA", 6);
        let all: Vec<_> = names.iter().collect();
        assert_eq!(all, [("alpha", 4), ("beta", 6), ("gamma", 5), ("zeta", 1)]);
    }

    #[test]
    fn both_spellings_resolve_to_the_ordinal() {
        // `dll_loader`'s own import walk.
        assert_eq!(ordinal_export_name("ORDINAL 153"), Some(153));
        // The delay-load thunk spells it in hex.
        assert_eq!(ordinal_export_name("ORDINAL 0x99"), Some(153));
        // Case-insensitive, as every other export lookup here is.
        assert_eq!(ordinal_export_name("ordinal 17"), Some(17));
    }

    #[test]
    fn a_real_export_name_is_not_an_ordinal() {
        assert_eq!(ordinal_export_name("ILGetNext"), None);
        assert_eq!(ordinal_export_name("ORDINAL"), None);
        assert_eq!(ordinal_export_name("ORDINAL "), None);
        assert_eq!(ordinal_export_name("ORDINAL nope"), None);
        // Out of the u16 ordinal space.
        assert_eq!(ordinal_export_name("ORDINAL 70000"), None);
    }
}

#[cfg(test)]
mod protect_run_tests {
    //! The protects a map plan resolves to. Valid image pages must take their
    //! final section protect directly: the old shape protected the whole image
    //! `PAGE_NOACCESS` first, which unmapped and remapped every mapped page to
    //! reach the same end state.

    use super::{PAGE_SIZE, image_protect_runs, span_page_range};
    use wie_pe::{PeMapPlan, PeSectionMap, protect_from_section_characteristics};

    const BASE: u64 = 0x1000_0000;
    const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
    const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_EXECUTE_READ: u32 = 0x20;
    const PAGE_READONLY: u32 = 0x02;
    const PAGE_READWRITE: u32 = 0x04;

    fn section(name: &str, va: u32, virtual_size: u32, characteristics: u32) -> PeSectionMap {
        PeSectionMap {
            name: name.to_owned(),
            va,
            virtual_size,
            pointer_to_raw_data: 0,
            size_of_raw_data: 0,
            characteristics,
            final_protect: protect_from_section_characteristics(characteristics),
        }
    }

    /// 0x400 of headers, `.text` at 0x1000, `.data` at 0x2000, and a hole from
    /// 0x3000 to `SizeOfImage` — the tail shape every image has.
    fn plan() -> PeMapPlan {
        PeMapPlan {
            image_base: BASE,
            size_of_image: 0x5000,
            header_size: 0x400,
            sections: vec![
                section(
                    ".text",
                    0x1000,
                    0x800,
                    IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ,
                ),
                section(
                    ".data",
                    0x2000,
                    0x200,
                    IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
                ),
            ],
            exception_table: None,
        }
    }

    #[test]
    fn valid_pages_take_their_section_protect_and_only_gaps_are_noaccess() {
        let runs = image_protect_runs(&plan(), BASE, 0, 5);
        assert_eq!(
            runs,
            vec![
                (BASE, 0x1000, PAGE_READONLY),
                (BASE + 0x1000, 0x1000, PAGE_EXECUTE_READ),
                (BASE + 0x2000, 0x1000, PAGE_READWRITE),
                (BASE + 0x3000, 0x2000, PAGE_NOACCESS),
            ]
        );
        // The regression this guards: no mapped page is ever part of a
        // `PAGE_NOACCESS` run.
        for (va, _len, protect) in &runs {
            assert!(
                *protect != PAGE_NOACCESS || *va >= BASE + 0x3000,
                "a gap run covers a mapped section page at {va:#x}"
            );
        }
    }

    /// A restore is scoped to the pages it is given: the `.data` page alone is
    /// one run, so patching an IAT slot there never re-protects the rest of the
    /// image.
    #[test]
    fn a_page_range_restore_touches_only_that_range() {
        assert_eq!(
            image_protect_runs(&plan(), BASE, 2, 3),
            vec![(
                BASE + 0x2000,
                usize::try_from(PAGE_SIZE).expect("fits"),
                PAGE_READWRITE
            )]
        );
        // Out-of-image pages clamp to `SizeOfImage` instead of protecting past it.
        assert_eq!(
            image_protect_runs(&plan(), BASE, 4, 99),
            vec![(BASE + 0x4000, 0x1000, PAGE_NOACCESS)]
        );
        assert!(image_protect_runs(&plan(), BASE, 9, 99).is_empty());
    }

    /// The span a caller relaxed is page-rounded outwards, the way
    /// `VirtualProtect` rounds it, so a restore covers every page the relax
    /// touched.
    #[test]
    fn a_relaxed_span_rounds_out_to_whole_pages() {
        // Two IAT slots straddling the 0x1000 boundary.
        let span = BASE + 0xff8..BASE + 0x1008;
        assert_eq!(span_page_range(&plan(), BASE, span), (0, 2));
        // One slot inside a page stays one page.
        assert_eq!(
            span_page_range(&plan(), BASE, BASE + 0x2008..BASE + 0x2010),
            (2, 3)
        );
        // A span past the image clamps to it.
        assert_eq!(
            span_page_range(&plan(), BASE, BASE + 0x4000..BASE + 0x9000),
            (4, 5)
        );
    }
}

#[cfg(test)]
mod patched_page_tests {
    use super::PatchedPage;
    use wie_cpu::CpuEngine as _;

    #[test]
    fn fixups_reach_memory_on_and_across_pages() {
        let mut engine = wie_cpu::IcedCpu::open_x86_64();
        let rw = wie_cpu::RwxPerms::READ_WRITE;
        engine.mem_map(0x1_0000, 0x3000, rw).expect("map");
        engine.mem_write(0x1_0000, &[7; 0x3000]).expect("fill");

        let mut page = PatchedPage::default();
        let slots = [
            0x1_0008_u64,
            0x1_0010,
            0x1_0ffc,
            0x1_1010,
            0x1_0020,
            0x1_2ff8,
        ];
        for (value, va) in (1_u64..).zip(slots) {
            page.patch(&mut engine, va, &value.to_le_bytes())
                .expect("patch");
        }
        page.write_back(&mut engine).expect("write back");

        let mut all = [0_u8; 0x3000];
        engine.mem_read(0x1_0000, &mut all).expect("read");
        let mut expected = [7_u8; 0x3000];
        for (value, va) in (1_u64..).zip(slots) {
            let at = (va - 0x1_0000) as usize;
            expected[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        assert!(all == expected);
    }
}
