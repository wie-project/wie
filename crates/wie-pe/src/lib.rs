//! PE64 inspection and loading helpers for WIE (generic PE64 userspace).

// Machine-checked gates for this crate's *production* code (CLAUDE.md "Lint
// policy", plan T1.2): no `unwrap`/`expect`/`panic`, no unchecked slice index,
// no `as` cast. This crate parses untrusted guest bytes, which is exactly where
// a panic or a silent truncation turns one malformed file into a host crash, so
// it carries the widest set of the five crates. `test` builds are exempt on
// purpose — a failing assertion in a test is supposed to panic.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::as_conversions
    )
)]

use anyhow::{Context, Result, bail};
pub use goblin::pe::PE;
use std::path::Path;

pub mod clr;
pub mod identity;
pub mod resources;
pub use clr::{
    CLR_HEADER_SIZE, ClrHeader, PeImage, assembly_as_pe64, clr_header_from_bytes,
    clr_header_from_parsed, is_il_only_bytes,
};
pub use identity::{AppIdentity, NameSource, app_identity_from_bytes, app_identity_of};
pub use resources::{
    DialogItemTemplate, DialogTemplate, IconData, IconGroup, IconGroupEntry, IconImage, ItemClass,
    MenuItemTemplate, MenuTemplate, PixelRect, RgbaImage,
};

/// COFF `Machine` type (Microsoft PE format, `IMAGE_FILE_MACHINE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Machine(u16);

impl Machine {
    /// `IMAGE_FILE_MACHINE_AMD64` (x86-64).
    pub const X64: Self = Self(0x8664);
    /// `IMAGE_FILE_MACHINE_ARM64`.
    pub const ARM64: Self = Self(0xAA64);

    /// Raw COFF `Machine` field value.
    #[must_use]
    pub const fn into_u16(self) -> u16 {
        self.0
    }
}

impl From<u16> for Machine {
    fn from(value: u16) -> Self {
        Self(value)
    }
}

/// Loader identity of a parsed PE64 image.
///
/// Entry VA is `image_base + entry_rva` (`AddressOfEntryPoint` in the optional header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeIdentity {
    /// Host path used when the image was opened (display / diagnostics)
    pub path: String,

    /// Preferred `ImageBase` from the optional header
    pub image_base: u64,

    /// `AddressOfEntryPoint` RVA
    pub entry_rva: u64,

    /// Absolute entry VA: `image_base + entry_rva`
    pub entry_va: u64,

    /// `SizeOfImage`
    pub size_of_image: u64,

    /// `SizeOfHeaders`
    pub size_of_headers: u32,

    /// `SizeOfStackReserve` — the stack a thread created without an explicit
    /// `dwStackSize` gets, as on Windows.
    ///
    /// Zero in an image that leaves it unset; the session then falls back to
    /// the toolchain default ([`wie_cpu::guest_layout`]'s — see
    /// `wie-winapi`'s stack arena).
    pub size_of_stack_reserve: u64,

    /// COFF `Machine`
    pub machine: Machine,

    /// Always true for images accepted by this crate (PE32+ only)
    pub is_pe64: bool,

    /// Number of sections
    pub section_count: usize,
}

/// Guest-visible process identity derived from the host PE path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    /// Basename used for command line / module file name (e.g. `heap_alloc.exe`)
    pub module_file_name: String,

    /// Guest full path of the main module (e.g. `C:\heap_alloc.exe`)
    pub module_path: String,

    /// Guest current directory (drive root by default, e.g. `C:\`)
    pub current_directory: String,

    /// Default command line (module basename, Windows-style)
    pub command_line: String,
}

/// Build guest process identity from a host PE path (no PE parsing).
#[must_use]
pub fn process_identity_from_host_path(host_path: &Path) -> ProcessIdentity {
    process_identity_from_host_path_with_args(host_path, &[])
}

/// Like [`process_identity_from_host_path`], appending Windows-style guest argv.
///
/// `extra_args` are arguments after argv[0] (the module basename). The resulting
/// `command_line` is suitable for `GetCommandLineA/W` (Microsoft Learn: process
/// command-line string, space-separated, quoted when needed).
///
/// The guest module path and current directory default to the `C:` drive root
/// (`C:\{name}` / `C:\`) — app-generic, not tied to any app directory. This
/// crate is the loader and has no bottle/volume knowledge, so it cannot derive
/// the guest path from the host path; the runtime crate remaps `module_path`
/// through the volume config (see `wie_winapi::host_path_to_guest`) when the
/// host path lives under a mapped volume, so an in-bottle exe's guest path
/// reflects its real location (e.g. `C:\Program Files\{name}\{name}.exe`).
#[must_use]
pub fn process_identity_from_host_path_with_args(
    host_path: &Path,
    extra_args: &[String],
) -> ProcessIdentity {
    let module_file_name = host_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("app.exe")
        .to_owned();
    let module_path = format!(r"C:\{module_file_name}");
    let current_directory = r"C:\".to_owned();
    let command_line = build_windows_command_line(&module_file_name, extra_args);
    ProcessIdentity {
        module_file_name,
        module_path,
        current_directory,
        command_line,
    }
}

/// Build a Windows-style process command line from argv[0] and extra args.
///
/// Clean-room subset of CommandLineToArgvW / CreateProcess quoting (Microsoft Learn):
/// wrap in double quotes when empty or when the token contains space/tab/`"`;
/// escape `"` as `\"` inside a quoted token, and double the backslashes that
/// would otherwise escape the quote after them.
#[must_use]
pub fn build_windows_command_line(argv0: &str, extra_args: &[String]) -> String {
    let mut out = quote_windows_arg(argv0);
    for arg in extra_args {
        out.push(' ');
        out.push_str(&quote_windows_arg(arg));
    }
    out
}

