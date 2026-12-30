//! Handles Windows ICU (`icu.dll` and `icuuc.dll`) — UTF-16/UTF-32/UTF-8
//! character classification, case folding, string conversion, and minimal
//! converter/break-iterator/regex entry points.
//!
//! Pure Rust (zero `unsafe`). Used by Qt5/Qt6 (`Qt5Core`/`Qt6Core`), KeePassXC,
//! StarUML, and Windows Terminal.

use anyhow::Result;

use crate::guest_memory::{read_u16, read_u64, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

/// `U_ZERO_ERROR` (utypes.h).
const U_ZERO_ERROR: i32 = 0;
/// `U_ILLEGAL_ARGUMENT_ERROR` (utypes.h).
const U_ILLEGAL_ARGUMENT_ERROR: i32 = 1;
/// `U_BUFFER_OVERFLOW_ERROR` (utypes.h).
const U_BUFFER_OVERFLOW_ERROR: i32 = 15;
/// `U_UNSUPPORTED_ERROR` (utypes.h).
const U_UNSUPPORTED_ERROR: i32 = 16;

/// Fake converter handle for `ucnv_open` (non-null).
const FAKE_UCNV_HANDLE: u64 = 0x5B00_0001;

crate::soft_dispatch::soft_exports! {
    ("u_chartype", handle_u_char_type),
    ("u_countchar32", handle_u_count_char32),
    ("u_foldcase", handle_u_fold_case),
    ("u_strlen", handle_u_strlen),
    ("u_strtoutf32", handle_u_str_to_utf32),
    ("ubrk_close", handle_noop_void),
    ("ubrk_next", handle_ubrk_done),
    ("ubrk_open", handle_unsupported_open_at_3),
    ("ucnv_cbfromuwriteuchars", handle_noop_void),
    ("ucnv_cbtouwriteuchars", handle_noop_void),
    ("ucnv_close", handle_noop_void),
    ("ucnv_countavailable", handle_ucnv_count_available),
    ("ucnv_from_u_callback_substitute", handle_noop_void),
    ("ucnv_fromucountpending", handle_zero),
    ("ucnv_fromunicode", handle_ucnv_from_unicode),
    ("ucnv_getavailablename", handle_ucnv_utf8_name),
    ("ucnv_getfromucallback", handle_noop_void),
    ("ucnv_getmaxcharsize", handle_ucnv_get_max_char_size),
    ("ucnv_getname", handle_ucnv_utf8_name),
    ("ucnv_getstandardname", handle_ucnv_utf8_name),
    ("ucnv_gettoucallback", handle_noop_void),
    ("ucnv_open", handle_ucnv_open),
    ("ucnv_reset", handle_noop_void),
    ("ucnv_setfromucallback", handle_noop_void),
    ("ucnv_settoucallback", handle_noop_void),
    ("ucnv_to_u_callback_substitute", handle_noop_void),
    ("ucnv_toucountpending", handle_zero),
    ("ucnv_tounicode", handle_ucnv_to_unicode),
    ("uregex_close", handle_noop_void),
    ("uregex_matches", handle_zero),
    ("uregex_open", handle_unsupported_open_at_4),
    ("uregex_setstacklimit", handle_noop_void),
    ("uregex_settext", handle_noop_void),
    ("uregex_settimelimit", handle_noop_void),
}

fn handle_zero(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0)
}

fn handle_noop_void(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0)
}

/// `UBRK_DONE` (`-1`).
fn handle_ubrk_done(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(u64::from(u32::MAX))
}

fn write_status(ctx: &mut HandlerContext<'_>, status_va: u64, code: i32) -> Result<()> {
    if status_va != 0 {
        write_u32(ctx.engine, status_va, code.cast_unsigned())?;
    }
    Ok(())
}

/// `ubrk_open(type, locale, text, textLength, status)` — `status` at arg 4.
fn handle_unsupported_open_at_3(ctx: &mut HandlerContext<'_>) -> Answer {
    let status_va = arg(ctx.engine, 4)?;
    write_status(ctx, status_va, U_UNSUPPORTED_ERROR)?;
    ctx.finish(0)
}

/// `uregex_open(pattern, patternLength, flags, pe, status)` — `status` at arg 4.
fn handle_unsupported_open_at_4(ctx: &mut HandlerContext<'_>) -> Answer {
    let status_va = arg(ctx.engine, 4)?;
    write_status(ctx, status_va, U_UNSUPPORTED_ERROR)?;
    ctx.finish(0)
}

