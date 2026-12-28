//! The NT spellings of calls kernel32 already has, and the `RTL` string helpers
//! Firefox's launcher and Chrome's `chrome_elf.dll` import.

use anyhow::Result;

use super::env::read_unicode_string;
use super::{STATUS_INVALID_PARAMETER, STATUS_NO_MEMORY, STATUS_SUCCESS};
use crate::guest_memory::{read_u16, read_u64, write_u16, write_u64};
use crate::guest_string::{decode_ansi_lossy, read_ansi_bytes, utf16_units_to_le};
use crate::kernel32::{allocate_fake_heap_block, memory, os_floor};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

/// The most text a `UNICODE_STRING` counts, in bytes.
const MAX_STRING_BYTES: usize = 0xFFFE;

/// A kernel32 answer (0 is a failure, its code the last error) as an `NTSTATUS`.
/// The handler already returned to the guest, so this only swaps `rax`.
pub(super) fn with_status(ctx: &mut HandlerContext<'_>, answer: WinApiHandlerResult) -> Answer {
    let return_value = if answer.return_value == 0 {
        match os_floor::packet_ntstatus(ctx.state.process.last_error) {
            // No code was left behind, and it still failed.
            STATUS_SUCCESS => super::STATUS_UNSUCCESSFUL,
            status => status,
        }
    } else {
        STATUS_SUCCESS
    };
    ctx.engine.write_rax(return_value)?;
    Ok(WinApiHandlerResult {
        return_value,
        ..answer
    })
}

/// `NtDuplicateObject`: `DuplicateHandle`, whose arguments sit in the same
/// places (`OBJ_INHERIT` in `HandleAttributes` is its `bInheritHandle`).
pub(super) fn duplicate_object(ctx: &mut HandlerContext<'_>) -> Answer {
    let answer = crate::kernel32::handle_duplicate_handle(ctx)?;
    with_status(ctx, answer)
}

/// `NtReadVirtualMemory`: `ReadProcessMemory`, argument for argument.
pub(super) fn read_virtual_memory(ctx: &mut HandlerContext<'_>) -> Answer {
    let answer = memory::handle_read_process_memory(ctx)?;
    with_status(ctx, answer)
}

/// `NtWriteVirtualMemory`: `WriteProcessMemory`, argument for argument.
pub(super) fn write_virtual_memory(ctx: &mut HandlerContext<'_>) -> Answer {
    let answer = memory::handle_write_process_memory(ctx)?;
    with_status(ctx, answer)
}

/// `NtCreateSection(*Section, Access, ObjectAttributes, *MaximumSize,
/// PageProtection, AllocationAttributes, File)`: `CreateFileMappingW`.
///
/// shortcut: a section made here has no name, read `ObjectAttributes` when a
/// program shares one that way.
pub(super) fn create_section(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = ctx.engine.read_rcx()?;
    let size_va = ctx.engine.read_r9()?;
    let protect = arg(ctx.engine, 4)?;
    let attributes = arg(ctx.engine, 5)?;
    let file = arg(ctx.engine, 6)?;
    if out == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let size = match size_va {
        0 => 0,
        at => read_u64(ctx.engine, at)?,
    };
    // No file is `INVALID_HANDLE_VALUE` there; the size is in two halves, and
    // the callee owns its stack arguments.
    let file = if file == 0 { u64::MAX } else { file };
    let stack = ctx.engine.read_rsp()?.wrapping_add(0x28);
    ctx.engine.write_rcx(file)?;
    ctx.engine
        .write_r8(protect & 0xFFFF_FFFF | attributes & 0xFFFF_FFFF)?;
    ctx.engine.write_r9(size >> 32)?;
    write_u64(ctx.engine, stack, size & 0xFFFF_FFFF)?;
    write_u64(ctx.engine, stack.wrapping_add(8), 0)?;
    let answer = memory::handle_create_file_mapping_w(ctx)?;
    if answer.return_value != 0 {
        write_u64(ctx.engine, out, answer.return_value)?;
    }
    with_status(ctx, answer)
}

/// Whether `process` is the caller. A view can only be made in one's own.
fn is_own_process(ctx: &HandlerContext<'_>, process: u64) -> bool {
    crate::xproc_mem::process_pid(ctx.state, process) == Ok(ctx.state.process.process_id)
}

