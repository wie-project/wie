//! VERSION.dll handlers: the Windows Version API.
//!
//! The standard version-reading flow is fully supported:
//! `GetFileVersionInfoSize(W/A)` → `GetFileVersionInfo(W/A)` →
//! `VerQueryValue(W/A)`. The guest file name resolves through the VFS (the
//! bottle mapping, pick-mounts, and virtual files — the same funnel every
//! file op uses), the `RT_VERSION` resource is parsed by `wie-pe`, and
//! `GetFileVersionInfo` copies the **raw** resource bytes into the caller's
//! buffer. `VerQueryValue` then walks that copied block in guest memory and
//! returns a pointer *into it* — the faithful Windows semantics.
//!
//! Honest dispositions (documented, never fake success):
//! * `GetFileVersionInfoSizeEx*`: the three `FILE_VER_GET_*` flags are
//!   accepted and treated as no-ops (WIE always selects the single version
//!   resource; there is no neutral/localised split or prefetch cache to
//!   honor). Unknown flag bits fail with `ERROR_INVALID_PARAMETER`.
//! * The opaque handle output is always 0 (WIE needs no handle bookkeeping;
//!   callers pass it straight back into `GetFileVersionInfo`, which ignores it).
//! * `VerFindFile*` really searches the application directory, current
//!   directory, Windows directory, and System32; `VFF_NOTFOUND` when absent.
//!   The version-comparison flags (`VFF_CURNEDEST`, `VFF_PREVWIN*`) are never
//!   produced — WIE has no previous-version model.
//! * `VerInstallFile*` really copies the source into the destination
//!   directory (a side effect, like the real API) and reports the documented
//!   `VIF_*` failures (`VIF_SRCFILENOTFOUND`, `VIF_CANNOTCREATE`,
//!   `VIF_BUFFTOOSMALL`); the install-detail flags (`VIF_FILEINUSE`, …) never
//!   apply to a host-side copy.

use anyhow::{Context, Result};

use crate::image_file::ImageFile;
use crate::win64_args::arg;
use crate::{
    HandlerContext, WinApiHandlerResult, WinApiState,
    kernel32::{self, read_ansi_string_from_cpu, read_wide_string_from_cpu},
};

/// Win32 `ERROR_FILE_NOT_FOUND`.
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// Win32 `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// Win32 `ERROR_INSUFFICIENT_BUFFER`.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
/// Win32 `ERROR_RESOURCE_DATA_NOT_FOUND` — the file exists but carries no
/// version resource (the documented failure of the version APIs).
const ERROR_RESOURCE_DATA_NOT_FOUND: u32 = 1815;

/// `FILE_VER_GET_NEUTRAL` (verrsrc.h).
const FILE_VER_GET_NEUTRAL: u32 = 0x0001;
/// `FILE_VER_GET_PREFETCHED` (verrsrc.h) — a performance hint only.
const FILE_VER_GET_PREFETCHED: u32 = 0x0002;
/// `FILE_VER_GET_LOCALISED` (verrsrc.h).
const FILE_VER_GET_LOCALISED: u32 = 0x0004;
/// Every documented `FILE_VER_GET_*` bit (anything else is invalid).
const SUPPORTED_VER_GET_FLAGS: u32 =
    FILE_VER_GET_NEUTRAL | FILE_VER_GET_PREFETCHED | FILE_VER_GET_LOCALISED;

/// `VFF_NOTFOUND` (VerFindFile) — the file could not be located.
const VFF_NOTFOUND: u32 = 0x8000;
/// `VFF_BUFFTOOSMALL` (VerFindFile) — a directory buffer was too small.
const VFF_BUFFTOOSMALL: u32 = 0x0004;

/// `VIF_SRCFILENOTFOUND` (VerInstallFile) — the source file is missing.
const VIF_SRCFILENOTFOUND: u32 = 0x0004;
/// `VIF_CANNOTCREATE` (VerInstallFile) — the destination could not be created.
const VIF_CANNOTCREATE: u32 = 0x0080;
/// `VIF_BUFFTOOSMALL` (VerInstallFile) — the temp-file buffer was too small.
const VIF_BUFFTOOSMALL: u32 = 0x4000;

/// Sanity cap on a guest version block (real ones are a few KiB).
const MAX_GUEST_VERSION_BLOCK: usize = 1024 * 1024;

/// Outcome of loading the version resource of a guest file.
enum VersionFileOutcome {
    /// The file does not exist on any mapped volume.
    NotFound,
    /// The file exists but is not a PE or carries no `RT_VERSION` resource.
    NoVersionResource,
    /// The raw `VS_VERSIONINFO` block (what the API hands the caller).
    Block(std::sync::Arc<[u8]>),
}

/// Guest-path key of the main module's cache entry.
///
/// The main module's bytes are fixed for the session, so its entry needs no
/// revalidation — and a NUL cannot appear in a guest path, so the key cannot
/// collide with a real one.
const MAIN_MODULE_CACHE_KEY: &str = "\u{0}main-module";

/// One cached `RT_VERSION` lookup, keyed by guest path in
/// [`crate::FileIoState::version_blocks`].
///
/// `GetFileVersionInfoSize*` and `GetFileVersionInfo*` are called as a pair;
/// without this the canonical flow read and parsed the file twice per version
/// query. Only the main module and host files are cached. A host file records
/// the length and modification time it was read at, so a file the guest rewrote
/// is re-read rather than served stale.
#[derive(Debug, Clone)]
pub struct CachedVersionBlock {
    /// Host path the block was read from (`None` for the main module, whose
    /// bytes are fixed for the session).
    source: Option<std::path::PathBuf>,
    /// Host file length when the block was read.
    len: u64,
    /// Host modification time when the block was read (absent when the file
    /// system does not report one).
    modified: Option<std::time::SystemTime>,
    /// The raw block, or `None` when the file carries no version resource.
    block: Option<std::sync::Arc<[u8]>>,
}

impl CachedVersionBlock {
    /// The cached outcome for a lookup that hit this entry.
    fn outcome(&self) -> VersionFileOutcome {
        match &self.block {
            Some(block) => VersionFileOutcome::Block(std::sync::Arc::clone(block)),
            None => VersionFileOutcome::NoVersionResource,
        }
    }