/// `int8_t u_charType(UChar32 c)`.
fn handle_u_char_type(ctx: &mut HandlerContext<'_>) -> Answer {
    let cp = u32::try_from(arg(ctx.engine, 0)? & 0xFFFF_FFFF)?;
    let cat: u8 = match char::from_u32(cp) {
        None => 0,                                 // U_UNASSIGNED
        Some(c) if c.is_uppercase() => 1,          // U_UPPERCASE_LETTER
        Some(c) if c.is_lowercase() => 2,          // U_LOWERCASE_LETTER
        Some(c) if c.is_alphabetic() => 5,         // U_OTHER_LETTER
        Some(c) if c.is_ascii_digit() => 9,        // U_DECIMAL_DIGIT_NUMBER
        Some(c) if c.is_numeric() => 11,           // U_OTHER_NUMBER
        Some(c) if c == ' ' => 12,                 // U_SPACE_SEPARATOR
        Some(c) if c.is_control() => 15,           // U_CONTROL_CHAR
        Some(c) if c.is_whitespace() => 12,        // U_SPACE_SEPARATOR
        Some(c) if c.is_ascii_punctuation() => 23, // U_OTHER_PUNCTUATION
        Some(_) => 27,                             // U_OTHER_SYMBOL
    };
    ctx.finish(u64::from(cat))
}

/// `UChar32 u_foldCase(UChar32 c, uint32_t options)`.
fn handle_u_fold_case(ctx: &mut HandlerContext<'_>) -> Answer {
    let cp = u32::try_from(arg(ctx.engine, 0)? & 0xFFFF_FFFF)?;
    let folded = char::from_u32(cp)
        .and_then(|c| c.to_lowercase().next())
        .map_or(cp, u32::from);
    ctx.finish(u64::from(folded))
}

/// Read `len` UTF-16 code units from `va` (`len < 0` reads until NUL).
fn read_u16_slice(engine: &mut dyn wie_cpu::CpuEngine, va: u64, len: i32) -> Result<Vec<u16>> {
    const MAX_UNITS: usize = 0x10_0000;
    let mut out = Vec::new();
    if va == 0 {
        return Ok(out);
    }
    let limit = if len < 0 {
        MAX_UNITS
    } else {
        usize::try_from(len).unwrap_or(0).min(MAX_UNITS)
    };
    for i in 0..limit {
        let unit = read_u16(engine, va.wrapping_add(u64::try_from(i)? * 2))?;
        if len < 0 && unit == 0 {
            break;
        }
        out.push(unit);
    }
    Ok(out)
}

/// `int32_t u_strlen(const UChar *s)`.
fn handle_u_strlen(ctx: &mut HandlerContext<'_>) -> Answer {
    let ptr = arg(ctx.engine, 0)?;
    let units = read_u16_slice(ctx.engine, ptr, -1)?;
    ctx.finish(u64::try_from(units.len())?)
}

/// `int32_t u_countChar32(const UChar *s, int32_t length)`.
fn handle_u_count_char32(ctx: &mut HandlerContext<'_>) -> Answer {
    let ptr = arg(ctx.engine, 0)?;
    let len = u32::try_from(arg(ctx.engine, 1)? & 0xFFFF_FFFF)?.cast_signed();
    let units = read_u16_slice(ctx.engine, ptr, len)?;
    let count = char::decode_utf16(units).count();
    ctx.finish(u64::try_from(count)?)
}

/// `UChar32 *u_strToUTF32(dest, destCapacity, pDestLength, src, srcLength, pErrorCode)`.
fn handle_u_str_to_utf32(ctx: &mut HandlerContext<'_>) -> Answer {
    let dest = arg(ctx.engine, 0)?;
    let cap = u32::try_from(arg(ctx.engine, 1)? & 0xFFFF_FFFF)?.cast_signed();
    let out_len_va = arg(ctx.engine, 2)?;
    let src = arg(ctx.engine, 3)?;
    let src_len = u32::try_from(arg(ctx.engine, 4)? & 0xFFFF_FFFF)?.cast_signed();
    let status_va = arg(ctx.engine, 5)?;

    if src == 0 || cap < 0 {
        write_status(ctx, status_va, U_ILLEGAL_ARGUMENT_ERROR)?;
        return ctx.finish(dest);
    }
    let units = read_u16_slice(ctx.engine, src, src_len)?;
    let chars: Vec<u32> = char::decode_utf16(units)
        .map(|r| u32::from(r.unwrap_or(char::REPLACEMENT_CHARACTER)))
        .collect();
    let needed = i32::try_from(chars.len()).unwrap_or(i32::MAX);
    if out_len_va != 0 {
        write_u32(ctx.engine, out_len_va, needed.cast_unsigned())?;
    }
    let cap_usize = usize::try_from(cap).unwrap_or(0);
    if dest != 0 {
        let to_write = chars.len().min(cap_usize);
        for (i, &cp) in chars.iter().take(to_write).enumerate() {
            write_u32(ctx.engine, dest.wrapping_add(u64::try_from(i)? * 4), cp)?;
        }
        if chars.len() < cap_usize {
            write_u32(
                ctx.engine,
                dest.wrapping_add(u64::try_from(chars.len())? * 4),
                0,
            )?;
        }
    }
    let status = if chars.len() > cap_usize {
        U_BUFFER_OVERFLOW_ERROR
    } else {
        U_ZERO_ERROR
    };
    write_status(ctx, status_va, status)?;
    ctx.finish(dest)
}

