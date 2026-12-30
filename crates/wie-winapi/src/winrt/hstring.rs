//! `HSTRING`: the Windows Runtime string type, and the six `Windows*String`
//! exports that manage it.
//!
//! An `HSTRING` is an immutable UTF-16 string behind an opaque handle, and the
//! handle is a pointer to a header, not to the characters:
//!
//! ```text
//!     flags (u32)   length (u32)   pad (u32)   pad (u32)   buffer (ptr)
//!     └─────────────────────── the HSTRING value points here ─────────┘
//! ```
//!
//! `buffer` names the first unit. A *reference* string — one built by
//! `WindowsCreateStringReference`, which allocates nothing — sets `flags` to 1
//! and points `buffer` at the caller's own storage; an owned string (what
//! [`create`] makes) leaves `flags` at 0 and keeps the units immediately after
//! the header.
//! The layout is ABI, not an implementation detail: a guest may build a
//! reference header itself and hand the address to `RoGetActivationFactory`
//! without ever calling the string API, which is exactly what a C++/WinRT
//! string literal does.
//!
//! # Why there is no refcount
//!
//! Real `HSTRING`s are reference counted and `WindowsDeleteString` drops one
//! reference. WIE's are single-owner blocks in the guest heap: `Duplicate`
//! copies, `Delete` is a no-op, and a block stays allocated until the guest
//! heap is torn down with the process. A refcount would buy nothing — the bytes
//! are already per-process and there is no cross-process window to lose them
//! to — while adding a table that a leaked handle could silently corrupt.

use anyhow::{Context as _, Result};
use wie_cpu::CpuEngine;

use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::{E_OUTOFMEMORY, E_POINTER, S_OK};

/// Bytes of the header an `HSTRING` handle points at: `flags`, `length`, two
/// padding words, then the character pointer.
const HEADER_BYTES: u64 = 24;

/// Offset of the unit count from the handle.
const LENGTH_OFFSET: u64 = 4;

/// Offset of the character pointer from the handle.
const BUFFER_OFFSET: u64 = 16;

/// Largest HSTRING WIE materialises (1 Mi units, 2 MiB). A guest that asks for
/// more has a length it computed wrongly, and the allocation would fail anyway.
const MAX_UNITS: usize = 0x10_0000;

/// Create an `HSTRING` holding `text`, returning its guest address (`0` when
/// the guest heap is exhausted).
pub(crate) fn create(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    text: &str,
) -> Result<u64> {
    let mut units: Vec<u16> = text.encode_utf16().take(MAX_UNITS).collect();
    units.push(0);
    let capacity = units.len();
    let unit_bytes = capacity
        .checked_mul(2)
        .context("HSTRING byte length overflow")?;
    let total = u64::try_from(unit_bytes)
        .context("HSTRING byte length fits u64")?
        .checked_add(HEADER_BYTES)
        .context("HSTRING allocation size overflow")?;
    let base = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, total);
    if base == 0 {
        return Ok(0);
    }
    let length = u32::try_from(capacity - 1).context("HSTRING length fits u32")?;
    let buffer = base.saturating_add(HEADER_BYTES);
    write_u32(engine, base, 0)?;
    write_u32(engine, base.saturating_add(LENGTH_OFFSET), length)?;
    write_u32(engine, base.saturating_add(8), 0)?;
    write_u32(engine, base.saturating_add(12), 0)?;
    write_u64(engine, base.saturating_add(BUFFER_OFFSET), buffer)?;
    let mut bytes = Vec::with_capacity(unit_bytes);
    for unit in &units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    write_bytes(engine, buffer, &bytes)?;
    Ok(base)
}

/// The length of `hstring` in UTF-16 units.
///
/// A null handle is the empty string (`0`), which is what every WinRT signature
/// that documents an optional string means by it.
pub(crate) fn length(engine: &mut dyn CpuEngine, hstring: u64) -> Result<u32> {
    if hstring == 0 {
        return Ok(0);
    }
    read_u32(engine, hstring.saturating_add(LENGTH_OFFSET))
}

