//! The RTL environment-block family: `RtlCreateEnvironment`,
//! `RtlDestroyEnvironment`, `RtlQueryEnvironmentVariable_U`,
//! `RtlSetEnvironmentVariable` and `RtlExpandEnvironmentStrings_U` — what Wine's
//! `userenv.dll` imports to build a caller-owned environment block.
//!
//! WIE keeps the process environment as the name/value list in
//! [`crate::ProcessState::environment`] (see `kernel32/environment.rs`); these
//! five routines are the ntdll spelling of the same model. A caller-supplied
//! block is parsed out of guest memory, edited as a Rust list, and written back
//! into a fresh coherent-heap block — the pointer moves, which is why
//! `RtlSetEnvironmentVariable` takes a `PWSTR *`. A NULL block means "the
//! process environment", the case a caller reaches when it edits the inherited
//! block in place instead of cloning it.
//!
//! Expansion restates the `%NAME%` walk in `kernel32/environment.rs` rather than
//! forwarding to it: that helper is private, and it only resolves names against
//! the process environment, while these callers expand against their own block.

use anyhow::{Context, Result};

use super::{
    STATUS_BUFFER_TOO_SMALL, STATUS_INVALID_PARAMETER, STATUS_NO_MEMORY, STATUS_SUCCESS,
    STATUS_VARIABLE_NOT_FOUND,
};
use crate::guest_memory::{
    read_u16, read_u64, write_u16 as write_guest_u16, write_u32 as write_guest_u32,
    write_u64 as write_guest_u64,
};
use crate::guest_string::{
    decode_ansi_lossy, read_ansi_bytes, read_utf16_lossy, utf16_units_to_le,
};
use crate::kernel32::allocate_fake_heap_block;
use crate::{HandlerContext, WinApiHandlerResult};

/// `UNICODE_STRING.MaximumLength` and `.Buffer` (x64: `Length` u16 @0,
/// `MaximumLength` u16 @2).
const UNICODE_STRING_MAXIMUM_LENGTH: u64 = 2;
const UNICODE_STRING_BUFFER: u64 = 8;

/// Longest environment block WIE walks, in UTF-16 units, and the most variables
/// it keeps from one. Real blocks are a few KiB; both caps only bound a bogus
/// pointer or a corrupt length.
const MAX_BLOCK_UNITS: usize = 32 * 1024;
const MAX_VARIABLES: usize = 4096;

/// Longest single name or value read out of a `UNICODE_STRING`.
const MAX_STRING_UNITS: usize = 32 * 1024;