/// Quote one command-line argument for Windows CreateProcess-style cmdline.
#[must_use]
pub fn quote_windows_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty() || arg.chars().any(|c| c == ' ' || c == '\t' || c == '"');
    if !needs_quotes {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0_usize;
    for c in arg.chars() {
        if c == '"' {
            quoted.extend(std::iter::repeat_n('\\', backslashes.saturating_add(1)));
        }
        backslashes = if c == '\\' {
            backslashes.saturating_add(1)
        } else {
            0
        };
        quoted.push(c);
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

/// Where the header keeps the size of the exception directory, and the size it
/// should have, when it is not a whole number of entries.
///
/// .NET ends the table of its precompiled assemblies with a 4-byte marker,
/// which [`PE::parse`] refuses.
#[must_use]
pub fn uneven_exception_directory(bytes: &[u8]) -> Option<(usize, u32)> {
    /// `IMAGE_DOS_HEADER::e_lfanew`.
    const HEADER_OFFSET_AT: usize = 0x3C;
    /// `IMAGE_RUNTIME_FUNCTION_ENTRY`.
    const ENTRY_SIZE: u32 = 12;
    /// From the PE signature to the optional header.
    const OPTIONAL_AT: usize = 4 + 20;
    /// `IMAGE_NT_OPTIONAL_HDR64_MAGIC`.
    const PE64: u16 = 0x20B;
    /// From there to `DataDirectory[IMAGE_DIRECTORY_ENTRY_EXCEPTION].Size`.
    const SIZE_AT: usize = 112 + 3 * 8 + 4;
    let dword = |at: usize| {
        bytes
            .get(at..)?
            .first_chunk()
            .copied()
            .map(u32::from_le_bytes)
    };
    let optional = usize::try_from(dword(HEADER_OFFSET_AT)?)
        .ok()?
        .checked_add(OPTIONAL_AT)?;
    if bytes.get(optional..)?.first_chunk() != Some(&PE64.to_le_bytes()) {
        return None;
    }
    let at = optional.checked_add(SIZE_AT)?;
    let size = dword(at)?;
    let rest = size.checked_rem(ENTRY_SIZE)?;
    (rest != 0).then(|| (at, size.saturating_sub(rest)))
}

/// Whether the image is a console program, going by its header alone.
#[must_use]
pub fn is_console_program(bytes: &[u8]) -> bool {
    /// `IMAGE_DOS_HEADER::e_lfanew`.
    const HEADER_OFFSET_AT: usize = 0x3C;
    /// From the PE signature to `IMAGE_OPTIONAL_HEADER64::Subsystem`.
    const SUBSYSTEM_AT: usize = 4 + 20 + 68;
    const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;
    let subsystem = || {
        let at = bytes.get(HEADER_OFFSET_AT..)?.first_chunk::<4>()?;
        let header = usize::try_from(u32::from_le_bytes(*at)).ok()?;
        let field = bytes.get(header.checked_add(SUBSYSTEM_AT)?..)?;
        field.first_chunk::<2>().copied().map(u16::from_le_bytes)
    };
    subsystem() == Some(IMAGE_SUBSYSTEM_WINDOWS_CUI)
}

/// Parse PE64 bytes and return loader identity (image base + entry).
pub fn pe_identity_from_bytes(path: &Path, bytes: &[u8]) -> Result<PeIdentity> {
    let pe = PE::parse(bytes).context("failed to parse PE image")?;
    pe_identity_from_parsed(&pe, path, bytes)
}

/// Extract loader identity from a pre-parsed PE without re-parsing.
pub fn pe_identity_from_parsed(pe: &PE<'_>, path: &Path, _bytes: &[u8]) -> Result<PeIdentity> {
    ensure_pe64(pe)?;

    let image_base = u64::try_from(pe.image_base).context("image base does not fit into u64")?;
    let entry_rva = u64::try_from(pe.entry).context("entry point does not fit into u64")?;
    let entry_va = image_base
        .checked_add(entry_rva)
        .context("entry point VA overflow")?;

    let optional_header = pe
        .header
        .optional_header
        .as_ref()
        .context("PE image has no optional header")?;

    let size_of_image = u64::from(optional_header.windows_fields.size_of_image);
    let size_of_headers = optional_header.windows_fields.size_of_headers;
    let size_of_stack_reserve = u64::from(optional_header.windows_fields.size_of_stack_reserve);

    Ok(PeIdentity {
        path: path.display().to_string(),
        image_base,
        entry_rva,
        entry_va,
        size_of_image,
        size_of_headers,
        size_of_stack_reserve,
        machine: Machine::from(pe.header.coff_header.machine),
        is_pe64: true,
        section_count: pe.sections.len(),
    })
}

/// Ensure the image is PE64 (PE32+); PE32 is rejected by this crate.
fn ensure_pe64(pe: &PE<'_>) -> Result<()> {
    if !pe.is_64 {
        bail!("expected PE64 image, got PE32");
    }
    Ok(())
}

/// Read a PE file's bytes with a standard contextual error.
fn read_pe_file(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("failed to read PE file: {}", path.display()))
}

/// Read a PE64 file and return loader identity.
pub fn pe_identity_from_file(path: &Path) -> Result<PeIdentity> {
    let bytes = read_pe_file(path)?;
    pe_identity_from_bytes(path, &bytes)
}

/// Basic `PE` image information needed before loading the executable.
#[derive(Debug, Clone)]
pub struct PeImageSummary {
    /// Input file path
    pub path: String,

    /// Whether the image is `PE64`
    pub is_pe64: bool,

    /// `COFF` machine field
    pub machine: Machine,

    /// Preferred image base
    pub image_base: u64,

    /// `AddressOfEntryPoint` RVA
    pub entry_rva: u64,

    /// Absolute entry point virtual address (`image_base + entry_rva`; see [`PeIdentity::entry_va`])
    pub entry_point_va: u64,

    /// Number of sections
    pub section_count: usize,

    /// Number of imported libraries
    pub library_count: usize,

    /// Number of imported functions
    pub import_count: usize,
}

/// `PE` section metadata needed for image mapping.
#[derive(Debug, Clone)]
pub struct PeSectionSummary {
    /// Section name
    pub name: String,

    /// Section virtual address relative to image base
    pub virtual_address: u32,

    /// Section virtual size
    pub virtual_size: u32,

    /// Section raw file offset
    pub pointer_to_raw_data: u32,

    /// Section raw file size
    pub size_of_raw_data: u32,

    /// Absolute section virtual address
    pub virtual_address_va: u64,
}

/// COFF section characteristics (`IMAGE_SCN_*`, Microsoft PE format).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionCharacteristics(u32);

impl SectionCharacteristics {
    /// `IMAGE_SCN_MEM_EXECUTE`.
    pub const EXECUTE: Self = Self(0x2000_0000);
    /// `IMAGE_SCN_MEM_READ`.
    pub const READ: Self = Self(0x4000_0000);
    /// `IMAGE_SCN_MEM_WRITE`.
    pub const WRITE: Self = Self(0x8000_0000);

    /// Raw `IMAGE_SCN_*` bitmask.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Whether all bits of `flag` are set.
    #[must_use]
    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }
}

// Windows PAGE_* (subset used for PE final protects; matches `wie_cpu::protect`).
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READ: u32 = 0x20;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;

/// One section in a [`PeMapPlan`] with final guest protect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeSectionMap {
    /// Section name (e.g. `.text`)
    pub name: String,
    /// Section RVA (`VirtualAddress`)
    pub va: u32,
    /// `VirtualSize` (bytes)
    pub virtual_size: u32,
    /// Raw file offset
    pub pointer_to_raw_data: u32,
    /// Raw size on disk
    pub size_of_raw_data: u32,
    /// COFF `Characteristics`
    pub characteristics: u32,
    /// Derived Windows `PAGE_*` for post-load protect
    pub final_protect: u32,
}

/// Plan for mapping a PE image into guest memory: section layout and page protects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeMapPlan {
    /// Preferred image base
    pub image_base: u64,
    /// `SizeOfImage`
    pub size_of_image: u64,
    /// `SizeOfHeaders`
    pub header_size: u32,
    /// Section map entries with final protects
    pub sections: Vec<PeSectionMap>,
    /// RVA and size of the unwind table, `IMAGE_DIRECTORY_ENTRY_EXCEPTION`:
    /// most images give it a `.pdata` section, .NET's compiled ones do not
    pub exception_table: Option<(u32, u32)>,
}

impl PeMapPlan {
    /// Final protect for PE headers after load (`PAGE_READONLY`).
    #[must_use]
    pub fn header_protect() -> u32 {
        PAGE_READONLY
    }