/// Read `hstring` back as a host `String`.
///
/// The characters are reached through the handle's header, so this reads a
/// reference string — one whose units live in the caller's own storage — and an
/// owned one the same way.
pub(crate) fn read(engine: &mut dyn CpuEngine, hstring: u64) -> Result<String> {
    if hstring == 0 {
        return Ok(String::new());
    }
    let units = usize::try_from(length(engine, hstring)?).unwrap_or(0);
    if units == 0 {
        return Ok(String::new());
    }
    let byte_len = units.checked_mul(2).context("HSTRING read overflow")?;
    let buffer = read_u64(engine, hstring.saturating_add(BUFFER_OFFSET))?;
    if buffer == 0 {
        return Ok(String::new());
    }
    let mut bytes = vec![0_u8; byte_len];
    read_bytes(engine, buffer, &mut bytes)?;
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Ok(String::from_utf16_lossy(&wide))
}

/// `HRESULT WindowsCreateString(LPCWSTR src, UINT32 len, HSTRING *out)`.
///
/// `len` is the unit count, and a negative (`u32::MAX`) length means "NUL
/// terminated", which is what the SDK documents for `-1`.
pub(crate) fn handle_create_string(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let src = ctx.engine.read_rcx()?;
    let raw_len = ctx.engine.read_rdx()?;
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let text = read_units(&mut *ctx.engine, src, raw_len)?;
    let value = create(&mut *ctx.engine, ctx.state, &text)?;
    if value == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, value)?;
    ctx.finish(S_OK)
}

/// `HRESULT WindowsCreateStringReference(LPCWSTR src, UINT32 len,
/// HSTRING_HEADER *header, HSTRING *out)`.
///
/// The real contract hands back an `HSTRING` pointing *into* the caller's
/// header, so no copy is made and the string must not outlive the frame. WIE
/// copies instead — the guest keeps its handle either way, since the handle is
/// the header address and the header is ours — and leaves the caller's
/// `HSTRING_HEADER` untouched: its size is the caller's business, and a copy
/// that only lives until the frame ends would be freed with it.
pub(crate) fn handle_create_string_reference(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let src = ctx.engine.read_rcx()?;
    let raw_len = ctx.engine.read_rdx()?;
    let _header = ctx.engine.read_r8()?;
    let out = ctx.engine.read_r9()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let text = read_units(&mut *ctx.engine, src, raw_len)?;
    let value = create(&mut *ctx.engine, ctx.state, &text)?;
    if value == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, value)?;
    ctx.finish(S_OK)
}

/// The `(src, length)` pair a `Windows*String` call names, as text.
///
/// `len == u32::MAX` is the documented "NUL terminated" spelling and takes the
/// slow path; every other length is read as exactly that many units.
fn read_units(engine: &mut dyn CpuEngine, src: u64, raw_len: u64) -> Result<String> {
    let requested = u32::try_from(raw_len).unwrap_or(u32::MAX);
    if requested == u32::MAX {
        return crate::guest_string::read_utf16_lossy(engine, src, MAX_UNITS);
    }
    let units = usize::try_from(requested).unwrap_or(0);
    let mut bytes = vec![0_u8; units.saturating_mul(2)];
    read_bytes(engine, src, &mut bytes)?;
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Ok(String::from_utf16_lossy(&wide))
}

/// `HRESULT WindowsDeleteString(HSTRING value)`.
pub(crate) fn handle_delete_string(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // Nothing to release: an HSTRING block is owned by the guest heap. The call
    // still has to succeed, because a guest that sees a failure here leaks its
    // own bookkeeping instead.
    ctx.finish(S_OK)
}

/// `PCWSTR WindowsGetStringRawBuffer(HSTRING value, UINT32 *length)`.
pub(crate) fn handle_get_raw_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = ctx.engine.read_rcx()?;
    let length_out = ctx.engine.read_rdx()?;
    if value == 0 {
        return ctx.finish(0);
    }
    if length_out != 0 {
        let units = length(&mut *ctx.engine, value)?;
        write_u32(&mut *ctx.engine, length_out, units)?;
    }
    // The characters hang off the header, so the buffer is the pointer the
    // header holds — never the handle itself.
    let buffer = read_u64(&mut *ctx.engine, value.saturating_add(BUFFER_OFFSET))?;
    ctx.finish(buffer)
}

/// `HRESULT WindowsDuplicateString(HSTRING value, HSTRING *copy)`.
pub(crate) fn handle_duplicate_string(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let text = read(&mut *ctx.engine, value)?;
    let copy = create(&mut *ctx.engine, ctx.state, &text)?;
    if copy == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, copy)?;
    ctx.finish(S_OK)
}