    /// Whether this entry still describes `(source, len, modified)`.
    fn matches(
        &self,
        source: Option<&std::path::Path>,
        len: u64,
        modified: Option<std::time::SystemTime>,
    ) -> bool {
        self.source.as_deref() == source && self.len == len && self.modified == modified
    }
}

/// Where the bytes of a guest file live.
enum Target<'a> {
    /// Already in memory: the main module or a virtual file.
    Memory(&'a [u8]),
    /// A host file: a mount (including pick-mounts) or the volume mapping.
    Host(std::path::PathBuf),
}

/// Locate the guest file `full_path` without reading it.
///
/// Resolution order: the main module, a host-file mount, a virtual file, then
/// the volume mapping — the same funnel `GetFileAttributes` uses. A volume
/// mapping is returned whether or not the host file exists.
fn locate_target<'a>(state: &'a WinApiState, full_path: &str) -> Option<Target<'a>> {
    if kernel32::is_main_module_path(state, full_path) {
        return Some(Target::Memory(&state.file_io.executable_file_bytes));
    }
    for mount in &state.file_io.host_file_mounts {
        if crate::vfs::paths_equal_ci(full_path, &mount.guest_path) {
            return Some(Target::Host(mount.host_path.clone()));
        }
    }
    for virtual_file in &state.file_io.virtual_files {
        if crate::vfs::paths_equal_ci(full_path, &virtual_file.guest_path) {
            return Some(Target::Memory(&virtual_file.bytes));
        }
    }
    let mapped = crate::vfs::guest_path_to_host(&state.file_io.volumes, full_path)?;
    Some(Target::Host(mapped.host))
}

/// Read the whole guest file `full_path`; `None` = not found.
///
/// Borrowed where the bytes are already in memory: this used to clone the whole
/// main image (megabytes) per call.
fn read_target_bytes<'a>(
    state: &'a WinApiState,
    full_path: &str,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    match locate_target(state, full_path)? {
        Target::Memory(bytes) => Some(std::borrow::Cow::Borrowed(bytes)),
        Target::Host(path) => std::fs::read(path).ok().map(std::borrow::Cow::Owned),
    }
}

/// The bytes of the file a caller names as it would a module, or `None`.
pub(crate) fn read_module_file(state: &WinApiState, path: &str) -> Option<Vec<u8>> {
    let full_path = resolve_guest_path(state, path);
    read_target_bytes(state, &full_path).map(std::borrow::Cow::into_owned)
}

/// The raw `RT_VERSION` block of a PE image, or `None` when it has none.
fn version_block_of(image: &[u8]) -> Option<std::sync::Arc<[u8]>> {
    let plan = wie_pe::pe_map_plan_from_bytes(image).ok()?;
    wie_pe::resources::parse_pe_version_resources(image, &plan.sections)
        .into_iter()
        .next()
        .map(|resource| std::sync::Arc::from(resource.raw))
}

/// Load the raw version block of the guest file at `full_path`, through the
/// per-session cache.
fn load_version_block(state: &mut WinApiState, full_path: &str) -> Result<VersionFileOutcome> {
    if kernel32::is_main_module_path(state, full_path) {
        if let Some(entry) = state.file_io.version_blocks.get(MAIN_MODULE_CACHE_KEY) {
            return Ok(entry.outcome());
        }
        let block = version_block_of(&state.file_io.executable_file_bytes);
        let entry = CachedVersionBlock {
            source: None,
            len: 0,
            modified: None,
            block,
        };
        let outcome = entry.outcome();
        state
            .file_io
            .version_blocks
            .insert(MAIN_MODULE_CACHE_KEY.to_owned(), entry);
        return Ok(outcome);
    }

    let not_found = || {
        builtin_version_block(full_path)
            .map_or(VersionFileOutcome::NotFound, VersionFileOutcome::Block)
    };
    let host = match locate_target(state, full_path) {
        None => return Ok(not_found()),
        // Not cached: the guest can rewrite a virtual file, and there is no
        // stamp to detect it.
        Some(Target::Memory(bytes)) => {
            return Ok(version_block_of(bytes).map_or(
                VersionFileOutcome::NoVersionResource,
                VersionFileOutcome::Block,
            ));
        }
        Some(Target::Host(path)) => path,
    };
    // Stamp before reading: a cache hit must cost one `stat`, not a file read.
    let Some((len, modified)) = file_stamp(&host) else {
        return Ok(not_found());
    };
    let key = full_path.to_ascii_lowercase();
    if let Some(entry) = state.file_io.version_blocks.get(&key)
        && entry.matches(Some(&host), len, modified)
    {
        return Ok(entry.outcome());
    }
    let Ok(bytes) = ImageFile::open(&host) else {
        return Ok(VersionFileOutcome::NotFound);
    };
    let entry = CachedVersionBlock {
        source: Some(host),
        len,
        modified,
        block: version_block_of(&bytes),
    };
    let outcome = entry.outcome();
    state.file_io.version_blocks.insert(key, entry);
    Ok(outcome)
}

/// `(length, modification time)` of the host file at `path`.
fn file_stamp(path: &std::path::Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

/// Read the bytes of an open `CreateFile` handle (the `ByHandle` path).
fn read_open_handle_bytes(state: &WinApiState, handle: u64) -> Option<Vec<u8>> {
    let open = state.kernel.sync.file(handle)?;
    open.contents().ok()
}

/// Shared `GetFileVersionInfoSize*` tail: resolve, size, write the handle.
fn finish_version_size(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    full_path: &str,
    handle_va: u64,
) -> Result<WinApiHandlerResult> {
    let (value, last_error) = match load_version_block(state, full_path)? {
        VersionFileOutcome::NotFound => (0, ERROR_FILE_NOT_FOUND),
        VersionFileOutcome::NoVersionResource => (0, ERROR_RESOURCE_DATA_NOT_FOUND),
        VersionFileOutcome::Block(raw) => {
            if handle_va != 0 {
                // The opaque handle: always 0 — WIE keeps no handle bookkeeping,
                // and `GetFileVersionInfo` ignores the value anyway.
                kernel32::write_guest_u32(engine, handle_va, 0)
                    .context("failed to write version handle")?;
            }
            (u64::try_from(raw.len()).unwrap_or(0), 0)
        }
    };
    state.process.last_error = last_error;
    let return_address = engine
        .return_from_win64_api(value)
        .context("failed to return from GetFileVersionInfoSize")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: value,
    })
}

