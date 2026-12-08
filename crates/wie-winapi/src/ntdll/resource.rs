//! `LdrFindResourceDirectory_U` — the loader's `IMAGE_RESOURCE_DIRECTORY`
//! walk, which Wine's `setupapi.dll` imports.
//!
//! The call answers *where* a directory of a module's resource tree is, not
//! what it holds: `Level` 0 is the root directory, 1 the type directory, 2 the
//! name directory. Only the first three levels exist here — level 3 is the
//! `IMAGE_RESOURCE_DATA_ENTRY`, the walk `LdrFindResource_U` does, and no
//! pinned module imports either entry point.
//!
//! The tree is read out of the module's mapped image (`kernel32`'s
//! `FindResource` does the same), so nothing is re-read from disk. A module
//! with no resource directory — or a tree whose requested entry is absent —
//! answers `STATUS_RESOURCE_DATA_NOT_FOUND`, the status the loader reports for
//! a resource that is not there.

use anyhow::{Context, Result};
use wie_pe::resources::ResourceSection;

use super::{
    STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_RESOURCE_DATA_NOT_FOUND, STATUS_SUCCESS,
};
use crate::guest_string::{decode_utf16_lossy, read_utf16_lossy};
use crate::{HandlerContext, WinApiHandlerResult};

/// `LDR_RESOURCE_INFO.Name` (x64: `Type` pointer @0, `Name` @8, `Language` @16).
const LDR_RESOURCE_INFO_NAME: u64 = 8;

/// `IMAGE_RESOURCE_DIRECTORY`: `Characteristics` and `TimeDateStamp` u32s, two
/// version `WORD`s, then `NumberOfNamedEntries` / `NumberOfIdEntries`.
const DIRECTORY_HEADER_SIZE: usize = 16;
const DIRECTORY_NAMED_ENTRIES: usize = 12;
const DIRECTORY_ID_ENTRIES: usize = 14;

/// `IMAGE_RESOURCE_DIRECTORY_ENTRY`: `Name` @0, `OffsetToData` @4.
const DIRECTORY_ENTRY_SIZE: usize = 8;
const ENTRY_OFFSET_TO_DATA: usize = 4;

/// Both entry fields use the high bit as a flag: `Name` says "this is a string
/// offset, not an id", `OffsetToData` says "this points at a subdirectory".
const ENTRY_FLAG: u32 = 0x8000_0000;
const ENTRY_OFFSET_MASK: u32 = 0x7fff_ffff;

/// Bytes of the mapped image read to reach the section table, and the longest
/// resource name string accepted. Both only bound a malformed image.
const HEADER_PREFIX_LEN: u64 = 0x2000;
const MAX_RESOURCE_NAME_UNITS: usize = 256;