/// `UINT32 WindowsGetStringLen(HSTRING value)`.
pub(crate) fn handle_get_length(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = ctx.engine.read_rcx()?;
    let units = length(&mut *ctx.engine, value)?;
    ctx.finish(u64::from(units))
}

/// `HRESULT WindowsCompareStringOrdinal(HSTRING left, HSTRING right,
/// INT32 *result)`.
///
/// An ordinal compare of the code-unit sequences, reporting `<0`, `0`, `>0` —
/// no culture, no case folding, which is what "ordinal" promises.
pub(crate) fn handle_compare_ordinal(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let left = ctx.engine.read_rcx()?;
    let right = ctx.engine.read_rdx()?;
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let left = read(&mut *ctx.engine, left)?;
    let right = read(&mut *ctx.engine, right)?;
    let ordering = match left.cmp(&right) {
        core::cmp::Ordering::Less => -1_i32,
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Greater => 1,
    };
    write_u32(
        &mut *ctx.engine,
        out,
        u32::from_le_bytes(ordering.to_le_bytes()),
    )?;
    ctx.finish(S_OK)
}

/// `BOOL WindowsIsStringEmpty(HSTRING string)`.
pub(crate) fn handle_is_string_empty(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = ctx.engine.read_rcx()?;
    let empty = value == 0 || length(&mut *ctx.engine, value)? == 0;
    ctx.finish(u64::from(empty))
}

/// `HRESULT WindowsStringHasEmbeddedNull(HSTRING string, BOOL *hasEmbedNull)`.
pub(crate) fn handle_string_has_embedded_null(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let value = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let has_null = if value == 0 {
        false
    } else {
        let units = usize::try_from(length(&mut *ctx.engine, value)?).unwrap_or(0);
        if units == 0 {
            false
        } else {
            let buffer = read_u64(&mut *ctx.engine, value.saturating_add(BUFFER_OFFSET))?;
            if buffer == 0 {
                false
            } else {
                let mut bytes = vec![0_u8; units.saturating_mul(2)];
                read_bytes(&mut *ctx.engine, buffer, &mut bytes)?;
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|pair| u16::from_le_bytes(*pair) == 0)
            }
        }
    };
    write_u32(&mut *ctx.engine, out, u32::from(has_null))?;
    ctx.finish(S_OK)
}

/// `HRESULT WindowsPreallocateStringBuffer(UINT32 length, WCHAR **charBuffer, HSTRING_BUFFER *bufferHandle)`.
pub(crate) fn handle_preallocate_string_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let raw_len = u32::try_from(ctx.engine.read_rcx()? & 0xFFFF_FFFF).unwrap_or(0);
    let char_buf_out = ctx.engine.read_rdx()?;
    let handle_out = ctx.engine.read_r8()?;
    if char_buf_out == 0 || handle_out == 0 {
        return ctx.finish(E_POINTER);
    }
    let units = usize::try_from(raw_len).unwrap_or(0).min(MAX_UNITS);
    let total = u64::try_from(units.saturating_add(1).saturating_mul(2))
        .unwrap_or(0)
        .saturating_add(HEADER_BYTES);
    let base = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(&mut *ctx.engine, total);
    if base == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    let buffer = base.saturating_add(HEADER_BYTES);
    let len_u32 = u32::try_from(units).unwrap_or(0);
    write_u32(&mut *ctx.engine, base, 0)?;
    write_u32(
        &mut *ctx.engine,
        base.saturating_add(LENGTH_OFFSET),
        len_u32,
    )?;
    write_u32(&mut *ctx.engine, base.saturating_add(8), 0)?;
    write_u32(&mut *ctx.engine, base.saturating_add(12), 0)?;
    write_u64(&mut *ctx.engine, base.saturating_add(BUFFER_OFFSET), buffer)?;
    let zeros = vec![0_u8; units.saturating_add(1).saturating_mul(2)];
    write_bytes(&mut *ctx.engine, buffer, &zeros)?;
    write_u64(&mut *ctx.engine, char_buf_out, buffer)?;
    write_u64(&mut *ctx.engine, handle_out, base)?;
    ctx.finish(S_OK)
}

/// `HRESULT WindowsPromoteStringBuffer(HSTRING_BUFFER bufferHandle, HSTRING *string)`.
pub(crate) fn handle_promote_string_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, handle)?;
    ctx.finish(S_OK)
}

/// `HRESULT WindowsDeleteStringBuffer(HSTRING_BUFFER bufferHandle)`.
pub(crate) fn handle_delete_string_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}