/// Shared `GetFileVersionInfo*` tail: copy the raw block into the guest buffer.
fn finish_version_info(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    full_path: &str,
    data_len: u64,
    data_va: u64,
) -> Result<WinApiHandlerResult> {
    let (accepted, last_error) = match load_version_block(state, full_path)? {
        VersionFileOutcome::NotFound => (0, ERROR_FILE_NOT_FOUND),
        VersionFileOutcome::NoVersionResource => (0, ERROR_RESOURCE_DATA_NOT_FOUND),
        VersionFileOutcome::Block(raw) => {
            let raw_len = u64::try_from(raw.len()).unwrap_or(0);
            if data_va == 0 || raw_len > data_len {
                (0, ERROR_INSUFFICIENT_BUFFER)
            } else {
                crate::guest_memory::write_bytes(engine, data_va, &raw)
                    .context("failed to copy version block to guest")?;
                (1, 0)
            }
        }
    };
    state.process.last_error = last_error;
    let return_address = engine
        .return_from_win64_api(accepted)
        .context("failed to return from GetFileVersionInfo")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: accepted,
    })
}

/// Shared `VerQueryValue*` tail: walk the copied block in guest memory.
fn finish_ver_query_value(
    engine: &mut dyn wie_cpu::CpuEngine,
    block_va: u64,
    path: &str,
    buffer_out: u64,
    len_out: u64,
) -> Result<WinApiHandlerResult> {
    let accepted = if block_va == 0 || buffer_out == 0 || len_out == 0 {
        0
    } else {
        match read_version_block_from_guest(engine, block_va)? {
            None => 0,
            Some(block) => match wie_pe::resources::query_version_value(&block, path) {
                None => 0,
                Some(m) => {
                    let offset =
                        u64::try_from(m.offset).context("query offset does not fit u64")?;
                    let value_va = block_va
                        .checked_add(offset)
                        .context("query value pointer overflow")?;
                    kernel32::write_guest_u64(engine, buffer_out, value_va)
                        .context("failed to write query buffer pointer")?;
                    let len = u32::try_from(m.len).context("query length does not fit u32")?;
                    kernel32::write_guest_u32(engine, len_out, len)
                        .context("failed to write query length")?;
                    1
                }
            },
        }
    };
    let return_address = engine
        .return_from_win64_api(accepted)
        .context("failed to return from VerQueryValue")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: accepted,
    })
}

/// Read the whole guest version block (bounded by its `wLength`).
fn read_version_block_from_guest(
    engine: &mut dyn wie_cpu::CpuEngine,
    block_va: u64,
) -> Result<Option<Vec<u8>>> {
    let len = u64::from(kernel32::read_u16(engine, block_va)?);
    if len < 6 {
        return Ok(None);
    }
    let len_usize = usize::try_from(len).context("version block length does not fit usize")?;
    let len_usize = len_usize.min(MAX_GUEST_VERSION_BLOCK);
    let mut block = vec![0_u8; len_usize];
    crate::guest_memory::read_bytes(engine, block_va, &mut block)?;
    Ok(Some(block))
}

/// The language name `VerLanguageName` reports for a LANGID.
///
/// `English (United States)` for 0x0409, `German (Germany)` for 0x0407, …
/// The table mirrors the LANGID set of the repo's locale work (`user32::lang`);
/// unknown primary languages report `Unknown language (0xNNNN)` — the honest
/// Windows format, never a fabricated name.
fn ver_language_name_for_langid(langid: u32) -> String {
    // LANGID layout (winnt.h): primary language in the low 10 bits,
    // sublanguage in the high 6 bits.
    let primary = langid & 0x3FF;
    let sublang = langid >> 10;
    let Some(base) = primary_language_name(primary) else {
        return format!("Unknown language (0x{langid:04X})");
    };
    // Chinese is reported by script, not region.
    if primary == 0x04 {
        let script = match sublang {
            0x01 => "Traditional",
            0x02 => "Simplified",
            _ => return base.to_owned(),
        };
        return format!("Chinese ({script})");
    }
    match sublanguage_region(primary, sublang) {
        Some(region) => format!("{base} ({region})"),
        None => base.to_owned(),
    }
}

/// Primary-language names for the common LANGID primary values (ISO 639).
fn primary_language_name(primary: u32) -> Option<&'static str> {
    match primary {
        0x01 => Some("Arabic"),
        0x02 => Some("Bulgarian"),
        0x03 => Some("Catalan"),
        0x04 => Some("Chinese"),
        0x05 => Some("Czech"),
        0x06 => Some("Danish"),
        0x07 => Some("German"),
        0x08 => Some("Greek"),
        0x09 => Some("English"),
        0x0A => Some("Spanish"),
        0x0B => Some("Finnish"),
        0x0C => Some("French"),
        0x0D => Some("Hebrew"),
        0x0E => Some("Hungarian"),
        0x0F => Some("Icelandic"),
        0x10 => Some("Italian"),
        0x11 => Some("Japanese"),
        0x12 => Some("Korean"),
        0x13 => Some("Dutch"),
        0x14 => Some("Norwegian"),
        0x15 => Some("Polish"),
        0x16 => Some("Portuguese"),
        0x18 => Some("Romanian"),
        0x19 => Some("Russian"),
        0x1A => Some("Croatian"),
        0x1B => Some("Slovak"),
        0x1C => Some("Albanian"),
        0x1D => Some("Swedish"),
        0x1E => Some("Thai"),
        0x1F => Some("Turkish"),
        0x20 => Some("Urdu"),
        0x22 => Some("Ukrainian"),
        0x2A => Some("Vietnamese"),
        _ => None,
    }
}