    /// Absolute VA of section `i`, if present.
    pub fn section_va(&self, i: usize) -> Result<u64, PeMapError> {
        let section = self
            .sections
            .get(i)
            .ok_or(PeMapError::InvalidSectionIndex {
                index: i,
                count: self.sections.len(),
            })?;
        self.image_base
            .checked_add(u64::from(section.va))
            .ok_or(PeMapError::Overflow { what: "section VA" })
    }
}

/// Map COFF section characteristics to a Windows `PAGE_*` protect value.
///
/// Uses only documented `IMAGE_SCN_MEM_{EXECUTE,READ,WRITE}` bits.
#[must_use]
pub fn protect_from_section_characteristics(characteristics: u32) -> u32 {
    let chars = SectionCharacteristics(characteristics);
    let executable = chars.contains(SectionCharacteristics::EXECUTE);
    let readable = chars.contains(SectionCharacteristics::READ);
    let writable = chars.contains(SectionCharacteristics::WRITE);
    match (readable, writable, executable) {
        (_, true, true) => PAGE_EXECUTE_READWRITE,
        (true, false, true) => PAGE_EXECUTE_READ,
        (_, true, false) => PAGE_READWRITE,
        (true, false, false) => PAGE_READONLY,
        (false, false, true) => PAGE_EXECUTE_READ, // exec-only → XR for fetch/read of code
        (false, false, false) => PAGE_NOACCESS,
    }
}

/// Build a [`PeMapPlan`] from a PE file on disk.
pub fn pe_map_plan_from_file(path: &Path) -> Result<PeMapPlan> {
    let bytes = read_pe_file(path)?;
    pe_map_plan_from_bytes(&bytes)
}

/// Build a [`PeMapPlan`] from PE bytes.
pub fn pe_map_plan_from_bytes(bytes: &[u8]) -> Result<PeMapPlan> {
    let pe = PE::parse(bytes).context("failed to parse PE image")?;
    pe_map_plan_from_parsed(&pe, bytes)
}

/// Build a [`PeMapPlan`] from a pre-parsed PE (no re-parse).
///
/// Use this when the caller already parsed the bytes ([`PE::parse`]); the
/// `_from_bytes` / `_from_file` forms re-parse.
pub fn pe_map_plan_from_parsed(pe: &PE<'_>, bytes: &[u8]) -> Result<PeMapPlan> {
    ensure_pe64(pe)?;
    let identity = pe_identity_from_parsed(pe, Path::new("<memory>"), bytes)?;
    let mut sections = Vec::with_capacity(pe.sections.len());
    for section in &pe.sections {
        let name = section
            .name()
            .context("failed to read section name")?
            .to_owned();
        let characteristics = section.characteristics;
        sections.push(PeSectionMap {
            name,
            va: section.virtual_address,
            virtual_size: section.virtual_size,
            pointer_to_raw_data: section.pointer_to_raw_data,
            size_of_raw_data: section.size_of_raw_data,
            characteristics,
            final_protect: protect_from_section_characteristics(characteristics),
        });
    }
    Ok(PeMapPlan {
        image_base: identity.image_base,
        size_of_image: identity.size_of_image,
        header_size: identity.size_of_headers,
        sections,
        exception_table: pe
            .header
            .optional_header
            .and_then(|header| header.data_directories.get_exception_table().copied())
            .map(|table| (table.virtual_address, table.size)),
    })
}

/// Page-aligned half-open range `[start, end)` within `size_of_image` for a
/// section/header span starting at `rva` with `len` bytes.
#[must_use]
pub fn page_align_image_range(rva: u64, len: u64, size_of_image: u64) -> Option<(u64, u64)> {
    const PAGE: u64 = 0x1000;
    if len == 0 || rva >= size_of_image {
        return None;
    }
    let end = (rva.saturating_add(len)).min(size_of_image);
    let start = rva / PAGE * PAGE;
    // Clamp end to size_of_image rounded up to page within image mapping.
    let img_end = size_of_image.div_ceil(PAGE).saturating_mul(PAGE);
    let end_aligned = end.div_ceil(PAGE).saturating_mul(PAGE).min(img_end);
    if end_aligned <= start {
        return None;
    }
    Some((start, end_aligned))
}

/// Imported `PE` function metadata.
#[derive(Debug, Clone)]
pub struct PeImportSummary {
    /// Imported library name
    pub library: String,

    /// Imported function name
    pub name: String,

    /// Imported ordinal. Zero usually means name import
    pub ordinal: u16,

    /// Import address table slot virtual address
    pub iat_slot_va: u64,

    /// Import address table slot relative virtual address
    pub iat_slot_rva: u64,

    /// Hint/name table relative virtual address
    pub hint_name_rva: Option<u64>,
}

/// Loaded `PE` image layout prepared for runtime mapping.
#[derive(Debug, Clone)]
pub struct PeLoadedImageSummary {
    /// Preferred image base (from PE optional header)
    pub image_base: u64,

    /// `AddressOfEntryPoint` RVA (from PE optional header)
    pub entry_rva: u64,

    /// Absolute entry point virtual address (`image_base + entry_rva`; see [`PeIdentity::entry_va`])
    pub entry_point_va: u64,

    /// Total image size in memory
    pub image_size: usize,

    /// Number of copied header bytes
    pub header_size: usize,

    /// Number of sections copied into the memory image
    pub section_count: usize,
}

/// Patched fake import entry.
#[derive(Debug, Clone)]
pub struct PePatchedImport {
    /// Imported library name
    pub library: String,

    /// Imported function name, or an `ORDINAL` label
    pub name: String,

    /// Runtime `IAT` slot virtual address
    pub iat_slot_va: u64,

    /// Runtime `IAT` slot relative virtual address
    pub iat_slot_rva: u64,

    /// Fake API target virtual address written into the `IAT` slot
    pub fake_target_va: u64,
}

/// Read and inspect a `PE` image from disk.
pub fn inspect_pe_file(path: &Path) -> Result<PeImageSummary> {
    let bytes = read_pe_file(path)?;

    inspect_pe_bytes(path, &bytes)
}

/// Inspect a `PE` image from bytes.
pub fn inspect_pe_bytes(path: &Path, bytes: &[u8]) -> Result<PeImageSummary> {
    let pe = PE::parse(bytes).context("failed to parse PE image")?;
    ensure_pe64(&pe)?;
    let identity = pe_identity_from_parsed(&pe, path, bytes)?;

    Ok(PeImageSummary {
        path: identity.path,
        is_pe64: identity.is_pe64,
        machine: identity.machine,
        image_base: identity.image_base,
        entry_rva: identity.entry_rva,
        entry_point_va: identity.entry_va,
        section_count: identity.section_count,
        library_count: pe.libraries.len(),
        import_count: pe.imports.len(),
    })
}

/// Read section metadata from a `PE` image on disk.
pub fn inspect_pe_sections(path: &Path) -> Result<Vec<PeSectionSummary>> {
    let bytes = read_pe_file(path)?;

    inspect_pe_sections_bytes(&bytes)
}