/// `NtMapViewOfSection(Section, Process, *Base, ZeroBits, CommitSize, *Offset,
/// *ViewSize, InheritDisposition, AllocationType, Protect)`.
///
/// shortcut: only in the calling process, map into another one when a program
/// needs it.
pub(super) fn map_view_of_section(ctx: &mut HandlerContext<'_>) -> Answer {
    const STATUS_ACCESS_DENIED: u64 = 0xC000_0022;
    let section = ctx.engine.read_rcx()?;
    let process = ctx.engine.read_rdx()?;
    let base_va = ctx.engine.read_r8()?;
    let offset_va = arg(ctx.engine, 5)?;
    let size_va = arg(ctx.engine, 6)?;
    let protect = arg(ctx.engine, 9)? & 0xFF;
    if base_va == 0 || size_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    if !is_own_process(ctx, process) {
        return ctx.finish(STATUS_ACCESS_DENIED);
    }
    let base = read_u64(ctx.engine, base_va)?;
    let size = read_u64(ctx.engine, size_va)?;
    let offset = match offset_va {
        0 => 0,
        at => read_u64(ctx.engine, at)?,
    };
    // The protection says what `FILE_MAP_*` access says: PAGE_WRITECOPY and its
    // executable form are FILE_MAP_COPY, the read-write ones FILE_MAP_WRITE.
    let access = match protect {
        0x08 | 0x80 => 1,
        0x04 | 0x40 => 2 | 4,
        _ => 4,
    };
    let view = memory::map_view_of_file(ctx, section, access, offset >> 32, offset, size, base)?;
    if view != 0 {
        let mapped = ctx.engine.virtual_query(view);
        write_u64(ctx.engine, base_va, view)?;
        write_u64(ctx.engine, size_va, mapped.region_size)?;
    }
    let answer = ctx.finish(view)?;
    with_status(ctx, answer)
}