/// Region suffix for the common `<primary><sublang>` LANGID combinations.
fn sublanguage_region(primary: u32, sublang: u32) -> Option<&'static str> {
    match (primary, sublang) {
        (0x09, 0x01) => Some("United States"),
        (0x09, 0x02) => Some("United Kingdom"),
        (0x09, 0x03) => Some("Australia"),
        (0x09, 0x04) => Some("Canada"),
        (0x07, 0x01) => Some("Germany"),
        (0x07, 0x02) => Some("Switzerland"),
        (0x07, 0x03) => Some("Austria"),
        (0x0A, 0x01) => Some("Spain"),
        (0x0A, 0x02) => Some("Mexico"),
        (0x0C, 0x01) => Some("France"),
        (0x0C, 0x02) => Some("Belgium"),
        (0x0C, 0x03) => Some("Canada"),
        (0x0C, 0x04) => Some("Switzerland"),
        (0x10, 0x01) => Some("Italy"),
        (0x11, 0x01) => Some("Japan"),
        (0x12, 0x01) => Some("Korea"),
        (0x13, 0x01) => Some("Netherlands"),
        (0x13, 0x02) => Some("Belgium"),
        (0x14, 0x01) => Some("Bokmål"),
        (0x14, 0x02) => Some("Nynorsk"),
        (0x16, 0x01) => Some("Brazil"),
        (0x16, 0x02) => Some("Portugal"),
        (0x19, 0x01) => Some("Russia"),
        (0x1D, 0x01) => Some("Sweden"),
        (0x1E, 0x01) => Some("Thailand"),
        (0x1F, 0x01) => Some("Turkey"),
        (0x22, 0x01) => Some("Ukraine"),
        (0x2A, 0x01) => Some("Vietnam"),
        _ => None,
    }
}

/// Join a Windows directory and file name into a guest path.
fn join_guest_path(dir: &str, file: &str) -> String {
    if file.is_empty() {
        return dir.to_owned();
    }
    if dir.is_empty() {
        return file.to_owned();
    }
    if file.contains(['\\', '/', ':']) {
        return file.to_owned();
    }
    format!("{dir}\\{file}")
}

/// `VerFindFile` core: search the standard directories for `file`.
///
/// Returns `(flags, located_dir)`. The search order is the documented one
/// minus the PATH fallback: application directory, current directory, Windows
/// directory, System32.
fn find_file_dirs(state: &WinApiState, file: &str) -> (u32, String) {
    let mut dirs = Vec::new();
    if !state.process.main_module_path.is_empty() {
        dirs.push(crate::vfs::guest_parent(&state.process.main_module_path));
    }
    dirs.push(String::from_utf16_lossy(
        &state.file_io.current_directory_wide,
    ));
    dirs.push(crate::vfs::GUEST_WINDOWS_DIR.to_owned());
    dirs.push(crate::vfs::GUEST_SYSTEM_DIR.to_owned());
    for dir in dirs {
        let candidate = join_guest_path(&dir, file);
        if read_target_bytes(state, &candidate).is_some() {
            return (0, dir);
        }
    }
    (VFF_NOTFOUND, String::new())
}

/// Write one optional directory string, reporting `VFF_BUFFTOOSMALL` when the
/// caller's buffer cannot hold it (the buffer length is still updated to the
/// required size, `GetTempPath`-style).
fn write_dir_out(
    engine: &mut dyn wie_cpu::CpuEngine,
    buf_va: u64,
    len_va: u64,
    dir: &str,
) -> Result<u32> {
    if len_va == 0 {
        // Nothing to report back.
        return Ok(0);
    }
    let capacity = usize::try_from(u64::from(kernel32::read_u32(engine, len_va)?))
        .context("directory capacity does not fit usize")?;
    let needed = dir.encode_utf16().count();
    let written = if buf_va == 0 {
        0
    } else {
        crate::guest_string::write_utf16_c_string(engine, buf_va, capacity, dir)?
    };
    let needed_u32 = u32::try_from(needed).unwrap_or(u32::MAX);
    kernel32::write_guest_u32(engine, len_va, needed_u32)?;
    Ok(if written < needed {
        VFF_BUFFTOOSMALL
    } else {
        0
    })
}

/// Validate the `FILE_VER_GET_*` flags of the `Ex` variants.
///
/// The three documented flags are accepted (they select the version resource
/// or prefetch it — WIE has one resource and no prefetch cache, so they are
/// no-ops). Unknown bits are an invalid parameter.
fn validate_ver_get_flags(flags: u32, state: &mut WinApiState) -> bool {
    if flags & !SUPPORTED_VER_GET_FLAGS == 0 {
        return true;
    }
    state.process.last_error = ERROR_INVALID_PARAMETER;
    false
}

// ── Handlers (Win64 register ABI) ────────────────────────────────────────

/// Which character encoding an A/W API pair uses for its string parameters.
#[derive(Debug, Clone, Copy)]
enum StringEncoding {
    /// UTF-16LE (`…W` variants).
    Wide,
    /// The ANSI code page — CP1252 decode/encode (`…A` variants).
    Ansi,
}

impl StringEncoding {
    /// Read a NUL-terminated guest string of this encoding, capped at `max`
    /// units.
    fn read_string(
        self,
        engine: &mut dyn wie_cpu::CpuEngine,
        va: u64,
        max: usize,
    ) -> Result<String> {
        match self {
            Self::Wide => read_wide_string_from_cpu(engine, va, max),
            Self::Ansi => read_ansi_string_from_cpu(engine, va, max),
        }
    }

    /// Encoded length in guest units (UTF-16 code units or CP1252 bytes).
    fn encoded_len(self, text: &str) -> usize {
        match self {
            Self::Wide => text.encode_utf16().count(),
            Self::Ansi => crate::guest_string::encode_cp1252(text).len(),
        }
    }

    /// Write `text` as a NUL-terminated string of this encoding.
    fn write_c_string(
        self,
        engine: &mut dyn wie_cpu::CpuEngine,
        va: u64,
        capacity: usize,
        text: &str,
    ) -> Result<usize> {
        match self {
            Self::Wide => crate::guest_string::write_utf16_c_string(engine, va, capacity, text),
            Self::Ansi => crate::guest_string::write_ansi_c_string(engine, va, capacity, text),
        }
    }
}