/// Read section metadata from `PE` bytes.
pub fn inspect_pe_sections_bytes(bytes: &[u8]) -> Result<Vec<PeSectionSummary>> {
    let pe = PE::parse(bytes).context("failed to parse PE image")?;
    ensure_pe64(&pe)?;

    let image_base = u64::try_from(pe.image_base).context("image base does not fit into u64")?;
    let mut sections = Vec::with_capacity(pe.sections.len());

    for section in &pe.sections {
        let name = section
            .name()
            .context("failed to read section name")?
            .to_owned();

        let section_rva = u64::from(section.virtual_address);
        let virtual_address_va = image_base
            .checked_add(section_rva)
            .context("section VA overflow")?;

        sections.push(PeSectionSummary {
            name,
            virtual_address: section.virtual_address,
            virtual_size: section.virtual_size,
            pointer_to_raw_data: section.pointer_to_raw_data,
            size_of_raw_data: section.size_of_raw_data,
            virtual_address_va,
        });
    }

    Ok(sections)
}

/// `IMAGE_SIZEOF_IMPORT_DESCRIPTOR` — stride between import descriptors.
const IMPORT_DESCRIPTOR_SIZE: u32 = 20;

/// `IMAGE_IMPORT_DESCRIPTOR::TimeDateStamp` — field offset (4 bytes past
/// `OriginalFirstThunk`).
const IMPORT_DESCRIPTOR_TIME_DATE_STAMP_OFFSET: usize = 4;

/// `IMAGE_IMPORT_DESCRIPTOR::ForwarderChain` — field offset.
const IMPORT_DESCRIPTOR_FORWARDER_CHAIN_OFFSET: usize = 8;

/// `IMAGE_IMPORT_DESCRIPTOR::Name` — field offset (RVA of the DLL name).
const IMPORT_DESCRIPTOR_NAME_OFFSET: usize = 12;

/// `IMAGE_IMPORT_DESCRIPTOR::FirstThunk` — field offset (RVA of the IAT).
const IMPORT_DESCRIPTOR_FIRST_THUNK_OFFSET: usize = 16;

/// Size of one `IMAGE_THUNK_DATA64` entry (8 bytes: a single `u64`); the
/// stride of both the import lookup table and the IAT.
const THUNK_ENTRY_SIZE: u64 = 8;

/// `IMAGE_ORDINAL_FLAG64` — high bit of a thunk value marking an ordinal
/// import; the ordinal then sits in the low 16 bits.
const IMAGE_ORDINAL_FLAG64: u64 = 0x8000_0000_0000_0000;

/// Mask isolating the ordinal within an ordinal-flagged thunk value (the low
/// 16 bits; the flag bit occupies the top of the value).
const IMAGE_ORDINAL_MASK64: u64 = 0xFFFF;

/// Size of the `IMAGE_IMPORT_BY_NAME::Hint` field (a `WORD`) preceding the
/// imported name in the hint/name table.
const IMPORT_HINT_SIZE: usize = 2;

/// Read import metadata from a `PE` image on disk.
pub fn inspect_pe_imports(path: &Path) -> Result<Vec<PeImportSummary>> {
    let bytes = read_pe_file(path)?;

    inspect_pe_imports_bytes(&bytes)
}

/// Read import metadata from `PE` bytes.
pub fn inspect_pe_imports_bytes(bytes: &[u8]) -> Result<Vec<PeImportSummary>> {
    let pe = PE::parse(bytes).context("failed to parse PE image")?;
    inspect_pe_imports_from_parsed(&pe, bytes)
}

/// Parse imports from a pre-parsed PE (no re-parse).
pub fn inspect_pe_imports_from_parsed(pe: &PE<'_>, bytes: &[u8]) -> Result<Vec<PeImportSummary>> {
    ensure_pe64(pe)?;

    let image_base = u64::try_from(pe.image_base).context("image base does not fit into u64")?;
    // An image without an import directory imports nothing. That is a valid
    // DLL shape, not a malformed image: pure forwarder DLLs (`normaliz.dll`,
    // `lz32.dll`, `usp10.dll`) carry an export directory and nothing else.
    let Some(import_directory) = pe
        .header
        .optional_header
        .as_ref()
        .and_then(|optional| optional.data_directories.get_import_table())
    else {
        return Ok(Vec::new());
    };

    if import_directory.virtual_address == 0 {
        return Ok(Vec::new());
    }

    let mut imports = Vec::new();
    let mut descriptor_rva = import_directory.virtual_address;

    loop {
        let descriptor_offset = rva_to_file_offset(pe, descriptor_rva).with_context(|| {
            format!("failed to map import descriptor RVA {descriptor_rva:#010x}")
        })?;

        let original_first_thunk = read_u32(bytes, descriptor_offset)?;
        let _time_date_stamp = read_u32(
            bytes,
            checked_add_usize(descriptor_offset, IMPORT_DESCRIPTOR_TIME_DATE_STAMP_OFFSET)?,
        )?;
        let _forwarder_chain = read_u32(
            bytes,
            checked_add_usize(descriptor_offset, IMPORT_DESCRIPTOR_FORWARDER_CHAIN_OFFSET)?,
        )?;
        let name_rva = read_u32(
            bytes,
            checked_add_usize(descriptor_offset, IMPORT_DESCRIPTOR_NAME_OFFSET)?,
        )?;
        let first_thunk = read_u32(
            bytes,
            checked_add_usize(descriptor_offset, IMPORT_DESCRIPTOR_FIRST_THUNK_OFFSET)?,
        )?;

        if original_first_thunk == 0 && name_rva == 0 && first_thunk == 0 {
            break;
        }

        let library = read_c_string_at_rva(pe, bytes, name_rva)
            .with_context(|| format!("failed to read DLL name at RVA {name_rva:#010x}"))?;

        let lookup_thunk = if original_first_thunk == 0 {
            first_thunk
        } else {
            original_first_thunk
        };

        read_import_thunks(
            pe,
            bytes,
            image_base,
            &library,
            lookup_thunk,
            first_thunk,
            &mut imports,
        )?;

        descriptor_rva = descriptor_rva
            .checked_add(IMPORT_DESCRIPTOR_SIZE)
            .context("import descriptor RVA overflow")?;
    }

    Ok(imports)
}