/// Handles `RtlCreateEnvironment(BOOLEAN CloneCurrentEnvironment, PWSTR
/// *NewEnvironment)` — a fresh double-NUL-terminated block, cloned from the
/// process environment when asked, whose empty form is just the two NULs.
pub(super) fn handle_rtl_create_environment(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let clone_current = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for RtlCreateEnvironment")?
        != 0;
    let out_va = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for RtlCreateEnvironment")?;
    if out_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }

    let entries = if clone_current {
        ctx.state.process.environment.clone()
    } else {
        Vec::new()
    };
    let block = write_env_block(ctx, &entries)?;
    if block == 0 {
        return ctx.finish(STATUS_NO_MEMORY);
    }
    write_guest_u64(&mut *ctx.engine, out_va, block)?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlDestroyEnvironment(PWSTR Environment)` — the release for the
/// block [`handle_rtl_create_environment`] allocated. A NULL block is not an
/// error, which is what a caller cleaning up twice would see.
pub(super) fn handle_rtl_destroy_environment(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let block = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for RtlDestroyEnvironment")?;
    if block != 0 {
        let _freed = ctx
            .heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .free_coherent(&mut *ctx.engine, block);
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlQueryEnvironmentVariable_U(PWSTR Environment, PUNICODE_STRING
/// Name, PUNICODE_STRING Value)`.
///
/// `Value` is an out-only `UNICODE_STRING`: its buffer must already be large
/// enough, its `MaximumLength` is the capacity check, and the written `Length`
/// excludes any terminator (`STATUS_BUFFER_TOO_SMALL` otherwise). A name the
/// block does not carry is `STATUS_VARIABLE_NOT_FOUND`, not an empty answer.
pub(super) fn handle_rtl_query_environment_variable_u(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let block = engine
        .read_rcx()
        .context("failed to read RCX for RtlQueryEnvironmentVariable_U")?;
    let name_va = engine
        .read_rdx()
        .context("failed to read RDX for RtlQueryEnvironmentVariable_U")?;
    let value_va = engine
        .read_r8()
        .context("failed to read R8 for RtlQueryEnvironmentVariable_U")?;
    if value_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let Some(name) = read_unicode_string(engine, name_va)? else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };
    if name.is_empty() {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }

    let process_environment = &ctx.state.process.environment;
    let entries = environment_entries(engine, process_environment, block)?;
    let Some(value) = find_value(&entries, &name) else {
        return ctx.finish(STATUS_VARIABLE_NOT_FOUND);
    };

    let bytes = utf16_units_to_le(&value.encode_utf16().collect::<Vec<u16>>());
    let needed = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    let maximum_length = read_u16(engine, value_va.wrapping_add(UNICODE_STRING_MAXIMUM_LENGTH))
        .context("failed to read UNICODE_STRING.MaximumLength")?;
    if needed > u32::from(maximum_length) {
        return ctx.finish(STATUS_BUFFER_TOO_SMALL);
    }
    let buffer = read_u64(engine, value_va.wrapping_add(UNICODE_STRING_BUFFER))
        .context("failed to read UNICODE_STRING.Buffer")?;
    if buffer == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    engine
        .mem_write(buffer, &bytes)
        .context("failed to write the environment variable value")?;
    write_guest_u16(engine, value_va, u16::try_from(needed).unwrap_or(u16::MAX))?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlSetEnvironmentVariable(PWSTR *Environment, PUNICODE_STRING Name,
/// PUNICODE_STRING Value)` — insert, replace, or (with a NULL or empty `Value`)
/// delete one variable.
///
/// A non-NULL `*Environment` is a caller-owned block: it is re-encoded into a
/// fresh block whose pointer is written back through `Environment`, the form
/// Wine's `CreateEnvironmentBlock` uses. A NULL one edits the process
/// environment in place, which is what `SetEnvironmentVariableW` reaches.
pub(super) fn handle_rtl_set_environment_variable(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let env_ptr_va = engine
        .read_rcx()
        .context("failed to read RCX for RtlSetEnvironmentVariable")?;
    let name_va = engine
        .read_rdx()
        .context("failed to read RDX for RtlSetEnvironmentVariable")?;
    let value_va = engine
        .read_r8()
        .context("failed to read R8 for RtlSetEnvironmentVariable")?;
    if env_ptr_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let Some(name) = read_unicode_string(engine, name_va)? else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };
    // An empty name, or one containing '=', could not be parsed back out of
    // the block.
    if name.is_empty() || name.contains('=') {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    // A `NULL` `Value` (or a NULL buffer) is the delete form, per the RTL
    // prototype; an empty string is a value like any other.
    let value = read_unicode_string(engine, value_va)?;
    let block = read_u64(engine, env_ptr_va)
        .context("failed to read the environment block pointer for RtlSetEnvironmentVariable")?;

    let process_environment = &ctx.state.process.environment;
    let mut entries = environment_entries(engine, process_environment, block)?;
    set_entry(&mut entries, &name, value.as_deref());

    if block == 0 {
        // The process environment is WIE's own list, so it is updated directly
        // and no block pointer appears for the caller to own.
        ctx.state.process.environment = entries;
        return ctx.finish(STATUS_SUCCESS);
    }
    let new_block = write_env_block(ctx, &entries)?;
    if new_block == 0 {
        return ctx.finish(STATUS_NO_MEMORY);
    }
    let _freed = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .free_coherent(&mut *ctx.engine, block);
    write_guest_u64(&mut *ctx.engine, env_ptr_va, new_block)?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlExpandEnvironmentStrings_U(PWSTR Environment, PUNICODE_STRING
/// Source, PUNICODE_STRING Target, PULONG ReturnLength)`.
///
/// `Target` is an out buffer whose `MaximumLength` is the capacity, so a
/// string that does not fit reports the required byte count through
/// `ReturnLength` (when the caller asked for it) and fails with
/// `STATUS_BUFFER_TOO_SMALL` — the two-answer contract callers loop on.
pub(super) fn handle_rtl_expand_environment_strings_u(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let block = engine
        .read_rcx()
        .context("failed to read RCX for RtlExpandEnvironmentStrings_U")?;
    let source_va = engine
        .read_rdx()
        .context("failed to read RDX for RtlExpandEnvironmentStrings_U")?;
    let target_va = engine
        .read_r8()
        .context("failed to read R8 for RtlExpandEnvironmentStrings_U")?;
    let return_length_va = engine
        .read_r9()
        .context("failed to read R9 for RtlExpandEnvironmentStrings_U")?;
    if target_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let Some(source) = read_unicode_string(engine, source_va)? else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };

    let process_environment = &ctx.state.process.environment;
    let entries = environment_entries(engine, process_environment, block)?;
    let expanded = expand_variables(&entries, &source);
    let units: Vec<u16> = expanded.encode_utf16().collect();
    let needed = units.len().saturating_mul(2);
    let needed_u32 = u32::try_from(needed).unwrap_or(u32::MAX);

    let maximum_length = read_u16(
        engine,
        target_va.wrapping_add(UNICODE_STRING_MAXIMUM_LENGTH),
    )
    .context("failed to read UNICODE_STRING.MaximumLength")?;
    if needed > usize::from(maximum_length) {
        if return_length_va != 0 {
            write_guest_u32(engine, return_length_va, needed_u32)?;
        }
        return ctx.finish(STATUS_BUFFER_TOO_SMALL);
    }
    // An expansion that came out empty needs no buffer at all, which is why the
    // pointer is only read (and required) when there is text to write.
    if needed > 0 {
        let buffer = read_u64(engine, target_va.wrapping_add(UNICODE_STRING_BUFFER))
            .context("failed to read UNICODE_STRING.Buffer")?;
        if buffer == 0 {
            return ctx.finish(STATUS_INVALID_PARAMETER);
        }
        engine
            .mem_write(buffer, &utf16_units_to_le(&units))
            .context("failed to write the expanded environment string")?;
    }
    write_guest_u16(engine, target_va, u16::try_from(needed).unwrap_or(u16::MAX))?;
    if return_length_va != 0 {
        write_guest_u32(engine, return_length_va, needed_u32)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Parse a `NAME=value\0…\0` block at `block` into name/value pairs: UTF-16
/// units when `wide`, ANSI bytes otherwise (`CreateProcess` accepts both).
///
/// A string with no `=` is skipped: it is not something the block format
/// defines, and carrying it would put an unparsable row back on the next write.
pub(crate) fn read_env_block(
    engine: &mut dyn wie_cpu::CpuEngine,
    block: u64,
    wide: bool,
) -> Result<Vec<(String, String)>> {
    let mut entries = Vec::new();
    if block == 0 {
        return Ok(entries);
    }
    let mut consumed_units = 0_usize;
    while consumed_units < MAX_BLOCK_UNITS && entries.len() < MAX_VARIABLES {
        let unit_bytes = if wide { 2 } else { 1 };
        let offset = u64::try_from(consumed_units.saturating_mul(unit_bytes)).unwrap_or(u64::MAX);
        let address = block.wrapping_add(offset);
        let units_left = MAX_BLOCK_UNITS - consumed_units;
        // The unit count is the cursor step: a lossy UTF-16 decode round-trips a
        // valid block, while ANSI bytes have to be counted before decoding.
        let (text, units) = if wide {
            let text = read_utf16_lossy(engine, address, units_left)
                .context("failed to read an environment block entry")?;
            let units = text.encode_utf16().count();
            (text, units)
        } else {
            let bytes = read_ansi_bytes(engine, address, units_left)
                .context("failed to read an ANSI environment block entry")?;
            (decode_ansi_lossy(&bytes), bytes.len())
        };
        if text.is_empty() {
            // The terminator: a block ends with the empty string after the
            // last variable's NUL.
            break;
        }
        // The `+ 1` steps over the entry's NUL.
        consumed_units = consumed_units.saturating_add(units).saturating_add(1);
        if let Some((name, value)) = text.split_once('=') {
            entries.push((name.to_owned(), value.to_owned()));
        }
    }
    Ok(entries)
}

/// Write `entries` as a fresh double-NUL-terminated UTF-16 block; 0 when the
/// heap cannot serve the request.
fn write_env_block(ctx: &mut HandlerContext<'_>, entries: &[(String, String)]) -> Result<u64> {
    let mut units: Vec<u16> = Vec::new();
    for (name, value) in entries {
        units.extend(format!("{name}={value}").encode_utf16());
        units.push(0);
    }
    units.push(0);
    let bytes = utf16_units_to_le(&units);
    let size = u64::try_from(bytes.len()).context("environment block length")?;
    let block = allocate_fake_heap_block(&mut *ctx.engine, &ctx.heap, size);
    if block == 0 {
        return Ok(0);
    }
    ctx.engine
        .mem_write(block, &bytes)
        .context("failed to write the environment block")?;
    Ok(block)
}

/// The entries of the caller's block, or the process environment for a NULL
/// one (the RTL's "current environment" shorthand).
fn environment_entries(
    engine: &mut dyn wie_cpu::CpuEngine,
    process_environment: &[(String, String)],
    block: u64,
) -> Result<Vec<(String, String)>> {
    if block == 0 {
        return Ok(process_environment.to_vec());
    }
    read_env_block(engine, block, true)
}

/// The value of `name`, matched case-insensitively as Windows does.
fn find_value<'a>(entries: &'a [(String, String)], name: &str) -> Option<&'a str> {
    entries
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Insert, replace, or (with `None`) delete one variable.
fn set_entry(entries: &mut Vec<(String, String)>, name: &str, value: Option<&str>) {
    let existing = entries
        .iter()
        .position(|(key, _)| key.eq_ignore_ascii_case(name));
    match (existing, value) {
        (Some(index), Some(value)) => {
            if let Some(slot) = entries.get_mut(index) {
                slot.1 = value.to_owned();
            }
        }
        (Some(index), None) => {
            entries.remove(index);
        }
        (None, Some(value)) => entries.push((name.to_owned(), value.to_owned())),
        (None, None) => {}
    }
}

/// The text of a `PUNICODE_STRING`; `None` only when the pointer or its buffer
/// is NULL.
///
/// An empty `Length` is the *empty string*, not an absent one: the RTL spells
/// "unset this variable" as a NULL buffer, and a caller that sets a variable to
/// an empty value passes a real buffer with no text.
pub(super) fn read_unicode_string(
    engine: &mut dyn wie_cpu::CpuEngine,
    string_va: u64,
) -> Result<Option<String>> {
    if string_va == 0 {
        return Ok(None);
    }
    let length =
        usize::from(read_u16(engine, string_va).context("failed to read UNICODE_STRING.Length")?);
    let buffer = read_u64(engine, string_va.wrapping_add(UNICODE_STRING_BUFFER))
        .context("failed to read UNICODE_STRING.Buffer")?;
    if buffer == 0 {
        return Ok(None);
    }
    let units = (length / 2).min(MAX_STRING_UNITS);
    if units == 0 {
        return Ok(Some(String::new()));
    }
    read_utf16_lossy(engine, buffer, units).map(Some)
}

/// Substitute `%NAME%` references from `entries`.
///
/// An unmatched `%` and an unknown variable are both left verbatim, which is
/// what Windows does — `50%` in a string survives expansion unchanged.
fn expand_variables(entries: &[(String, String)], input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('%') {
        let (before, after_open) = rest.split_at(open);
        out.push_str(before);
        let tail = after_open.get(1..).unwrap_or("");
        if let Some(close) = tail.find('%') {
            let name = tail.get(..close).unwrap_or("");
            if let Some(value) = find_value(entries, name) {
                out.push_str(value);
            } else {
                // Unknown name: keep the original `%NAME%` text.
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
            rest = tail.get(close.saturating_add(1)..).unwrap_or("");
        } else {
            // No closing '%': the remainder is literal.
            out.push('%');
            out.push_str(tail);
            return out;
        }
    }
    out.push_str(rest);
    out
}