/// Resolve the `path` a version call was given to a full guest path.
///
/// The real API loads the file with `LoadLibraryEx(…, LOAD_LIBRARY_AS_DATAFILE)`,
/// so a bare file name is looked up the way a DLL is — application directory,
/// System32, Windows directory, then the current directory — rather than only
/// in the current directory. Chromium asks for `kernelbase.dll` by bare name
/// and `CHECK`s that it has a version. A bare name found nowhere but
/// implemented by WIE resolves to System32, where [`load_version_block`] gives
/// it the guest OS version.
fn resolve_guest_path(state: &WinApiState, path: &str) -> String {
    let cwd = String::from_utf16_lossy(&state.file_io.current_directory_wide);
    if path.is_empty() || path.contains(['\\', '/', ':']) {
        return kernel32::resolve_full_windows_path(&cwd, path);
    }
    let mut dirs = Vec::with_capacity(4);
    if !state.process.main_module_path.is_empty() {
        dirs.push(crate::vfs::guest_parent(&state.process.main_module_path));
    }
    dirs.push(crate::vfs::GUEST_SYSTEM_DIR.to_owned());
    dirs.push(crate::vfs::GUEST_WINDOWS_DIR.to_owned());
    dirs.push(cwd.clone());
    for dir in &dirs {
        let candidate = join_guest_path(dir, path);
        if read_target_bytes(state, &candidate).is_some() {
            return candidate;
        }
    }
    if crate::dispatch_table::is_winapi_library(path) {
        return join_guest_path(crate::vfs::GUEST_SYSTEM_DIR, path);
    }
    kernel32::resolve_full_windows_path(&cwd, path)
}

/// The version block of a System32 DLL WIE implements on the host, which
/// has no file to read one from: `None` for any other path.
///
/// Carries the guest OS version (`GetVersionEx`'s 10.0.19045) as both file
/// and product version, and a US-English Unicode translation, which is what
/// a caller reading `\\` and `\\VarFileInfo\\Translation` needs.
fn builtin_version_block(full_path: &str) -> Option<std::sync::Arc<[u8]>> {
    let parent = crate::vfs::guest_parent(full_path);
    let parent = parent.trim_end_matches('\\');
    if !crate::vfs::paths_equal_ci(parent, crate::vfs::GUEST_SYSTEM_DIR) {
        return None;
    }
    let name = full_path.rsplit('\\').next()?;
    if !crate::dispatch_table::is_winapi_library(name) {
        return None;
    }
    let (major, minor, build) = (
        kernel32::GUEST_OS_MAJOR,
        kernel32::GUEST_OS_MINOR,
        kernel32::GUEST_OS_BUILD,
    );
    let version_ms = (major << 16) | minor;
    let version_ls = build << 16;
    let mut fixed = Vec::with_capacity(52);
    for word in [
        0xFEEF_04BD_u32, // dwSignature
        0x0001_0000,     // dwStrucVersion
        version_ms,      // dwFileVersionMS
        version_ls,      // dwFileVersionLS
        version_ms,      // dwProductVersionMS
        version_ls,      // dwProductVersionLS
        0x3F,            // dwFileFlagsMask
        0,               // dwFileFlags
        0x0004_0004,     // dwFileOS: VOS_NT_WINDOWS32
        2,               // dwFileType: VFT_DLL
        0,               // dwFileSubtype
        0,               // dwFileDateMS
        0,               // dwFileDateLS
    ] {
        fixed.extend_from_slice(&word.to_le_bytes());
    }
    let text = format!("{major}.{minor}.{build}.0");
    let strings = version_node(
        "040904B0",
        &[],
        false,
        &[
            version_text_node("FileVersion", &text),
            version_text_node("ProductVersion", &text),
            version_text_node("OriginalFilename", name),
        ],
    );
    let string_info = version_node("StringFileInfo", &[], true, &[strings]);
    // LANG_ENGLISH/SUBLANG_ENGLISH_US, code page 1200 (UTF-16).
    let translation = version_node("Translation", &[0x09, 0x04, 0xB0, 0x04], false, &[]);
    let var_info = version_node("VarFileInfo", &[], true, &[translation]);
    Some(std::sync::Arc::from(version_node(
        "VS_VERSION_INFO",
        &fixed,
        false,
        &[string_info, var_info],
    )))
}

/// One `String` node: its value is NUL-terminated UTF-16 text, measured in
/// characters.
fn version_text_node(key: &str, value: &str) -> Vec<u8> {
    let value: Vec<u8> = value
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut node = version_node(key, &value, true, &[]);
    // `wValueLength` of a text node counts characters, not bytes.
    let chars = u16::try_from(value.len() / 2).unwrap_or(u16::MAX);
    if let Some(slot) = node.get_mut(2..4) {
        slot.copy_from_slice(&chars.to_le_bytes());
    }
    node
}

/// One version-resource node: `wLength`, `wValueLength`, `wType`, the
/// NUL-terminated UTF-16 key, the value and the children, each of the last
/// three starting on a 32-bit boundary.
fn version_node(key: &str, value: &[u8], text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    fn align(node: &mut Vec<u8>) {
        while !node.len().is_multiple_of(4) {
            node.push(0);
        }
    }
    let mut node = vec![0_u8; 4];
    node.extend_from_slice(&u16::from(text).to_le_bytes());
    for unit in key.encode_utf16().chain(std::iter::once(0)) {
        node.extend_from_slice(&unit.to_le_bytes());
    }
    align(&mut node);
    node.extend_from_slice(value);
    for child in children {
        align(&mut node);
        node.extend_from_slice(child);
    }
    let length = u16::try_from(node.len()).unwrap_or(u16::MAX);
    let value_length = u16::try_from(value.len()).unwrap_or(u16::MAX);
    if let Some(slot) = node.get_mut(0..4) {
        slot[..2].copy_from_slice(&length.to_le_bytes());
        slot[2..].copy_from_slice(&value_length.to_le_bytes());
    }
    node
}

/// Shared `GetFileVersionInfoSize*` body (`api` names the variant for errors).
fn get_file_version_info_size(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let file_va = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let handle_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let path = encoding.read_string(engine, file_va, 1024)?;
    let full_path = resolve_guest_path(state, &path);
    finish_version_size(engine, state, &full_path, handle_va)
}

