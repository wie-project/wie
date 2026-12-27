//! USER32 character + formatting lane (soft-dispatch): `CharUpperW`,
//! `CharLowerW`, `CharLowerA`, `CharUpperBuffW`, `CharPrevExA`, `wsprintfA` /
//! `wsprintfW`, plus the trivial no-op exports (`SetProcessDefaultLayout`,
//! `WinHelpW`) and the `DialogBoxParamW` fallback arm.
//!
//! Routed from `dispatch_user32_extra` (user32/mod.rs) — the string-match
//! fallback the dense `WinApiId` table does not cover. The first six are the
//! notepad imports the import census flagged as unhandled; the char-case
//! family is what Wine's `msacm32` / `avifil32` DllMain converts its tables
//! with. None are hot-path.

use super::{
    Context, HandlerContext, Result, WinApiHandlerResult, read_guest_ansi_lossy,
    read_guest_utf16_lossy,
};
use crate::win64_args::{ArgReg, FIRST_STACK_ARG_INDEX, arg, read_arg};

/// Cap for an in-place char-case string read and a `wsprintf` format read.
const STRING_READ_MAX: usize = 4096;
/// Cap for one `wsprintfA` / `wsprintfW` result: Win32 truncates at 1024
/// characters (`WSPRINTF_MAX`), and one A-variant character is one byte. The
/// `wsprintf` family has no buffer-length argument (the unsafe variant), so
/// this cap is the only bound a hostile format meets; the returned length is
/// the pre-NUL unit count actually written.
const WSPRINTF_OUTPUT_MAX: usize = 1024;
/// Cap for one `CharUpperBuffW` in-place conversion, for the same reason: the
/// unit count is guest-supplied and an unbounded one is an unbounded buffer.
const CHAR_BUFF_MAX_UNITS: usize = STRING_READ_MAX;

/// Dispatches the char/format lane of `dispatch_user32_extra`.
pub(crate) fn dispatch_charfmt(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let lowercase_name = name.to_ascii_lowercase();
    match lowercase_name.as_str() {
        "charlowera" => Ok(Some(handle_char_lower_a(ctx)?)),
        "charlowerw" => Ok(Some(handle_char_lower_w(ctx)?)),
        "charuppera" => Ok(Some(handle_char_upper_a(ctx)?)),
        "charupperbuffw" => Ok(Some(handle_char_upper_buff_w(ctx)?)),
        "charupperw" => Ok(Some(handle_char_upper_w(ctx)?)),
        "charprevexa" => Ok(Some(handle_char_prev_ex_a(ctx)?)),
        // DialogBoxParamW's IAT is normally rewritten to the in-guest
        // modal-loop stub (wie-runtime/guest_stubs), whose callee is the dense
        // CreateDialogParamW row — so this arm is only the fallback for a
        // guest that reaches the host stop anyway. CreateDialogParamW and
        // DialogBoxParamW share the same five Win64 arguments, so routing to
        // the existing CreateDialogParamW machinery mirrors the real flow.
        "dialogboxparamw" => Ok(Some(super::handle_create_dialog_param_w(ctx)?)),
        "setprocessdefaultlayout" => Ok(Some(handle_set_process_default_layout(ctx)?)),
        "winhelpw" => Ok(Some(handle_win_help_w(ctx)?)),
        "wsprintfa" => Ok(Some(handle_wsprintf_a(ctx)?)),
        "wsprintfw" => Ok(Some(handle_wsprintf_w(ctx)?)),
        _ => Ok(None),
    }
}

/// Handles `USER32.dll!CharUpperW`.
pub(crate) fn handle_char_upper_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    char_case(ctx, true, true, "CharUpperW")
}

/// Handles `USER32.dll!CharLowerW`.
pub(crate) fn handle_char_lower_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    char_case(ctx, true, false, "CharLowerW")
}

/// Handles `USER32.dll!CharLowerA`.
pub(crate) fn handle_char_lower_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    char_case(ctx, false, false, "CharLowerA")
}

/// Handles `USER32.dll!CharUpperA` — the ANSI spelling of
/// [`handle_char_upper_w`], for the guests that predate the `W` family.
pub(crate) fn handle_char_upper_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    char_case(ctx, false, true, "CharUpperA")
}