/// `NtUnmapViewOfSection(Process, Base)`.
pub(super) fn unmap_view_of_section(ctx: &mut HandlerContext<'_>) -> Answer {
    let process = ctx.engine.read_rcx()?;
    let base = ctx.engine.read_rdx()?;
    if !is_own_process(ctx, process) {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    ctx.engine.write_rcx(base)?;
    let answer = memory::handle_unmap_view_of_file(ctx)?;
    with_status(ctx, answer)
}

/// Point the `UNICODE_STRING` or `STRING` at `at` to `length` bytes at `buffer`.
fn set_string(
    ctx: &mut HandlerContext<'_>,
    at: u64,
    length: usize,
    maximum: usize,
    buffer: u64,
) -> Result<()> {
    let clamp = |bytes: usize| u16::try_from(bytes).unwrap_or(u16::MAX);
    write_u16(ctx.engine, at, clamp(length))?;
    write_u16(ctx.engine, at.wrapping_add(2), clamp(maximum))?;
    write_u64(ctx.engine, at.wrapping_add(8), buffer)
}

/// Give `at` its own copy of `text`, for `RtlFreeUnicodeString` to release.
fn allocate_string(ctx: &mut HandlerContext<'_>, at: u64, text: &str) -> Result<u64> {
    let mut bytes = utf16_units_to_le(&text.encode_utf16().collect::<Vec<_>>());
    let length = bytes.len();
    if length > MAX_STRING_BYTES - 2 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    bytes.extend_from_slice(&[0, 0]);
    let size = u64::try_from(bytes.len())?;
    let buffer = allocate_fake_heap_block(ctx.engine, &ctx.heap, size);
    if buffer == 0 {
        return Ok(STATUS_NO_MEMORY);
    }
    ctx.engine.mem_write(buffer, &bytes)?;
    set_string(ctx, at, length, bytes.len(), buffer)?;
    Ok(STATUS_SUCCESS)
}

/// `RtlInitAnsiString(PANSI_STRING, PCSZ)`.
pub(super) fn init_ansi_string(ctx: &mut HandlerContext<'_>) -> Answer {
    let string = ctx.engine.read_rcx()?;
    let text = ctx.engine.read_rdx()?;
    if string == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    if text == 0 {
        set_string(ctx, string, 0, 0, 0)?;
    } else {
        let length = read_ansi_bytes(ctx.engine, text, MAX_STRING_BYTES)?.len();
        set_string(ctx, string, length, length + 1, text)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// `RtlAnsiStringToUnicodeString(Destination, Source, AllocateDestination)`.
pub(super) fn ansi_string_to_unicode_string(ctx: &mut HandlerContext<'_>) -> Answer {
    const STATUS_BUFFER_OVERFLOW: u64 = 0x8000_0005;
    let target = ctx.engine.read_rcx()?;
    let source = ctx.engine.read_rdx()?;
    let allocate = ctx.engine.read_r8()? & 0xFF != 0;
    if target == 0 || source == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let mut text = vec![0; usize::from(read_u16(ctx.engine, source)?)];
    let from = read_u64(ctx.engine, source.wrapping_add(8))?;
    ctx.engine.mem_read(from, &mut text)?;
    let text = decode_ansi_lossy(&text);
    if allocate {
        let status = allocate_string(ctx, target, &text)?;
        return ctx.finish(status);
    }
    let mut bytes = utf16_units_to_le(&text.encode_utf16().collect::<Vec<_>>());
    let length = bytes.len();
    bytes.extend_from_slice(&[0, 0]);
    let room = usize::from(read_u16(ctx.engine, target.wrapping_add(2))?);
    if bytes.len() > room {
        return ctx.finish(STATUS_BUFFER_OVERFLOW);
    }
    let buffer = read_u64(ctx.engine, target.wrapping_add(8))?;
    ctx.engine.mem_write(buffer, &bytes)?;
    set_string(ctx, target, length, room, buffer)?;
    ctx.finish(STATUS_SUCCESS)
}

/// How two `UNICODE_STRING`s compare, upper-cased first if `R8` says so.
fn compare(ctx: &mut HandlerContext<'_>) -> Result<std::cmp::Ordering> {
    let [left, right] = [ctx.engine.read_rcx()?, ctx.engine.read_rdx()?];
    let fold = ctx.engine.read_r8()? & 0xFF != 0;
    let left = read_unicode_string(ctx.engine, left)?.unwrap_or_default();
    let right = read_unicode_string(ctx.engine, right)?.unwrap_or_default();
    Ok(if fold {
        let upper = |text: &str| text.to_uppercase().encode_utf16().collect::<Vec<_>>();
        upper(&left).cmp(&upper(&right))
    } else {
        left.encode_utf16().cmp(right.encode_utf16())
    })
}

/// `RtlCompareUnicodeString(String1, String2, CaseInSensitive)`: a `LONG`.
pub(super) fn compare_unicode_string(ctx: &mut HandlerContext<'_>) -> Answer {
    let order = match compare(ctx)? {
        std::cmp::Ordering::Less => u64::from(u32::MAX),
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    ctx.finish(order)
}

/// `RtlEqualUnicodeString(String1, String2, CaseInSensitive)`: a `BOOLEAN`.
pub(super) fn equal_unicode_string(ctx: &mut HandlerContext<'_>) -> Answer {
    let equal = compare(ctx)?.is_eq();
    ctx.finish(u64::from(equal))
}

/// `RtlDuplicateUnicodeString(Flags, Source, Destination)`. The copy always ends
/// in a NUL, which a caller that did not ask for one cannot see.
pub(super) fn duplicate_unicode_string(ctx: &mut HandlerContext<'_>) -> Answer {
    /// `RTL_DUPLICATE_UNICODE_STRING_ALLOCATE_NULL_STRING`.
    const ALLOCATE_EMPTY: u32 = 2;
    let flags = u32::try_from(ctx.engine.read_rcx()? & 0xFFFF_FFFF)?;
    let source = ctx.engine.read_rdx()?;
    let target = ctx.engine.read_r8()?;
    if target == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let text = read_unicode_string(ctx.engine, source)?.unwrap_or_default();
    if text.is_empty() && flags & ALLOCATE_EMPTY == 0 {
        set_string(ctx, target, 0, 0, 0)?;
        return ctx.finish(STATUS_SUCCESS);
    }
    let status = allocate_string(ctx, target, &text)?;
    ctx.finish(status)
}

/// `RtlFormatCurrentUserKeyPath(PUNICODE_STRING)`: where `HKCU` is, for a caller
/// that opens keys by their NT path.
pub(super) fn format_current_user_key_path(ctx: &mut HandlerContext<'_>) -> Answer {
    let target = ctx.engine.read_rcx()?;
    if target == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let path = format!(
        r"\Registry\User\{}",
        crate::advapi32::security::USER_SID_TEXT
    );
    let status = allocate_string(ctx, target, &path)?;
    ctx.finish(status)
}