/// Handles `VERSION.dll!GetFileVersionInfoSizeW`.
pub fn handle_get_file_version_info_size_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_version_info_size(ctx, StringEncoding::Wide, "GetFileVersionInfoSizeW")
}

/// Handles `VERSION.dll!GetFileVersionInfoSizeA`.
pub fn handle_get_file_version_info_size_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_version_info_size(ctx, StringEncoding::Ansi, "GetFileVersionInfoSizeA")
}

/// Shared `GetFileVersionInfoSizeEx*` body.
fn get_file_version_info_size_ex(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let flags = kernel32::low_u32(
        engine
            .read_rcx()
            .with_context(|| format!("failed to read RCX for {api_name}"))?,
        &format!("{api_name} dwFlags"),
    )?;
    if !validate_ver_get_flags(flags, state) {
        return finish_zero(engine, api_name);
    }
    let file_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let handle_va = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;
    let path = encoding.read_string(engine, file_va, 1024)?;
    let full_path = resolve_guest_path(state, &path);
    finish_version_size(engine, state, &full_path, handle_va)
}

/// Handles `VERSION.dll!GetFileVersionInfoSizeExW`.
pub fn handle_get_file_version_info_size_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_version_info_size_ex(ctx, StringEncoding::Wide, "GetFileVersionInfoSizeExW")
}

/// Handles `VERSION.dll!GetFileVersionInfoSizeExA`.
pub fn handle_get_file_version_info_size_ex_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_version_info_size_ex(ctx, StringEncoding::Ansi, "GetFileVersionInfoSizeExA")
}

/// Shared `GetFileVersionInfo*` body.
fn get_file_version_info(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let file_va = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let _handle = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let data_len = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;
    let data_va = engine
        .read_r9()
        .with_context(|| format!("failed to read R9 for {api_name}"))?;
    let path = encoding.read_string(engine, file_va, 1024)?;
    let full_path = resolve_guest_path(state, &path);
    finish_version_info(engine, state, &full_path, data_len, data_va)
}

/// Handles `VERSION.dll!GetFileVersionInfoW`.
pub fn handle_get_file_version_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_file_version_info(ctx, StringEncoding::Wide, "GetFileVersionInfoW")
}

/// Handles `VERSION.dll!GetFileVersionInfoA`.
pub fn handle_get_file_version_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_file_version_info(ctx, StringEncoding::Ansi, "GetFileVersionInfoA")
}

/// Shared `GetFileVersionInfoEx*` body.
fn get_file_version_info_ex(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let flags = kernel32::low_u32(
        engine
            .read_rcx()
            .with_context(|| format!("failed to read RCX for {api_name}"))?,
        &format!("{api_name} dwFlags"),
    )?;
    if !validate_ver_get_flags(flags, state) {
        return finish_zero(engine, api_name);
    }
    let file_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let _handle = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;
    let data_len = engine
        .read_r9()
        .with_context(|| format!("failed to read R9 for {api_name}"))?;
    let data_va = arg(engine, 4)?; // 5th arg
    let path = encoding.read_string(engine, file_va, 1024)?;
    let full_path = resolve_guest_path(state, &path);
    finish_version_info(engine, state, &full_path, data_len, data_va)
}

/// Handles `VERSION.dll!GetFileVersionInfoExW`.
pub fn handle_get_file_version_info_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_version_info_ex(ctx, StringEncoding::Wide, "GetFileVersionInfoExW")
}

/// Handles `VERSION.dll!GetFileVersionInfoExA`.
pub fn handle_get_file_version_info_ex_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_version_info_ex(ctx, StringEncoding::Ansi, "GetFileVersionInfoExA")
}

/// Shared `VerQueryValue*` body.
fn ver_query_value(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let block_va = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let path_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let buffer_out = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;
    let len_out = engine
        .read_r9()
        .with_context(|| format!("failed to read R9 for {api_name}"))?;
    let path = encoding.read_string(engine, path_va, 1024)?;
    finish_ver_query_value(engine, block_va, &path, buffer_out, len_out)
}

/// Handles `VERSION.dll!VerQueryValueW`.
pub fn handle_ver_query_value_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_query_value(ctx, StringEncoding::Wide, "VerQueryValueW")
}

/// Handles `VERSION.dll!VerQueryValueA`.
///
/// The A-path is decoded via the shared CP1252 path (UTF-8 literals first).
pub fn handle_ver_query_value_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_query_value(ctx, StringEncoding::Ansi, "VerQueryValueA")
}

/// Handles `VERSION.dll!GetFileVersionInfoByHandleW`.
///
/// Reads the version resource of an already-open `CreateFile` handle. The
/// handle-based path is exempt from the bottle policy, like `ReadFile`.
pub fn handle_get_file_version_info_by_handle_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for GetFileVersionInfoByHandleW")?;
    let _handle_arg = engine
        .read_rdx()
        .context("failed to read RDX for GetFileVersionInfoByHandleW")?;
    let data_len = engine
        .read_r8()
        .context("failed to read R8 for GetFileVersionInfoByHandleW")?;
    let data_va = engine
        .read_r9()
        .context("failed to read R9 for GetFileVersionInfoByHandleW")?;
    let Some(bytes) = read_open_handle_bytes(state, handle) else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return finish_zero(engine, "GetFileVersionInfoByHandleW");
    };
    // Same read as `load_version_block`; this handler used to carry its own
    // copy of the parse-and-walk.
    let Some(raw) = version_block_of(&bytes) else {
        state.process.last_error = ERROR_RESOURCE_DATA_NOT_FOUND;
        return finish_zero(engine, "GetFileVersionInfoByHandleW");
    };
    let raw_len = u64::try_from(raw.len()).unwrap_or(0);
    let accepted = if data_va == 0 || raw_len > data_len {
        state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
        0
    } else {
        crate::guest_memory::write_bytes(engine, data_va, &raw)
            .context("failed to copy version block to guest")?;
        state.process.last_error = 0;
        1
    };
    ctx.finish(accepted)
}

/// Handles `VERSION.dll!GetFileVersionInfoByHandleA` (identical body).
pub fn handle_get_file_version_info_by_handle_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_get_file_version_info_by_handle_w(ctx)
}