/// `UConverter *ucnv_open(const char *converterName, UErrorCode *err)`.
fn handle_ucnv_open(ctx: &mut HandlerContext<'_>) -> Answer {
    let status_va = arg(ctx.engine, 1)?;
    write_status(ctx, status_va, U_ZERO_ERROR)?;
    ctx.finish(FAKE_UCNV_HANDLE)
}

fn handle_ucnv_count_available(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(1)
}

fn handle_ucnv_get_max_char_size(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(4)
}

/// Returns a static guest pointer to `"UTF-8\0"`.
fn handle_ucnv_utf8_name(ctx: &mut HandlerContext<'_>) -> Answer {
    let ptr = crate::kernel32::allocate_fake_heap_block(ctx.engine, &ctx.heap, 8);
    if ptr != 0 {
        ctx.engine.mem_write(ptr, b"UTF-8\0")?;
    }
    ctx.finish(ptr)
}

/// `void ucnv_fromUnicode(cnv, char **target, const char *targetLimit,
/// const UChar **source, const UChar *sourceLimit, int32_t *offsets,
/// UBool flush, UErrorCode *err)`: UTF-16 -> UTF-8.
fn handle_ucnv_from_unicode(ctx: &mut HandlerContext<'_>) -> Answer {
    let target_pp = arg(ctx.engine, 1)?;
    let target_limit = arg(ctx.engine, 2)?;
    let source_pp = arg(ctx.engine, 3)?;
    let source_limit = arg(ctx.engine, 4)?;
    let status_va = arg(ctx.engine, 7)?;
    if target_pp == 0 || source_pp == 0 {
        write_status(ctx, status_va, U_ILLEGAL_ARGUMENT_ERROR)?;
        return ctx.finish(0);
    }
    let mut target = read_u64(ctx.engine, target_pp)?;
    let mut source = read_u64(ctx.engine, source_pp)?;
    let mut units = Vec::new();
    while source + 2 <= source_limit {
        units.push(read_u16(ctx.engine, source)?);
        source += 2;
    }
    let text = String::from_utf16_lossy(&units);
    let bytes = text.as_bytes();
    let room = usize::try_from(target_limit.saturating_sub(target)).unwrap_or(0);
    let write_len = bytes.len().min(room);
    if write_len > 0 {
        ctx.engine.mem_write(target, &bytes[..write_len])?;
        target = target.saturating_add(u64::try_from(write_len)?);
    }
    write_u64(ctx.engine, target_pp, target)?;
    write_u64(ctx.engine, source_pp, source)?;
    let status = if write_len < bytes.len() {
        U_BUFFER_OVERFLOW_ERROR
    } else {
        U_ZERO_ERROR
    };
    write_status(ctx, status_va, status)?;
    ctx.finish(0)
}

/// `void ucnv_toUnicode(cnv, UChar **target, const UChar *targetLimit,
/// const char **source, const char *sourceLimit, int32_t *offsets,
/// UBool flush, UErrorCode *err)`: UTF-8 -> UTF-16.
fn handle_ucnv_to_unicode(ctx: &mut HandlerContext<'_>) -> Answer {
    let target_pp = arg(ctx.engine, 1)?;
    let target_limit = arg(ctx.engine, 2)?;
    let source_pp = arg(ctx.engine, 3)?;
    let source_limit = arg(ctx.engine, 4)?;
    let status_va = arg(ctx.engine, 7)?;
    if target_pp == 0 || source_pp == 0 {
        write_status(ctx, status_va, U_ILLEGAL_ARGUMENT_ERROR)?;
        return ctx.finish(0);
    }
    let mut target = read_u64(ctx.engine, target_pp)?;
    let source = read_u64(ctx.engine, source_pp)?;
    let src_len = usize::try_from(source_limit.saturating_sub(source)).unwrap_or(0);
    let mut bytes = vec![0_u8; src_len];
    if src_len > 0 {
        ctx.engine.mem_read(source, &mut bytes)?;
    }
    let text = String::from_utf8_lossy(&bytes);
    let units: Vec<u16> = text.encode_utf16().collect();
    let room_units = usize::try_from(target_limit.saturating_sub(target) / 2).unwrap_or(0);
    let write_units = units.len().min(room_units);
    if write_units > 0 {
        let out_bytes: Vec<u8> = units[..write_units]
            .iter()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        ctx.engine.mem_write(target, &out_bytes)?;
        target = target.saturating_add(u64::try_from(write_units)? * 2);
    }
    write_u64(ctx.engine, target_pp, target)?;
    write_u64(ctx.engine, source_pp, source_limit)?;
    let status = if write_units < units.len() {
        U_BUFFER_OVERFLOW_ERROR
    } else {
        U_ZERO_ERROR
    };
    write_status(ctx, status_va, status)?;
    ctx.finish(0)
}