/// Handles `LdrFindResourceDirectory_U(HMODULE DllHandle, const
/// LDR_RESOURCE_INFO *ResourceInfo, ULONG Level, const IMAGE_RESOURCE_DIRECTORY
/// **ResourceDirectory)`.
pub(super) fn handle_ldr_find_resource_directory_u(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let module_handle = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for LdrFindResourceDirectory_U")?;
    let info_va = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for LdrFindResourceDirectory_U")?;
    let level = ctx
        .engine
        .read_r8()
        .context("failed to read R8 for LdrFindResourceDirectory_U")?;
    let directory_out_va = ctx
        .engine
        .read_r9()
        .context("failed to read R9 for LdrFindResourceDirectory_U")?;

    // Level 3 and beyond are the data-entry walk this does not implement.
    if directory_out_va == 0 || level > 2 || (level != 0 && info_va == 0) {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let Some(image_base) = resource_module_base(ctx, module_handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };

    let engine = &mut *ctx.engine;
    let headers = crate::kernel32::read_guest_prefix(engine, image_base, HEADER_PREFIX_LEN);
    let Some(section) = ResourceSection::from_headers(&headers) else {
        return ctx.finish(STATUS_RESOURCE_DATA_NOT_FOUND);
    };
    let rsrc = crate::kernel32::read_guest_prefix(
        engine,
        image_base.wrapping_add(u64::from(section.rva)),
        u64::from(section.raw_size),
    );
    let Some(root_offset) = section.root_rva.checked_sub(section.rva) else {
        return ctx.finish(STATUS_RESOURCE_DATA_NOT_FOUND);
    };
    let root_offset = usize::try_from(root_offset).context("resource root offset")?;

    // One descent per level: the type at 1, then the name at 2.
    let mut directory_offset = root_offset;
    let descents = usize::try_from(level).unwrap_or(0);
    for info_offset in [0_u64, LDR_RESOURCE_INFO_NAME].into_iter().take(descents) {
        let key = crate::guest_memory::read_u64(engine, info_va.wrapping_add(info_offset))
            .context("failed to read LDR_RESOURCE_INFO")?;
        let Some(child) = find_child_directory(engine, &rsrc, root_offset, directory_offset, key)?
        else {
            return ctx.finish(STATUS_RESOURCE_DATA_NOT_FOUND);
        };
        directory_offset = child;
    }

    let directory_va = image_base
        .wrapping_add(u64::from(section.rva))
        .wrapping_add(u64::try_from(directory_offset).unwrap_or(u64::MAX));
    crate::guest_memory::write_u64(engine, directory_out_va, directory_va)?;
    ctx.finish(STATUS_SUCCESS)
}

/// The image base an `hModule` names: NULL (or the main image) is the process
/// image, anything else a loaded module — by loader handle or by image base,
/// the two spellings guests pass.
fn resource_module_base(ctx: &HandlerContext<'_>, module_handle: u64) -> Option<u64> {
    let image_base = ctx.environment.image_base;
    if module_handle == 0 || module_handle == image_base {
        return Some(image_base);
    }
    ctx.state
        .module_state
        .loaded_modules
        .values()
        .find(|module| module.handle == module_handle || module.image_base == module_handle)
        .map(|module| module.image_base)
}

/// The section-relative offset of the subdirectory an entry of the directory at
/// `directory_offset` points at, or `None` when no entry matches `key` or the
/// matching one is a data entry rather than a directory.
fn find_child_directory(
    engine: &mut dyn wie_cpu::CpuEngine,
    rsrc: &[u8],
    root_offset: usize,
    directory_offset: usize,
    key: u64,
) -> Result<Option<usize>> {
    let named = read_u16_in(
        rsrc,
        directory_offset.saturating_add(DIRECTORY_NAMED_ENTRIES),
    );
    let by_id = read_u16_in(rsrc, directory_offset.saturating_add(DIRECTORY_ID_ENTRIES));
    let (Some(named), Some(by_id)) = (named, by_id) else {
        return Ok(None);
    };
    let count = usize::from(named).saturating_add(usize::from(by_id));
    for index in 0..count {
        let entry_offset = directory_offset
            .saturating_add(DIRECTORY_HEADER_SIZE)
            .saturating_add(index.saturating_mul(DIRECTORY_ENTRY_SIZE));
        let Some(name_field) = read_u32_in(rsrc, entry_offset) else {
            break;
        };
        let Some(data_field) = read_u32_in(rsrc, entry_offset.saturating_add(ENTRY_OFFSET_TO_DATA))
        else {
            break;
        };
        if !resource_entry_matches(engine, rsrc, root_offset, name_field, key)? {
            continue;
        }
        // The high bit clear means the entry names a leaf, not a directory.
        if data_field & ENTRY_FLAG == 0 {
            return Ok(None);
        }
        let target = root_offset
            .checked_add(usize::try_from(data_field & ENTRY_OFFSET_MASK).unwrap_or(usize::MAX));
        return Ok(target);
    }
    Ok(None)
}

/// True when the directory entry whose `Name` field is `name_field` names
/// `key` — a `MAKEINTRESOURCE` id, or a pointer to the name string.
fn resource_entry_matches(
    engine: &mut dyn wie_cpu::CpuEngine,
    rsrc: &[u8],
    root_offset: usize,
    name_field: u32,
    key: u64,
) -> Result<bool> {
    // `IS_INTRESOURCE`: everything outside the low 16 bits clear is a pointer.
    if key >> 16 == 0 {
        let id = u32::try_from(key & u64::from(u16::MAX)).unwrap_or(0);
        return Ok(name_field & ENTRY_FLAG == 0 && (name_field & u32::from(u16::MAX)) == id);
    }
    if name_field & ENTRY_FLAG == 0 {
        return Ok(false);
    }
    let name_offset = root_offset
        .saturating_add(usize::try_from(name_field & ENTRY_OFFSET_MASK).unwrap_or(usize::MAX));
    let Some(length) = read_u16_in(rsrc, name_offset) else {
        return Ok(false);
    };
    let wanted = usize::from(length).min(MAX_RESOURCE_NAME_UNITS);
    let mut units = Vec::with_capacity(wanted);
    for index in 0..wanted {
        let unit_offset = name_offset
            .saturating_add(2)
            .saturating_add(index.saturating_mul(2));
        let Some(unit) = read_u16_in(rsrc, unit_offset) else {
            break;
        };
        units.push(unit);
    }
    let name = read_utf16_lossy(engine, key, MAX_RESOURCE_NAME_UNITS)
        .context("failed to read the resource name")?;
    Ok(decode_utf16_lossy(&units).eq_ignore_ascii_case(&name))
}

/// Read a little-endian `u16` out of the resource section, or `None` when the
/// offset falls outside it.
fn read_u16_in(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let field: [u8; 2] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(field))
}

/// Read a little-endian `u32` out of the resource section, or `None` when the
/// offset falls outside it.
fn read_u32_in(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let field: [u8; 4] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(field))
}