/// Shared `VerLanguageName*` body.
fn ver_language_name(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let lang = kernel32::low_u32(
        engine
            .read_rcx()
            .with_context(|| format!("failed to read RCX for {api_name}"))?,
        &format!("{api_name} wLang"),
    )?;
    let buffer = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let cch = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;
    let name = ver_language_name_for_langid(lang);
    let cch_usize =
        usize::try_from(cch).with_context(|| format!("{api_name} cch does not fit usize"))?;
    let _written = encoding.write_c_string(engine, buffer, cch_usize, &name)?;
    // The full encoded length excluding NUL — the "required size" contract
    // even when a small buffer truncated the write.
    ctx.finish(u64::try_from(encoding.encoded_len(&name)).unwrap_or(0))
}

/// Handles `VERSION.dll!VerLanguageNameW`.
pub fn handle_ver_language_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_language_name(ctx, StringEncoding::Wide, "VerLanguageNameW")
}

/// Handles `VERSION.dll!VerLanguageNameA`.
pub fn handle_ver_language_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_language_name(ctx, StringEncoding::Ansi, "VerLanguageNameA")
}

/// Shared `VerFindFile*` body.
fn ver_find_file(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _flags = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let file_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let cur_dir_va = arg(engine, 4)?;
    let cur_dir_len_va = arg(engine, 5)?;
    let dest_dir_va = arg(engine, 6)?;
    let dest_dir_len_va = arg(engine, 7)?;
    let file = encoding.read_string(engine, file_va, 1024)?;
    let (mut flags, located) = find_file_dirs(state, &file);
    // Report the located directory; the dest dir is a Windows-versioning
    // concept WIE does not model, so it stays empty (documented above).
    flags |= write_dir_out(engine, cur_dir_va, cur_dir_len_va, &located)?;
    flags |= write_dir_out(engine, dest_dir_va, dest_dir_len_va, "")?;
    ctx.finish(u64::from(flags))
}

/// Handles `VERSION.dll!VerFindFileW`.
pub fn handle_ver_find_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_find_file(ctx, StringEncoding::Wide, "VerFindFileW")
}

/// Handles `VERSION.dll!VerFindFileA`.
pub fn handle_ver_find_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_find_file(ctx, StringEncoding::Ansi, "VerFindFileA")
}

/// `VerInstallFile` core: really copy the source into the destination dir.
fn install_file(
    state: &WinApiState,
    src_dir: &str,
    src_file: &str,
    dest_dir: &str,
    dest_file: &str,
) -> Result<u32> {
    let src_guest = join_guest_path(src_dir, src_file);
    let Some(src_bytes) = read_target_bytes(state, &src_guest) else {
        return Ok(VIF_SRCFILENOTFOUND);
    };
    let dest_guest = join_guest_path(dest_dir, dest_file);
    let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &dest_guest) else {
        return Ok(VIF_CANNOTCREATE);
    };
    match crate::vfs::create_host_file(&map.host)
        .and_then(|_| std::fs::write(&map.host, src_bytes.as_ref()))
    {
        Ok(()) => Ok(0),
        Err(_) => Ok(VIF_CANNOTCREATE),
    }
}

/// Shared `VerInstallFile*` body: really copy the source into the destination
/// dir, then report the temp file (the destination itself).
fn ver_install_file(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _flags = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let src_file_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let dest_file_va = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;
    let src_dir_va = engine
        .read_r9()
        .with_context(|| format!("failed to read R9 for {api_name}"))?;
    let dest_dir_va = arg(engine, 4)?;
    let tmp_file_va = arg(engine, 6)?;
    let tmp_file_len_va = arg(engine, 7)?;
    let src_file = encoding.read_string(engine, src_file_va, 1024)?;
    let dest_file = encoding.read_string(engine, dest_file_va, 1024)?;
    let src_dir = encoding.read_string(engine, src_dir_va, 1024)?;
    let dest_dir = encoding.read_string(engine, dest_dir_va, 1024)?;
    let mut flags = install_file(state, &src_dir, &src_file, &dest_dir, &dest_file)?;
    // The temp file is the destination file itself (WIE copies in place —
    // there is no two-phase temp-then-rename dance to report).
    let capacity = if tmp_file_len_va == 0 {
        0
    } else {
        usize::try_from(u64::from(kernel32::read_u32(engine, tmp_file_len_va)?))
            .with_context(|| format!("{api_name} temp length does not fit usize"))?
    };
    let needed = encoding.encoded_len(&dest_file);
    let written = if tmp_file_va == 0 {
        0
    } else {
        encoding.write_c_string(engine, tmp_file_va, capacity, &dest_file)?
    };
    if tmp_file_len_va != 0 {
        kernel32::write_guest_u32(
            engine,
            tmp_file_len_va,
            u32::try_from(needed).unwrap_or(u32::MAX),
        )?;
    }
    if written < needed {
        flags |= VIF_BUFFTOOSMALL;
    }
    ctx.finish(u64::from(flags))
}

/// Handles `VERSION.dll!VerInstallFileW`.
pub fn handle_ver_install_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_install_file(ctx, StringEncoding::Wide, "VerInstallFileW")
}

/// Handles `VERSION.dll!VerInstallFileA`.
pub fn handle_ver_install_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ver_install_file(ctx, StringEncoding::Ansi, "VerInstallFileA")
}