fn read_import_thunks(
    pe: &PE<'_>,
    bytes: &[u8],
    image_base: u64,
    library: &str,
    lookup_thunk_rva: u32,
    first_thunk_rva: u32,
    imports: &mut Vec<PeImportSummary>,
) -> Result<()> {
    let mut index = 0_u64;

    loop {
        let lookup_entry_rva = u64::from(lookup_thunk_rva)
            .checked_add(
                index
                    .checked_mul(THUNK_ENTRY_SIZE)
                    .context("lookup thunk index overflow")?,
            )
            .context("lookup thunk RVA overflow")?;

        let lookup_entry_offset = rva_to_file_offset_u64(pe, lookup_entry_rva)
            .with_context(|| format!("failed to map lookup thunk RVA {lookup_entry_rva:#010x}"))?;

        let thunk_value = read_u64(bytes, lookup_entry_offset)?;

        if thunk_value == 0 {
            break;
        }

        let iat_slot_rva = u64::from(first_thunk_rva)
            .checked_add(
                index
                    .checked_mul(THUNK_ENTRY_SIZE)
                    .context("IAT index overflow")?,
            )
            .context("IAT slot RVA overflow")?;

        let iat_slot_va = image_base
            .checked_add(iat_slot_rva)
            .context("IAT slot VA overflow")?;

        if (thunk_value & IMAGE_ORDINAL_FLAG64) != 0 {
            let ordinal = u16::try_from(thunk_value & IMAGE_ORDINAL_MASK64)
                .context("ordinal does not fit u16")?;
            imports.push(PeImportSummary {
                library: library.to_owned(),
                name: String::new(),
                ordinal,
                iat_slot_va,
                iat_slot_rva,
                hint_name_rva: None,
            });
        } else {
            let hint_name_rva_u32 =
                u32::try_from(thunk_value).context("hint/name RVA does not fit u32")?;
            let hint_name_offset =
                rva_to_file_offset(pe, hint_name_rva_u32).with_context(|| {
                    format!("failed to map hint/name RVA {hint_name_rva_u32:#010x}")
                })?;

            let hint = read_u16(bytes, hint_name_offset)?;
            let name_offset = checked_add_usize(hint_name_offset, IMPORT_HINT_SIZE)?;
            let name = read_c_string_at_offset(bytes, name_offset)?;

            imports.push(PeImportSummary {
                library: library.to_owned(),
                name,
                ordinal: hint,
                iat_slot_va,
                iat_slot_rva,
                hint_name_rva: Some(u64::from(hint_name_rva_u32)),
            });
        }

        index = index
            .checked_add(1)
            .context("import thunk index overflow")?;
    }

    Ok(())
}

/// Map an RVA to a raw file offset via the section table.
pub fn rva_to_file_offset(pe: &PE<'_>, rva: u32) -> Result<usize> {
    rva_to_file_offset_u64(pe, u64::from(rva))
}

/// Map an RVA inside one section onto its raw file offset (`None` when `rva`
/// falls outside the section's mapped extent).
///
/// The mapped extent is `max(virtual_size, raw_size)`. Single source shared by
/// the loader's section-table walk ([`rva_to_file_offset_u64`]) and the
/// resource walker (`resources::common`), which previously duplicated this
/// arithmetic.
fn map_rva_in_section(
    rva: u64,
    section_rva: u32,
    virtual_size: u32,
    size_of_raw_data: u32,
    pointer_to_raw_data: u32,
) -> Option<u64> {
    let section_rva = u64::from(section_rva);
    let mapped_size = u64::from(virtual_size).max(u64::from(size_of_raw_data));
    let delta = rva.checked_sub(section_rva)?;
    if delta >= mapped_size {
        return None;
    }
    u64::from(pointer_to_raw_data).checked_add(delta)
}

pub(crate) fn rva_to_file_offset_u64(pe: &PE<'_>, rva: u64) -> Result<usize> {
    for section in &pe.sections {
        if let Some(raw_offset) = map_rva_in_section(
            rva,
            section.virtual_address,
            section.virtual_size,
            section.size_of_raw_data,
            section.pointer_to_raw_data,
        ) {
            return usize::try_from(raw_offset).context("raw file offset does not fit usize");
        }
    }

    bail!("RVA {rva:#010x} is not inside any section")
}

fn read_c_string_at_rva(pe: &PE<'_>, bytes: &[u8], rva: u32) -> Result<String> {
    let offset = rva_to_file_offset(pe, rva)?;
    read_c_string_at_offset(bytes, offset)
}

fn read_c_string_at_offset(bytes: &[u8], offset: usize) -> Result<String> {
    let tail = bytes
        .get(offset..)
        .context("string offset is outside file")?;

    let end = tail
        .iter()
        .position(|byte| *byte == 0)
        .context("unterminated C string")?;

    let string_bytes = tail.get(..end).context("failed to slice C string bytes")?;

    let value = std::str::from_utf8(string_bytes).context("C string is not valid UTF-8")?;

    Ok(value.to_owned())
}