/// Shared `CharUpperW` / `CharLowerW` / `CharLowerA` body.
///
/// Win64 ABI: `rcx` = `lpsz`, and the Win32 dual meaning of that argument is
/// the spec, not a shortcut: when `HIWORD(lpsz) == 0` (below `0x10000`) the
/// value IS a single character — a UTF-16 code unit for the W variants, one
/// ANSI byte for the A variant — which is converted and returned; otherwise it
/// is a pointer to a NUL-terminated string, which is converted in place and
/// `lpsz` is returned.
///
/// Conversion is ASCII-only: a length-changing mapping (ß→SS) would overflow
/// the guest's own buffer, and a per-code-unit map round-trips every other BMP
/// unit exactly.
fn char_case(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    upper: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let value = read_arg(engine, ArgReg::Rcx, api_name)?;

    if value < 0x1_0000 {
        let converted = if wide {
            u64::from(case_unit(u16::try_from(value).unwrap_or(0), upper))
        } else {
            u64::from(case_byte(u8::try_from(value & 0xFF).unwrap_or(0), upper))
        };
        return ctx.finish(converted);
    }

    if wide {
        let text = read_guest_utf16_lossy(engine, value, STRING_READ_MAX)
            .with_context(|| format!("failed to read {api_name} string"))?;
        let converted: String = text
            .chars()
            .map(|c| {
                if upper {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect();
        let mut units: Vec<u16> = converted.encode_utf16().collect();
        units.push(0);
        crate::guest_string::write_utf16_units(engine, value, &units)
            .with_context(|| format!("failed to write {api_name} result"))?;
    } else {
        // Byte-for-byte in place. The lossy ANSI reader decodes to UTF-8, and
        // re-encoding that can change the byte length (a CP1252 byte and its
        // two-byte UTF-8 spelling differ) — which an in-place conversion of
        // the guest's own buffer may not do.
        let bytes = crate::guest_string::read_ansi_bytes(engine, value, STRING_READ_MAX)
            .with_context(|| format!("failed to read {api_name} string"))?;
        if !bytes.is_empty() {
            let converted: Vec<u8> = bytes.iter().map(|byte| case_byte(*byte, upper)).collect();
            super::write_guest_bytes(engine, value, &converted)
                .with_context(|| format!("failed to write {api_name} result"))?;
        }
    }

    ctx.finish(value)
}

/// Handles `USER32.dll!CharUpperBuffW`.
///
/// Win64 ABI: `rcx` = `lpsz`, `rdx` = `cchLength`. Exactly `cchLength` UTF-16
/// code units are uppercased in place — no NUL is involved, and nothing past
/// the count is touched — and the count actually converted is returned. The
/// raw units are read and written as units rather than round-tripped through a
/// lossy decode, so a lone surrogate in the buffer survives unchanged.
pub(crate) fn handle_char_upper_buff_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let address = read_arg(engine, ArgReg::Rcx, "CharUpperBuffW")?;
    let count_raw = read_arg(engine, ArgReg::Rdx, "CharUpperBuffW")?;
    let count = u32::try_from(count_raw & u64::from(u32::MAX)).unwrap_or(0);
    if address == 0 || count == 0 {
        return ctx.finish(0);
    }

    let units = usize::try_from(count)
        .unwrap_or(usize::MAX)
        .min(CHAR_BUFF_MAX_UNITS);
    let byte_length = units
        .checked_mul(std::mem::size_of::<u16>())
        .context("CharUpperBuffW byte length overflow")?;
    let mut bytes = vec![0_u8; byte_length];
    engine
        .mem_read(address, &mut bytes)
        .context("failed to read CharUpperBuffW buffer")?;
    for pair in bytes.as_chunks_mut::<2>().0 {
        *pair = case_unit(u16::from_le_bytes(*pair), true).to_le_bytes();
    }
    engine
        .mem_write(address, &bytes)
        .context("failed to write CharUpperBuffW buffer")?;

    ctx.finish(u64::try_from(units).unwrap_or(0))
}

/// ASCII-only case map of one UTF-16 code unit.
///
/// `u16` has no `to_ascii_uppercase` (only `u8` and `char` do), so the letter
/// range is spelled out; every other unit is the identity.
fn case_unit(unit: u16, upper: bool) -> u16 {
    if upper {
        if (0x61..=0x7A).contains(&unit) {
            unit.wrapping_sub(0x20)
        } else {
            unit
        }
    } else if (0x41..=0x5A).contains(&unit) {
        unit.wrapping_add(0x20)
    } else {
        unit
    }
}

/// ASCII-only case map of one ANSI byte.
fn case_byte(byte: u8, upper: bool) -> u8 {
    if upper {
        byte.to_ascii_uppercase()
    } else {
        byte.to_ascii_lowercase()
    }
}

/// Handles `USER32.dll!CharPrevExA`.
///
/// Win64 ABI: `rcx` = `lpszStart`, `rdx` = `lpszCurrent`, `r8` = `dwFlags`.
/// ANSI is one byte per character, so the previous character is one byte back,
/// clamped to never step before the string start. The flags parameter only
/// matters for DBCS lead-byte handling, which is out of scope.
pub(crate) fn handle_char_prev_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let start = read_arg(engine, ArgReg::Rcx, "CharPrevExA")?;
    let current = read_arg(engine, ArgReg::Rdx, "CharPrevExA")?;
    let _flags = read_arg(engine, ArgReg::R8, "CharPrevExA")?;

    let previous = if current > start { current - 1 } else { start };
    ctx.finish(previous)
}

/// Handles `USER32.dll!SetProcessDefaultLayout` — a no-op TRUE.
///
/// The guest layout direction (LTR/RTL) is never observed by the window
/// machinery, so the request is accepted and ignored.
pub(crate) fn handle_set_process_default_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _layout = read_arg(ctx.engine, ArgReg::Rcx, "SetProcessDefaultLayout")?;
    ctx.finish(1)
}