/// Return 0 with the current last-error already set.
fn finish_zero(engine: &mut dyn wie_cpu::CpuEngine, api_name: &str) -> Result<WinApiHandlerResult> {
    let return_address = engine
        .return_from_win64_api(0)
        .with_context(|| format!("failed to return from {api_name}"))?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: 0,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::ProcessState;

    #[test]
    fn language_names_cover_the_common_langids() {
        assert_eq!(
            ver_language_name_for_langid(0x0409),
            "English (United States)"
        );
        assert_eq!(
            ver_language_name_for_langid(0x0809),
            "English (United Kingdom)"
        );
        assert_eq!(ver_language_name_for_langid(0x0407), "German (Germany)");
        assert_eq!(ver_language_name_for_langid(0x040C), "French (France)");
        assert_eq!(ver_language_name_for_langid(0x0419), "Russian (Russia)");
        assert_eq!(ver_language_name_for_langid(0x0411), "Japanese (Japan)");
        // Neutral sublanguage 0 reports the bare primary name.
        assert_eq!(ver_language_name_for_langid(0x0009), "English");
        assert_eq!(ver_language_name_for_langid(0x0007), "German");
        // Chinese is script-reported; an unknown primary is honestly flagged.
        assert_eq!(ver_language_name_for_langid(0x0804), "Chinese (Simplified)");
        assert_eq!(
            ver_language_name_for_langid(0x0404),
            "Chinese (Traditional)"
        );
        assert_eq!(
            ver_language_name_for_langid(0x0FFF),
            "Unknown language (0x0FFF)"
        );
    }

    /// The A-path decode feeds the query walk: CP1252 byte 0xE9 (é) must
    /// reach the walk as the same char the UTF-16 block stores.
    #[test]
    fn a_path_cp1252_decode_feeds_the_query() {
        let path = crate::guest_string::decode_ansi_lossy(b"\\StringFileInfo\\040904b0\\caf\xE9");
        assert_eq!(path, r"\StringFileInfo\040904b0\café");
    }

    #[test]
    fn ver_get_flags_validation() {
        let mut state = winapi_state_for_test();
        assert!(validate_ver_get_flags(0, &mut state));
        assert!(validate_ver_get_flags(FILE_VER_GET_NEUTRAL, &mut state));
        assert!(validate_ver_get_flags(
            FILE_VER_GET_NEUTRAL | FILE_VER_GET_LOCALISED | FILE_VER_GET_PREFETCHED,
            &mut state,
        ));
        // An unknown bit is rejected with ERROR_INVALID_PARAMETER.
        assert!(!validate_ver_get_flags(0x8000_0000, &mut state));
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    }

    /// A System32 DLL WIE implements has no file, and still answers the
    /// queries Chromium's `CHECK`ed `kernelbase.dll` lookup makes.
    #[test]
    fn builtin_dll_version_block_answers_the_standard_queries() {
        let block = builtin_version_block(r"C:\Windows\System32\kernelbase.dll")
            .expect("kernelbase is built in");
        let fixed = wie_pe::resources::query_version_value(&block, "\\").expect("fixed info");
        let fixed = &block[fixed.offset..fixed.offset + fixed.len];
        let word = |at: usize| u32::from_le_bytes(fixed[at..at + 4].try_into().expect("word"));
        assert_eq!(word(0), 0xFEEF_04BD);
        assert_eq!(word(8), 10 << 16);
        assert_eq!(word(12), 19045 << 16);
        let translation =
            wie_pe::resources::query_version_value(&block, r"\VarFileInfo\Translation")
                .expect("translation");
        assert_eq!(
            &block[translation.offset..translation.offset + translation.len],
            &[0x09, 0x04, 0xB0, 0x04]
        );
        assert!(
            wie_pe::resources::query_version_value(&block, r"\StringFileInfo\040904B0\FileVersion")
                .is_some()
        );
        assert!(builtin_version_block(r"C:\Program Files\App\kernelbase.dll").is_none());
        assert!(builtin_version_block(r"C:\Windows\System32\notbuiltin.dll").is_none());
    }

    #[test]
    fn join_paths() {
        assert_eq!(join_guest_path(r"C:\App", "app.exe"), r"C:\App\app.exe");
        assert_eq!(join_guest_path(r"C:\App", r"D:\x\y.dll"), r"D:\x\y.dll");
        assert_eq!(join_guest_path("", "app.exe"), "app.exe");
        assert_eq!(join_guest_path(r"C:\App", ""), r"C:\App");
    }

    /// Minimal `WinApiState` for the pure-function tests above.
    fn winapi_state_for_test() -> WinApiState {
        WinApiState {
            display: crate::DisplayMetrics::default(),
            process: ProcessState {
                last_error: 0,
                ..winapi_state_default().process
            },
            ..winapi_state_default()
        }
    }

    /// `version.dll` needs `main_module_file_name` / `main_module_path` seeded
    /// (it reads them via `GetModuleFileName`), which the shared default does
    /// not do — so this is the shared default plus those two fields.
    fn winapi_state_default() -> WinApiState {
        let base = crate::state::tests::winapi_state_default();
        WinApiState {
            process: ProcessState {
                main_module_file_name: "app.exe".to_owned(),
                main_module_path: r"C:\app.exe".to_owned(),
                ..base.process
            },
            ..base
        }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn mounted_file_is_stamped_against_the_mount_and_revalidated() -> Result<()> {
        let host = std::env::temp_dir().join(format!("wie-version-cache-{}", std::process::id()));
        std::fs::write(&host, b"one")?;
        let mut state = crate::state::tests::winapi_state_default();
        state.file_io.host_file_mounts.push(crate::HostFileMount {
            guest_path: r"C:\mounted.dll".to_owned(),
            host_path: host.clone(),
        });
        load_version_block(&mut state, r"C:\mounted.dll")?;
        std::fs::write(&host, b"three")?;
        load_version_block(&mut state, r"C:\mounted.dll")?;
        let cached = state
            .file_io
            .version_blocks
            .get(r"c:\mounted.dll")
            .map(|entry| (entry.source.clone(), entry.len));
        std::fs::remove_file(&host)?;
        let gone = load_version_block(&mut state, r"C:\mounted.dll")?;
        assert_eq!(cached, Some((Some(host), 5)));
        assert!(matches!(gone, VersionFileOutcome::NotFound));
        Ok(())
    }

    #[test]
    fn virtual_file_is_not_cached() -> Result<()> {
        let mut state = crate::state::tests::winapi_state_default();
        state.file_io.virtual_files.push(crate::VirtualGuestFile {
            guest_path: r"C:\virtual.dll".to_owned(),
            bytes: b"not a PE".to_vec(),
        });
        let outcome = load_version_block(&mut state, r"C:\virtual.dll")?;
        assert!(matches!(outcome, VersionFileOutcome::NoVersionResource));
        assert!(state.file_io.version_blocks.is_empty());
        Ok(())
    }
}