/// Errors mapping PE offsets/ranges while reading image structures.
#[derive(Debug, thiserror::Error)]
pub enum PeMapError {
    /// A section index is outside the section table.
    #[error("section index {index} is out of range ({count} sections)")]
    InvalidSectionIndex { index: usize, count: usize },
    /// A checked arithmetic overflow (e.g. RVA + len).
    #[error("{what} overflow")]
    Overflow { what: &'static str },
    /// A byte read runs past the end of the image.
    #[error("read of {len} bytes at offset {offset:#x} is outside the image")]
    OutOfBounds { offset: usize, len: usize },
    /// A widened integer does not fit the requested type (unreachable with the
    /// const-generic read width, but kept total).
    #[error("value {value:#x} does not fit into {target}")]
    ValueTooLarge { value: u64, target: &'static str },
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, PeMapError> {
    let value = read_uint_at::<2>(bytes, offset)?;
    u16::try_from(value).map_err(|_| PeMapError::ValueTooLarge {
        value,
        target: "u16",
    })
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, PeMapError> {
    let value = read_uint_at::<4>(bytes, offset)?;
    u32::try_from(value).map_err(|_| PeMapError::ValueTooLarge {
        value,
        target: "u32",
    })
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, PeMapError> {
    read_uint_at::<8>(bytes, offset)
}

/// Read a little-endian unsigned integer of `N` bytes (2, 4, or 8) at `offset`.
fn read_uint_at<const N: usize>(bytes: &[u8], offset: usize) -> Result<u64, PeMapError> {
    let raw = read_array::<N>(bytes, offset)?;
    let mut buf = [0_u8; 8];
    if let Some(dst) = buf.get_mut(..N) {
        dst.copy_from_slice(&raw);
    }
    Ok(u64::from_le_bytes(buf))
}

/// Read `N` raw little-endian bytes at `offset` (shared with `resources`).
pub(crate) fn read_array<const N: usize>(
    bytes: &[u8],
    offset: usize,
) -> Result<[u8; N], PeMapError> {
    let end = offset
        .checked_add(N)
        .ok_or(PeMapError::Overflow { what: "read range" })?;
    let slice = bytes
        .get(offset..end)
        .ok_or(PeMapError::OutOfBounds { offset, len: N })?;
    slice
        .try_into()
        .map_err(|_| PeMapError::OutOfBounds { offset, len: N })
}

fn checked_add_usize(left: usize, right: usize) -> Result<usize> {
    left.checked_add(right).context("usize addition overflow")
}

/// Load a PE64 image directly into guest memory through a writer callback.
///
/// Single file read, single PE parse. Returns the loaded image summary, section
/// map plan (no re-read needed), and patched import info. No intermediate
/// [`Vec<u8>`] buffer — headers and sections are written straight through
/// `mem_write`, then IAT slots are patched in-place in guest memory.
///
/// The caller is responsible for mapping guest memory at `image_base` with at
/// least `image_size` bytes before calling (temporary RWX). Use the returned
/// [`PeMapPlan`] to apply final section-level page protects.
///
/// To avoid a double file read, pre-read the file and use
/// [`load_pe_direct_from_bytes`] instead.
pub fn load_pe_direct<F, W>(
    path: &Path,
    image_base: u64,
    image_size: usize,
    mem_write: W,
    fake_target: F,
) -> Result<(PeLoadedImageSummary, PeMapPlan, Vec<PePatchedImport>)>
where
    F: FnMut(&PeImportSummary) -> Result<u64>,
    W: FnMut(u64, &[u8]) -> Result<()>,
{
    let bytes = read_pe_file(path)?;
    load_pe_direct_from_bytes(&bytes, image_base, image_size, mem_write, fake_target)
}

/// Write a PE's headers and sections to where they go in memory.
pub fn write_image<W>(pe: &PE<'_>, bytes: &[u8], image_base: u64, mem_write: &mut W) -> Result<()>
where
    W: FnMut(u64, &[u8]) -> Result<()>,
{
    let identity = pe_identity_from_parsed(pe, Path::new("<memory>"), bytes)?;
    let header_size =
        usize::try_from(identity.size_of_headers).context("size_of_headers does not fit usize")?;

    // Write headers directly to guest memory. `get` rather than the `&bytes[..n]`
    // slice this used to be: `header_size` comes from the guest's own COFF
    // header, and `clippy::indexing_slicing` is denied in this crate. The error
    // replaces the `bail!` that used to sit above, so the message is unchanged.
    let headers = bytes
        .get(..header_size)
        .context("size_of_headers is larger than file size")?;
    mem_write(image_base, headers).context("failed to write PE headers to guest memory")?;

    // Write sections directly to guest memory.
    for section in &pe.sections {
        let raw_offset = usize::try_from(section.pointer_to_raw_data)
            .context("section raw offset does not fit usize")?;
        let raw_size = usize::try_from(section.size_of_raw_data)
            .context("section raw size does not fit usize")?;

        if raw_size == 0 {
            continue;
        }

        let va = image_base
            .checked_add(u64::from(section.virtual_address))
            .context("section VA overflow")?;

        let raw_end = raw_offset
            .checked_add(raw_size)
            .context("section source range overflow")?;

        let section_bytes = bytes
            .get(raw_offset..raw_end)
            .context("section raw data outside file")?;

        mem_write(va, section_bytes).with_context(|| {
            format!(
                "failed to write section `{}` to guest memory",
                section.name().unwrap_or("<unnamed>")
            )
        })?;
    }
    Ok(())
}

/// Like [`load_pe_direct_from_bytes`] but take a pre-parsed [`PE`] reference,
/// avoiding a redundant parse when the caller already parsed the PE bytes
/// (e.g., to extract identity before mapping guest memory).
///
/// With `laid_out`, memory holds what [`write_image`] writes already, and only
/// the imports are patched.
pub fn load_pe_direct_from_parsed<F, W>(
    pe: &PE<'_>,
    bytes: &[u8],
    image_base: u64,
    image_size: usize,
    laid_out: bool,
    mut mem_write: W,
    mut fake_target: F,
) -> Result<(PeLoadedImageSummary, PeMapPlan, Vec<PePatchedImport>)>
where
    F: FnMut(&PeImportSummary) -> Result<u64>,
    W: FnMut(u64, &[u8]) -> Result<()>,
{
    ensure_pe64(pe)?;

    let identity = pe_identity_from_parsed(pe, Path::new("<memory>"), bytes)?;
    let map_plan = pe_map_plan_from_parsed(pe, bytes)?;

    if !laid_out {
        write_image(pe, bytes, image_base, &mut mem_write)?;
    }

    // Parse imports from the same bytes (no re-parse).
    let imports = inspect_pe_imports_from_parsed(pe, bytes)?;

    // Patch IAT directly in guest memory through the writer.
    let patched =
        patch_loaded_image_imports_direct(image_base, &imports, &mut mem_write, &mut fake_target)?;

    let summary = PeLoadedImageSummary {
        image_base: identity.image_base,
        entry_rva: identity.entry_rva,
        entry_point_va: identity.entry_va,
        image_size,
        header_size: usize::try_from(identity.size_of_headers)
            .context("size_of_headers does not fit usize")?,
        section_count: identity.section_count,
    };

    Ok((summary, map_plan, patched))
}

/// Like [`load_pe_direct`] but take pre-read PE bytes instead of a path,
/// allowing the caller to parse the identity *and* load with a single file read.
pub fn load_pe_direct_from_bytes<F, W>(
    bytes: &[u8],
    image_base: u64,
    image_size: usize,
    mem_write: W,
    fake_target: F,
) -> Result<(PeLoadedImageSummary, PeMapPlan, Vec<PePatchedImport>)>
where
    F: FnMut(&PeImportSummary) -> Result<u64>,
    W: FnMut(u64, &[u8]) -> Result<()>,
{
    let pe = PE::parse(bytes).context("failed to parse PE image")?;
    load_pe_direct_from_parsed(
        &pe,
        bytes,
        image_base,
        image_size,
        false,
        mem_write,
        fake_target,
    )
}

/// Build a [`PePatchedImport`] entry, labeling ordinal imports as `ORDINAL n`.
fn patched_import_entry(import: &PeImportSummary, fake_target_va: u64) -> PePatchedImport {
    let name = if import.name.is_empty() {
        format!("ORDINAL {}", import.ordinal)
    } else {
        import.name.clone()
    };

    PePatchedImport {
        library: import.library.clone(),
        name,
        iat_slot_va: import.iat_slot_va,
        iat_slot_rva: import.iat_slot_rva,
        fake_target_va,
    }
}

/// Patches IAT slots in guest memory through a writer callback.
/// Used internally by [`load_pe_direct`].
fn patch_loaded_image_imports_direct<F, W>(
    image_base: u64,
    imports: &[PeImportSummary],
    mem_write: &mut W,
    fake_target: &mut F,
) -> Result<Vec<PePatchedImport>>
where
    F: FnMut(&PeImportSummary) -> Result<u64>,
    W: FnMut(u64, &[u8]) -> Result<()>,
{
    let mut patched = Vec::with_capacity(imports.len());

    for import in imports {
        let fake_target_va = fake_target(import)?;

        let slot_va = image_base
            .checked_add(import.iat_slot_rva)
            .context("IAT slot VA overflow")?;

        mem_write(slot_va, &fake_target_va.to_le_bytes())
            .context("failed to patch IAT slot in guest memory")?;

        patched.push(patched_import_entry(import, fake_target_va));
    }

    Ok(patched)
}

// ── Static TLS directory ────────────────────────────────────────────

/// Size of an x64 `IMAGE_TLS_DIRECTORY64`, the shape `Link.exe` emits for
/// `__declspec(thread)` data.
pub const TLS_DIRECTORY_SIZE: usize = 40;

/// `IMAGE_TLS_DIRECTORY64::StartAddressOfRawData`.
const TLS_START_ADDRESS_OFFSET: usize = 0;
/// `IMAGE_TLS_DIRECTORY64::EndAddressOfRawData`.
const TLS_END_ADDRESS_OFFSET: usize = 8;
/// `IMAGE_TLS_DIRECTORY64::AddressOfIndex`.
const TLS_ADDRESS_OF_INDEX_OFFSET: usize = 16;
/// `IMAGE_TLS_DIRECTORY64::AddressOfCallbacks`.
const TLS_ADDRESS_OF_CALLBACKS_OFFSET: usize = 24;
/// `IMAGE_TLS_DIRECTORY64::SizeOfZeroFill`.
const TLS_SIZE_OF_ZERO_FILL_OFFSET: usize = 32;

/// `IMAGE_DIRECTORY_ENTRY_TLS`, decoded into image-relative RVAs.
///
/// The directory itself holds **VAs** (preferred-base absolute), so it is
/// decoded once here into RVAs; the loader then adds the runtime image base,
/// which is not the preferred one when a DLL had to be relocated.
///
/// A module with a TLS directory owns one process TLS index
/// (`AddressOfIndex`) and a per-thread data block seeded from
/// `[StartAddressOfRawData, EndAddressOfRawData)` plus `SizeOfZeroFill` zero
/// bytes. The compiler's `__declspec(thread)` access reads the block pointer as
/// `[gs:[0x58] + index*8]`, so a loader that leaves `ThreadLocalStoragePointer`
/// NULL or `AddressOfIndex` unset sends the guest into a NULL dereference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeTlsDirectory {
    /// RVA of the template bytes copied into each thread's block (`0` when the
    /// image has none).
    pub raw_data_rva: u64,
    /// Length of the template at [`Self::raw_data_rva`].
    pub raw_data_size: u64,
    /// RVA of the image's `_tls_index` slot (`0` when the image has none).
    pub index_rva: u64,
    /// RVA of the `PIMAGE_TLS_CALLBACK` pointer array (`0` when the image has
    /// none).
    pub callbacks_rva: u64,
    /// Zero bytes appended to the template in each thread's block.
    pub size_of_zero_fill: u64,
}

impl PeTlsDirectory {
    /// Total per-thread block size this directory needs.
    #[must_use]
    pub const fn block_size(&self) -> u64 {
        self.raw_data_size.saturating_add(self.size_of_zero_fill)
    }
}

/// Decode `IMAGE_DIRECTORY_ENTRY_TLS` from a parsed PE.
///
/// `Ok(None)` when the image carries no TLS directory — the common case for a
/// hand-written micro PE and for any module without `__declspec(thread)` data.
///
/// # Errors
/// The directory RVA is outside every section, or a field is shorter than the
/// x64 struct / below the image base (a malformed image, not a TLS-less one).
pub fn pe_tls_directory_from_parsed(pe: &PE<'_>, bytes: &[u8]) -> Result<Option<PeTlsDirectory>> {
    let Some(directory) = pe
        .header
        .optional_header
        .as_ref()
        .and_then(|optional| optional.data_directories.get_tls_table())
    else {
        return Ok(None);
    };
    if directory.virtual_address == 0 {
        return Ok(None);
    }
    let image_base = u64::try_from(pe.image_base).context("image base does not fit into u64")?;
    let offset = rva_to_file_offset(pe, directory.virtual_address).with_context(|| {
        format!(
            "failed to map TLS directory RVA {:#010x}",
            directory.virtual_address
        )
    })?;
    let tail = bytes
        .get(offset..)
        .context("TLS directory is outside the file")?;
    decode_tls_directory_bytes(tail, image_base).map(Some)
}

/// Decode an `IMAGE_TLS_DIRECTORY64` from the bytes at its file offset, given
/// the image base its VAs are relative to.
fn decode_tls_directory_bytes(directory: &[u8], image_base: u64) -> Result<PeTlsDirectory> {
    let field = |offset: usize, name: &str| {
        read_u64(directory, offset).with_context(|| format!("TLS directory {name}"))
    };
    let start = field(TLS_START_ADDRESS_OFFSET, "StartAddressOfRawData")?;
    let end = field(TLS_END_ADDRESS_OFFSET, "EndAddressOfRawData")?;
    let index = field(TLS_ADDRESS_OF_INDEX_OFFSET, "AddressOfIndex")?;
    let callbacks = field(TLS_ADDRESS_OF_CALLBACKS_OFFSET, "AddressOfCallbacks")?;
    let zero_fill = read_u32(directory, TLS_SIZE_OF_ZERO_FILL_OFFSET)
        .context("TLS directory SizeOfZeroFill")?;

    let raw_data_size = end.saturating_sub(start);
    let raw_data_rva = if raw_data_size == 0 {
        0
    } else {
        tls_va_to_rva(start, image_base, "StartAddressOfRawData")?
    };
    Ok(PeTlsDirectory {
        raw_data_rva,
        raw_data_size,
        index_rva: tls_va_to_rva(index, image_base, "AddressOfIndex")?,
        callbacks_rva: if callbacks == 0 {
            0
        } else {
            tls_va_to_rva(callbacks, image_base, "AddressOfCallbacks")?
        },
        size_of_zero_fill: u64::from(zero_fill),
    })
}

/// Convert one TLS-directory VA (preferred-base absolute) into an RVA.
fn tls_va_to_rva(va: u64, image_base: u64, field: &str) -> Result<u64> {
    va.checked_sub(image_base)
        .with_context(|| format!("TLS directory {field} lies below the image base"))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn process_identity_uses_host_basename() {
        let path = Path::new(r"/tmp/games/heap_alloc.exe");
        let id = process_identity_from_host_path(path);
        assert_eq!(id.module_file_name, "heap_alloc.exe");
        assert_eq!(id.module_path, r"C:\heap_alloc.exe");
        assert_eq!(id.current_directory, r"C:\");
        assert_eq!(id.command_line, "heap_alloc.exe");
    }

    #[test]
    fn process_identity_defaults_to_drive_root() {
        // The defaults are app-generic: any exe lands at the C: drive root,
        // not an app-specific directory.
        let path = Path::new(r"/opt/tools/myapp.exe");
        let id = process_identity_from_host_path(path);
        assert_eq!(id.module_file_name, "myapp.exe");
        assert_eq!(id.module_path, r"C:\myapp.exe");
        assert_eq!(id.current_directory, r"C:\");
        assert_eq!(id.command_line, "myapp.exe");
    }

    #[test]
    fn process_identity_with_args_builds_command_line() {
        let path = Path::new(r"/tmp/cli_args.exe");
        let args = vec!["-n".into(), "3".into(), "-m".into(), "hi there".into()];
        let id = process_identity_from_host_path_with_args(path, &args);
        assert_eq!(id.command_line, r#"cli_args.exe -n 3 -m "hi there""#);
    }

    #[test]
    fn quote_windows_arg_rules() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg(""), r#""""#);
        assert_eq!(quote_windows_arg("a b"), r#""a b""#);
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
        // Backslashes escape only in front of a quote, the closing one included.
        assert_eq!(quote_windows_arg(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(quote_windows_arg(r#"a \"b"#), r#""a \\\"b""#);
    }

    #[test]
    fn process_identity_no_basename_falls_back() {
        let path = Path::new(r"");
        let id = process_identity_from_host_path(path);
        assert_eq!(id.module_file_name, "app.exe");
    }

    #[test]
    fn process_identity_no_extension() {
        let path = Path::new(r"my_binary");
        let id = process_identity_from_host_path(path);
        assert_eq!(id.module_file_name, "my_binary");
    }

    #[test]
    fn process_identity_does_not_parse_pe() {
        let path = Path::new(r"/tmp/some_random_file.xyz");
        let id = process_identity_from_host_path(path);
        assert_eq!(id.module_file_name, "some_random_file.xyz");
    }

    #[test]
    fn pe_identity_rejects_invalid_bytes() {
        let result = pe_identity_from_bytes(Path::new("test.exe"), b"not a PE");
        assert!(result.is_err());
    }

    #[test]
    fn section_characteristics_to_protect() {
        assert_eq!(
            protect_from_section_characteristics(
                SectionCharacteristics::EXECUTE.bits() | SectionCharacteristics::READ.bits()
            ),
            PAGE_EXECUTE_READ
        );
        assert_eq!(
            protect_from_section_characteristics(
                SectionCharacteristics::READ.bits() | SectionCharacteristics::WRITE.bits()
            ),
            PAGE_READWRITE
        );
        assert_eq!(
            protect_from_section_characteristics(SectionCharacteristics::READ.bits()),
            PAGE_READONLY
        );
        assert_eq!(protect_from_section_characteristics(0), PAGE_NOACCESS);
    }

    #[test]
    fn pe_map_plan_from_micro_if_present() {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.pop();
        path.pop();
        path.push("micro-exes/out/crt_hello.exe");
        if !path.is_file() {
            return;
        }
        let plan = pe_map_plan_from_file(&path).expect("plan");
        assert!(plan.size_of_image > 0);
        assert!(!plan.sections.is_empty());
        // .text should be executable+read when present.
        if let Some(text) = plan.sections.iter().find(|s| s.name.starts_with(".text")) {
            assert!(
                text.final_protect == PAGE_EXECUTE_READ
                    || text.final_protect == PAGE_EXECUTE_READWRITE,
                "unexpected .text protect {:#x}",
                text.final_protect
            );
        }
    }

    #[test]
    fn inspect_imports_accepts_image_without_import_directory() {
        // Wine's `normaliz.dll` is a pure forwarder: an export directory and no
        // import directory at all. Inspecting it must succeed with no imports.
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.pop();
        path.pop();
        path.push("guest-dlls/wine/normaliz.dll");
        if !path.is_file() {
            return;
        }
        let imports = inspect_pe_imports(&path).expect("import-less DLL must inspect");
        assert!(imports.is_empty(), "expected 0 imports, got {imports:?}");
    }

    #[test]
    fn pe_identity_from_micro_heap_alloc_if_present() {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.pop();
        path.pop();
        path.push("micro-exes/out/heap_alloc.exe");
        if !path.is_file() {
            return;
        }
        let id = pe_identity_from_file(&path).expect("parse micro PE");
        assert!(id.is_pe64);
        assert_eq!(id.entry_va, id.image_base.saturating_add(id.entry_rva));
        assert_eq!(id.image_base, 0x0000_0001_4000_0000);
        assert_eq!(id.entry_rva, 0x1000);
    }

    /// Build the 40 bytes of an x64 `IMAGE_TLS_DIRECTORY64` from VAs.
    fn tls_directory_bytes(
        start: u64,
        end: u64,
        index: u64,
        callbacks: u64,
        zero_fill: u32,
    ) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(TLS_DIRECTORY_SIZE);
        for value in [start, end, index, callbacks] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&zero_fill.to_le_bytes());
        // Characteristics: five 4-byte-aligned tags, unused by WIE.
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        assert_eq!(bytes.len(), TLS_DIRECTORY_SIZE);
        bytes
    }

    /// The x64 TLS directory decodes to RVAs the loader can add a runtime image
    /// base to: this is what turns a `__declspec(thread)` access into a real
    /// block instead of a NULL dereference.
    #[test]
    fn tls_directory_decodes_vas_to_rvas() {
        let image_base = 0x0000_0001_4000_0000_u64;
        let bytes = tls_directory_bytes(
            image_base + 0x4e46_9000,
            image_base + 0x4e46_97d0,
            image_base + 0x4dd9_1a98,
            image_base + 0x4dbc_bb90,
            0x20,
        );
        let dir = decode_tls_directory_bytes(&bytes, image_base).expect("decode TLS directory");
        assert_eq!(dir.raw_data_rva, 0x4e46_9000);
        assert_eq!(dir.raw_data_size, 0x7d0);
        assert_eq!(dir.index_rva, 0x4dd9_1a98);
        assert_eq!(dir.callbacks_rva, 0x4dbc_bb90);
        assert_eq!(dir.size_of_zero_fill, 0x20);
        assert_eq!(dir.block_size(), 0x7f0);
    }

    /// An empty template (`StartAddressOfRawData == EndAddressOfRawData`) needs
    /// no template RVA, and a zero callback pointer no callback RVA: the loader
    /// then writes the index and allocates a zero-filled block only.
    #[test]
    fn tls_directory_accepts_zero_fill_only_template() {
        let image_base = 0x0000_0001_4000_0000_u64;
        let bytes = tls_directory_bytes(0, 0, image_base + 0x3000, 0, 0x100);
        let dir = decode_tls_directory_bytes(&bytes, image_base).expect("decode TLS directory");
        assert_eq!(dir.raw_data_rva, 0);
        assert_eq!(dir.raw_data_size, 0);
        assert_eq!(dir.callbacks_rva, 0);
        assert_eq!(dir.block_size(), 0x100);
    }

    /// A field below the image base is a malformed image, reported rather than
    /// silently truncated into a bogus RVA.
    #[test]
    fn tls_directory_rejects_va_below_image_base() {
        let image_base = 0x0000_0001_4000_0000_u64;
        let bytes = tls_directory_bytes(image_base + 0x1000, image_base + 0x1010, 0x1000, 0, 0);
        assert!(decode_tls_directory_bytes(&bytes, image_base).is_err());
    }

    /// A directory shorter than the x64 struct is rejected instead of decoding
    /// past its end.
    #[test]
    fn tls_directory_rejects_truncated_bytes() {
        let bytes = tls_directory_bytes(0x1400_1000, 0x1400_1010, 0x1400_3000, 0, 0);
        assert!(decode_tls_directory_bytes(&bytes[..32], 0x1400_0000).is_err());
    }

    /// A real MinGW PE: `gcc` emits a TLS directory for every image (an 8-byte
    /// template plus a callback), so the parse must resolve through the section
    /// table and hand back RVAs, not preferred-base VAs.
    #[test]
    fn tls_directory_parses_a_real_image() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/no_rsrc.exe");
        let bytes = std::fs::read(&path).expect("read no_rsrc fixture");
        let pe = PE::parse(&bytes).expect("parse no_rsrc fixture");
        let dir = pe_tls_directory_from_parsed(&pe, &bytes)
            .expect("parse TLS directory")
            .expect("no_rsrc.exe carries a TLS directory");
        // VAs from the fixture's own directory, rebased onto its image base
        // (0x140000000): the decoder's output is image-relative.
        assert_eq!(dir.raw_data_rva, 0x9000);
        assert_eq!(dir.raw_data_size, 8);
        assert_eq!(dir.index_rva, 0x707c);
        assert_eq!(dir.callbacks_rva, 0x4990);
        assert_eq!(dir.size_of_zero_fill, 0);
    }
}