/// Handles `USER32.dll!WinHelpW` — a no-op TRUE.
///
/// The help viewer is not emulated; the call is accepted so the guest keeps
/// running (Windows help is a UX nicety, never load-bearing).
pub(crate) fn handle_win_help_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _hwnd = read_arg(ctx.engine, ArgReg::Rcx, "WinHelpW")?;
    let _help_file = read_arg(ctx.engine, ArgReg::Rdx, "WinHelpW")?;
    let _command = read_arg(ctx.engine, ArgReg::R8, "WinHelpW")?;
    let _data = read_arg(ctx.engine, ArgReg::R9, "WinHelpW")?;
    ctx.finish(1)
}

/// Handles `USER32.dll!wsprintfA`.
pub(crate) fn handle_wsprintf_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wsprintf(ctx, false, "wsprintfA")
}

/// Handles `USER32.dll!wsprintfW`.
pub(crate) fn handle_wsprintf_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wsprintf(ctx, true, "wsprintfW")
}

/// Shared `wsprintfA` / `wsprintfW` body — the printf family's unbounded form.
///
/// Win64 ABI: `rcx` = `lpOut`, `rdx` = `lpFmt`, then the varargs. With only two
/// fixed arguments, the first two varargs ride in R8/R9 and the rest spill to
/// the stack at `RSP+0x28`, `RSP+0x30`, … — the same slot order a va_list
/// built over the caller's frame would give (the ucrt `_vsnwprintf` reader
/// walks that va_list; this walks the inline slots directly).
///
/// Supported conversions: `%s` (a string pointer in the variant's width),
/// `%d`/`%i`/`%u`/`%x`/`%X` (32-bit values from one 8-byte vararg slot), `%c`
/// (one character), `%p` (a pointer as uppercase hex), the `%%` escape, and
/// plain text. Width/precision/flags and `%f` are deliberately unsupported
/// (YAGNI — the census target is notepad's status-bar and find-dialog text).
/// Returns the number of characters written, excluding the terminating NUL.
fn wsprintf(ctx: &mut HandlerContext<'_>, wide: bool, api: &str) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out_va = read_arg(engine, ArgReg::Rcx, api)?;
    let fmt_va = read_arg(engine, ArgReg::Rdx, api)?;
    if out_va == 0 || fmt_va == 0 {
        return ctx.finish(0);
    }
    let first_vararg = read_arg(engine, ArgReg::R8, api)?;
    let second_vararg = read_arg(engine, ArgReg::R9, api)?;

    let fmt = if wide {
        read_guest_utf16_lossy(engine, fmt_va, STRING_READ_MAX)
    } else {
        read_guest_ansi_lossy(engine, fmt_va, STRING_READ_MAX)
    }
    .with_context(|| format!("failed to read {api} format"))?;

    let mut out: Vec<u16> = Vec::with_capacity(64);
    // Vararg cursor: slot 0/1 are R8/R9, slot 2+ are the caller's stack.
    let mut vararg_slot: u64 = 0;
    let mut next_vararg = |engine: &mut dyn wie_cpu::CpuEngine| -> Result<u64> {
        let value = match vararg_slot {
            0 => first_vararg,
            1 => second_vararg,
            _ => {
                let index = usize::try_from(vararg_slot.saturating_sub(2)).unwrap_or(0);
                arg(engine, index.saturating_add(FIRST_STACK_ARG_INDEX))?
            }
        };
        vararg_slot = vararg_slot.saturating_add(1);
        Ok(value)
    };

    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if out.len() >= WSPRINTF_OUTPUT_MAX {
            break;
        }
        if c != '%' {
            push_char_capped(&mut out, c);
            continue;
        }
        let Some(spec) = chars.next() else {
            // Trailing '%' with nothing left to specify — literal.
            push_capped(&mut out, "%".encode_utf16());
            break;
        };
        match spec {
            '%' => push_capped(&mut out, "%".encode_utf16()),
            's' => {
                let ptr = next_vararg(engine)?;
                let text = if wide {
                    read_guest_utf16_lossy(engine, ptr, STRING_READ_MAX)
                } else {
                    read_guest_ansi_lossy(engine, ptr, STRING_READ_MAX)
                }
                .unwrap_or_default();
                push_capped(&mut out, text.encode_utf16());
            }
            'c' => {
                let vararg = next_vararg(engine)?;
                // One character, in the variant's own width: a UTF-16 unit for
                // the W form, one ANSI byte for the A form (where a wider unit
                // has no byte spelling).
                let unit = if wide {
                    u16::try_from(vararg & 0xFFFF).unwrap_or(0)
                } else {
                    u16::from(u8::try_from(vararg & 0xFF).unwrap_or(0))
                };
                push_capped(&mut out, std::iter::once(unit));
            }
            'p' => {
                // A pointer, as uppercase hex with no `0x` prefix and no
                // padding — the width of the value itself.
                let vararg = next_vararg(engine)?;
                push_capped(&mut out, format!("{vararg:X}").encode_utf16());
            }
            'd' | 'i' => {
                let vararg = next_vararg(engine)?;
                // %d/%i is a 32-bit int: sign-extend the low slot word so
                // stale high bytes never leak into the printed value (the
                // ucrt walker's rule).
                let low = u32::try_from(vararg & u64::from(u32::MAX)).unwrap_or(0);
                let signed = i64::from(i32::from_ne_bytes(low.to_ne_bytes()));
                push_capped(&mut out, signed.to_string().encode_utf16());
            }
            'u' => {
                let vararg = next_vararg(engine)?;
                let unsigned = u64::from(u32::try_from(vararg & u64::from(u32::MAX)).unwrap_or(0));
                push_capped(&mut out, unsigned.to_string().encode_utf16());
            }
            'x' | 'X' => {
                let vararg = next_vararg(engine)?;
                let hex = u64::from(u32::try_from(vararg & u64::from(u32::MAX)).unwrap_or(0));
                let hex_text = if spec == 'X' {
                    format!("{hex:X}")
                } else {
                    format!("{hex:x}")
                };
                push_capped(&mut out, hex_text.encode_utf16());
            }
            _ => {
                // Unknown conversion: emit as literals (legacy CRT fallback).
                push_capped(&mut out, "%".encode_utf16());
                push_char_capped(&mut out, spec);
            }
        }
    }

    let mut written = out;
    written.push(0);
    if wide {
        crate::guest_string::write_utf16_units(engine, out_va, &written)
            .with_context(|| format!("failed to write {api} result"))?;
    } else {
        // The A variant writes the same code units as CP1252 bytes, with `?`
        // for anything unmappable — the Windows ACP writer's rule.
        let bytes: Vec<u8> = written
            .iter()
            .map(|unit| u8::try_from(*unit).unwrap_or(b'?'))
            .collect();
        engine
            .mem_write(out_va, &bytes)
            .with_context(|| format!("failed to write {api} result"))?;
    }
    let count = u64::try_from(written.len().saturating_sub(1)).unwrap_or(0);
    ctx.finish(count)
}

/// Append `units` to `out`, stopping at [`WSPRINTF_OUTPUT_MAX`].
fn push_capped(out: &mut Vec<u16>, units: impl Iterator<Item = u16>) {
    for unit in units {
        if out.len() >= WSPRINTF_OUTPUT_MAX {
            break;
        }
        out.push(unit);
    }
}

/// Append one character's UTF-16 units to `out`, stopping at the cap.
///
/// `char::encode_utf16` writes into a caller buffer and returns `&mut [u16]`
/// (it is not an iterator like `str::encode_utf16`), so a two-unit scratch
/// covers BMP and astral characters alike.
fn push_char_capped(out: &mut Vec<u16>, c: char) {
    let mut scratch = [0_u16; 2];
    for unit in c.encode_utf16(&mut scratch).iter().copied() {
        if out.len() >= WSPRINTF_OUTPUT_MAX {
            break;
        }
        out.push(unit);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        handle_char_lower_a, handle_char_lower_w, handle_char_upper_buff_w, handle_char_upper_w,
        handle_wsprintf_a,
    };
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiHandlerResult};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    /// Guest scratch buffers, inside the mapped test pages — and above
    /// `0x1_0000`, because that is where `CharUpperW`/`CharLower*` stop
    /// treating the argument as a single character and start treating it as a
    /// pointer (the Win32 `HIWORD(lpsz) == 0` rule under test here).
    const TEXT_BUF: u64 = 0x10_0800;
    const OUT_BUF: u64 = 0x10_0900;
    const FMT_BUF: u64 = 0x10_0A00;
    const ARG_STR: u64 = 0x10_0B00;

    type Handler = fn(&mut HandlerContext<'_>) -> anyhow::Result<WinApiHandlerResult>;

    /// Seed the register arguments, the two stack vararg slots and `rsp`, then
    /// run `handler` and return its value. `engine` carries whatever guest text
    /// the test wrote first.
    fn call(engine: &mut IcedCpu, args: [u64; 4], stack: [u64; 2], handler: Handler) -> u64 {
        let mut state = test_state_with_bump_heap();
        engine.write_rcx(args[0]).expect("rcx");
        engine.write_rdx(args[1]).expect("rdx");
        engine.write_r8(args[2]).expect("r8");
        engine.write_r9(args[3]).expect("r9");
        engine.write_rsp(STACK_TOP).expect("rsp");
        for (index, value) in stack.iter().enumerate() {
            let slot = STACK_TOP + 0x28 + 8 * u64::try_from(index).expect("stack slot index");
            engine
                .mem_write(slot, &value.to_le_bytes())
                .expect("write stack argument");
        }
        handler(&mut HandlerContext::new(
            engine,
            test_environment(),
            &mut state,
        ))
        .expect("handler should succeed")
        .return_value
    }

    /// Write a NUL-terminated UTF-16LE guest string at `address`.
    fn write_utf16(engine: &mut IcedCpu, address: u64, text: &str) {
        let mut bytes: Vec<u8> = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        engine.mem_write(address, &bytes).expect("write UTF-16");
    }

    /// Write a NUL-terminated ANSI guest string at `address`.
    fn write_ansi(engine: &mut IcedCpu, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        engine.mem_write(address, &bytes).expect("write ANSI");
    }

    fn read_utf16(engine: &mut IcedCpu, address: u64, units: usize) -> String {
        crate::guest_string::read_utf16_lossy(engine, address, units).expect("read UTF-16")
    }

    fn read_ansi(engine: &mut IcedCpu, address: u64, bytes: usize) -> String {
        crate::guest_string::read_ansi_lossy(engine, address, bytes).expect("read ANSI")
    }

    #[test]
    fn char_lower_w_maps_a_single_code_unit() {
        let upper_a = u64::from(u16::from(b'A'));
        let mut engine = test_engine();
        let value = call(&mut engine, [upper_a, 0, 0, 0], [0, 0], handle_char_lower_w);
        assert_eq!(
            value,
            u64::from(u16::from(b'a')),
            "HIWORD == 0 means the value IS the character"
        );
    }

    #[test]
    fn char_lower_w_leaves_non_letters_and_zero_alone() {
        let digit = u64::from(u16::from(b'7'));
        let mut engine = test_engine();
        assert_eq!(
            call(&mut engine, [digit, 0, 0, 0], [0, 0], handle_char_lower_w),
            digit,
            "a digit has no lower case"
        );
        let mut engine = test_engine();
        assert_eq!(
            call(&mut engine, [0, 0, 0, 0], [0, 0], handle_char_lower_w),
            0,
            "CharLower(NULL) is NULL"
        );
    }

    #[test]
    fn char_lower_w_lowercases_a_string_in_place() {
        let mut engine = test_engine();
        write_utf16(&mut engine, TEXT_BUF, "AbC!");
        let value = call(
            &mut engine,
            [TEXT_BUF, 0, 0, 0],
            [0, 0],
            handle_char_lower_w,
        );
        assert_eq!(value, TEXT_BUF, "the string form returns lpsz");
        assert_eq!(read_utf16(&mut engine, TEXT_BUF, 8), "abc!");
    }

    #[test]
    fn char_lower_a_maps_a_single_byte_and_a_string() {
        let mut engine = test_engine();
        assert_eq!(
            call(
                &mut engine,
                [u64::from(b'A'), 0, 0, 0],
                [0, 0],
                handle_char_lower_a
            ),
            u64::from(b'a'),
            "the A variant's single character is one byte"
        );

        let mut engine = test_engine();
        write_ansi(&mut engine, TEXT_BUF, "AbC!");
        let value = call(
            &mut engine,
            [TEXT_BUF, 0, 0, 0],
            [0, 0],
            handle_char_lower_a,
        );
        assert_eq!(value, TEXT_BUF);
        assert_eq!(read_ansi(&mut engine, TEXT_BUF, 8), "abc!");
    }

    /// `CharUpperW` shares `char_case` with the lower handlers, so both of its
    /// argument forms are pinned here.
    #[test]
    fn char_upper_w_keeps_both_argument_forms() {
        let mut engine = test_engine();
        assert_eq!(
            call(
                &mut engine,
                [u64::from(u16::from(b'a')), 0, 0, 0],
                [0, 0],
                handle_char_upper_w
            ),
            u64::from(u16::from(b'A'))
        );

        let mut engine = test_engine();
        write_utf16(&mut engine, TEXT_BUF, "aBc!");
        let value = call(
            &mut engine,
            [TEXT_BUF, 0, 0, 0],
            [0, 0],
            handle_char_upper_w,
        );
        assert_eq!(value, TEXT_BUF);
        assert_eq!(read_utf16(&mut engine, TEXT_BUF, 8), "ABC!");
    }

    #[test]
    fn char_upper_buff_w_converts_exactly_the_requested_units() {
        let mut engine = test_engine();
        write_utf16(&mut engine, TEXT_BUF, "abcde");
        let value = call(
            &mut engine,
            [TEXT_BUF, 3, 0, 0],
            [0, 0],
            handle_char_upper_buff_w,
        );
        assert_eq!(value, 3, "the return is cchLength converted");
        assert_eq!(
            read_utf16(&mut engine, TEXT_BUF, 8),
            "ABCde",
            "units past cchLength stay untouched"
        );
    }

    #[test]
    fn char_upper_buff_w_answers_zero_for_an_empty_count() {
        let mut engine = test_engine();
        write_utf16(&mut engine, TEXT_BUF, "abc");
        let value = call(
            &mut engine,
            [TEXT_BUF, 0, 0, 0],
            [0, 0],
            handle_char_upper_buff_w,
        );
        assert_eq!(value, 0);
        assert_eq!(read_utf16(&mut engine, TEXT_BUF, 8), "abc");
    }

    #[test]
    fn wsprintf_a_formats_the_supported_conversions() {
        let mut engine = test_engine();
        write_ansi(&mut engine, FMT_BUF, "x=%d %s %c %p%%");
        write_ansi(&mut engine, ARG_STR, "hi");
        let value = call(
            &mut engine,
            [OUT_BUF, FMT_BUF, 42, ARG_STR],
            [u64::from(b'Z'), 0x1234_ABCD],
            handle_wsprintf_a,
        );
        assert_eq!(read_ansi(&mut engine, OUT_BUF, 64), "x=42 hi Z 1234ABCD%");
        assert_eq!(value, 19, "the return excludes the terminating NUL");
    }

    #[test]
    fn wsprintf_a_prints_a_negative_decimal() {
        let mut engine = test_engine();
        write_ansi(&mut engine, FMT_BUF, "%d|%u|%x|%X");
        let minus_one = (-1_i64).to_ne_bytes();
        let value = call(
            &mut engine,
            [
                OUT_BUF,
                FMT_BUF,
                u64::from_le_bytes(minus_one),
                u64::from_le_bytes(minus_one),
            ],
            [0x7FFF_FFFF, 0x7FFF_FFFF],
            handle_wsprintf_a,
        );
        assert_eq!(
            read_ansi(&mut engine, OUT_BUF, 64),
            "-1|4294967295|7fffffff|7FFFFFFF"
        );
        assert_eq!(
            value,
            u64::try_from("-1|4294967295|7fffffff|7FFFFFFF".len()).unwrap_or(0)
        );
    }
}
