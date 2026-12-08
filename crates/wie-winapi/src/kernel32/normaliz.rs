//! The `normaliz.dll` surface, which Wine's PE `kernelbase.dll` forwards here.
//!
//! Two families live in this DLL and both are string-to-string with a
//! `(buffer, length-in-characters)` out-parameter pair:
//!
//! * `NormalizeString` / `IsNormalizedString` — Unicode normalisation
//!   (NFC/NFD/NFKC/NFKD).
//! * `IdnToAscii` / `IdnToUnicode` / `IdnToNameprepUnicode` — IDN conversion
//!   (punycode).
//!
//! Neither transformation is implemented: WIE has no Unicode normalisation
//! tables and no punycode. Both families therefore pass the text through
//! unchanged, which is what a caller sees for input that is already in the
//! requested form — the overwhelmingly common case, since callers normalise
//! strings they got from Windows in the first place. `IdnToAscii` additionally
//! maps anything outside ASCII to `?`, because its contract is an ASCII result.
//!
//! What *is* modelled exactly is the buffer contract, because that is what
//! makes the callers work: the `cwDstLength == 0` size query, the
//! `ERROR_INSUFFICIENT_BUFFER` refusal, and the exclusion of the terminator
//! from the returned length.

use super::{
    Context, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, HandlerContext, Result, read_u16,
};
use crate::user32::low_i32;
use crate::win64_args::arg;
use crate::{WinApiHandlerResult, guest_string};
use wie_cpu::CpuEngine;

/// `NormalizationOther` — `NORM_FORM`'s "no form" value.
const NORMALIZATION_OTHER: i32 = 0;
/// `NormalizationKD` — the highest form `NORM_FORM` defines.
const NORMALIZATION_KD: i32 = 4;

/// Cap on a NUL-terminated source scan (`cwSrcLength < 0`).
const MAX_SOURCE_UNITS: usize = 32_768;

/// Read a wide source string whose length follows the `cch` convention: a
/// negative count means "NUL-terminated", a non-negative one is exact.
fn read_source_units(engine: &mut dyn CpuEngine, source_va: u64, cch: i32) -> Result<Vec<u16>> {
    if source_va == 0 {
        return Ok(Vec::new());
    }
    if cch < 0 {
        let mut units = Vec::new();
        for index in 0..MAX_SOURCE_UNITS {
            let offset = u64::try_from(index).unwrap_or(0).saturating_mul(2);
            let unit = read_u16(engine, source_va.wrapping_add(offset))?;
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        return Ok(units);
    }
    let count = usize::try_from(cch).unwrap_or(0);
    let mut units = Vec::with_capacity(count);
    for index in 0..count {
        let offset = u64::try_from(index).unwrap_or(0).saturating_mul(2);
        units.push(read_u16(engine, source_va.wrapping_add(offset))?);
    }
    Ok(units)
}

/// Write `units` plus a terminator into the caller's buffer, or answer the
/// size query. Returns the character count both Win32 families report: the
/// content length, excluding the terminator.
fn write_units_out(
    engine: &mut dyn CpuEngine,
    destination_va: u64,
    capacity: i32,
    units: &[u16],
) -> Result<(u64, Option<u32>)> {
    let required = units.len().saturating_add(1);
    if capacity == 0 {
        // Size query: the caller wants the buffer length to allocate.
        return Ok((u64::try_from(required).unwrap_or(u64::MAX), None));
    }
    let capacity = usize::try_from(capacity.max(0)).unwrap_or(0);
    if capacity < required {
        return Ok((0, Some(ERROR_INSUFFICIENT_BUFFER)));
    }
    let mut payload = guest_string::utf16_units_to_le(units);
    payload.extend_from_slice(&0_u16.to_le_bytes());
    engine
        .mem_write(destination_va, &payload)
        .context("failed to write the destination string")?;
    Ok((u64::try_from(units.len()).unwrap_or(0), None))
}

/// Handles `NORMALIZ.dll!NormalizeString`.
///
/// `NORM_FORM_NormalizationOther` and any value past `NORMALIZATION_KD` are the
/// documented `ERROR_INVALID_PARAMETER`; `lpStringSource == NULL` is treated as
/// the empty string, which normalises to the empty string.
pub fn handle_normalize_string(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let form = low_i32(engine.read_rcx()?, "NormalizeString form")?;
    let source_va = engine.read_rdx()?;
    let source_len = low_i32(engine.read_r8()?, "NormalizeString cwSrcLength")?;
    let destination_va = engine.read_r9()?;
    let destination_len = low_i32(arg(engine, 4)?, "NormalizeString cwDstLength")?;

    if !(NORMALIZATION_OTHER..=NORMALIZATION_KD).contains(&form) {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    if destination_len < 0 || (destination_va == 0 && destination_len != 0) {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let units = read_source_units(engine, source_va, source_len)?;
    let (value, error) = write_units_out(engine, destination_va, destination_len, &units)?;
    ctx.last_error().set_process_last_error(error.unwrap_or(0));
    ctx.finish(value)
}

/// Handles `NORMALIZ.dll!IsNormalizedString`.
///
/// Every string is reported as already normalised: [`handle_normalize_string`]
/// is the identity, so "normalised" and "readable" are the same predicate here.
/// An unreadable string still fails, because a caller probes a pointer it does
/// not own.
pub fn handle_is_normalized_string(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let form = low_i32(engine.read_rcx()?, "IsNormalizedString form")?;
    let source_va = engine.read_rdx()?;
    let source_len = low_i32(engine.read_r8()?, "IsNormalizedString cwLength")?;

    if !(NORMALIZATION_OTHER..=NORMALIZATION_KD).contains(&form) || source_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // The read is the probe: a null or unmapped pointer is the invalid case.
    if read_source_units(engine, source_va, source_len).is_err() {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// The three `IdnTo*` entry points differ only in how one character maps, so
/// they share one body parameterised by that mapping.
#[derive(Debug, Clone, Copy)]
enum IdnTransform {
    /// Unicode → ASCII: non-ASCII characters have no ASCII spelling here.
    ToAscii,
    /// ASCII → Unicode: a code-unit widening.
    ToUnicode,
    /// Nameprep: the identity, as with `NormalizeString`.
    Nameprep,
}

impl IdnTransform {
    /// Map one source unit.
    fn apply(self, unit: u16) -> u16 {
        match self {
            // Outside ASCII there is no punycode encoder behind this, and an
            // unmappable character in the result is better than a wrong
            // non-ASCII byte in a buffer the caller declared ASCII.
            Self::ToAscii => {
                if unit < 0x80 {
                    unit
                } else {
                    u16::from(b'?')
                }
            }
            // The ASCII forms are ASCII by contract; anything else is kept as
            // the code unit it already is rather than dropped.
            Self::ToUnicode | Self::Nameprep => unit,
        }
    }
}

/// Shared body of `IdnToAscii` / `IdnToUnicode` / `IdnToNameprepUnicode`.
///
/// All three take `(dwFlags, lpSource, cchSource, lpDestination, cchDestination)`
/// — a wide source and a wide destination — and all three answer the same
/// length convention: the destination character count excluding the
/// terminator, with `ERROR_INSUFFICIENT_BUFFER` when it does not fit.
fn idn_to(
    ctx: &mut HandlerContext<'_>,
    transform: IdnTransform,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine.read_rcx()?;
    let source_va = engine.read_rdx()?;
    let source_len = low_i32(engine.read_r8()?, api)?;
    let destination_va = engine.read_r9()?;
    let destination_len = low_i32(arg(engine, 4)?, api)?;

    if destination_len < 0 || (destination_va == 0 && destination_len != 0) || source_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let units: Vec<u16> = read_source_units(engine, source_va, source_len)?
        .into_iter()
        .map(|unit| transform.apply(unit))
        .collect();
    let (value, error) = write_units_out(engine, destination_va, destination_len, &units)?;
    ctx.last_error().set_process_last_error(error.unwrap_or(0));
    ctx.finish(value)
}

/// Handles `NORMALIZ.dll!IdnToAscii`.
pub fn handle_idn_to_ascii(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    idn_to(ctx, IdnTransform::ToAscii, "IdnToAscii cchUnicodeChar")
}

/// Handles `NORMALIZ.dll!IdnToUnicode`.
pub fn handle_idn_to_unicode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    idn_to(ctx, IdnTransform::ToUnicode, "IdnToUnicode cchASCIIChar")
}

/// Handles `NORMALIZ.dll!IdnToNameprepUnicode`.
pub fn handle_idn_to_nameprep_unicode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    idn_to(
        ctx,
        IdnTransform::Nameprep,
        "IdnToNameprepUnicode cchUnicodeChar",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};

    /// Guest addresses: source, source tail, destination.
    const SOURCE_VA: u64 = 0x3000;
    const DEST_VA: u64 = 0x5000;
    /// Stack pointer at handler entry — `finish` pops the return address, so
    /// every dispatch in a test resets it before reading arguments again.
    const STACK_TOP: u64 = 0x100_FF00;
    /// The 5th Win64 argument (`cwDstLength`) spills to `rsp + 0x28`.
    const STACK_ARG_VA: u64 = 0x100_FF28;

    fn write_wide(engine: &mut dyn CpuEngine, address: u64, text: &str) {
        let mut bytes = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        engine
            .mem_write(address, &bytes)
            .expect("write wide string");
    }

    fn read_units(engine: &mut dyn CpuEngine, address: u64, units: usize) -> Vec<u16> {
        let mut bytes = vec![0_u8; units.saturating_mul(2)];
        engine.mem_read(address, &mut bytes).expect("read units");
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect()
    }

    fn write_regs(engine: &mut dyn CpuEngine, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        engine.write_rcx(rcx).ok();
        engine.write_rdx(rdx).ok();
        engine.write_r8(r8).ok();
        engine.write_r9(r9).ok();
        engine.write_rsp(STACK_TOP).ok();
    }

    fn write_stack_arg(engine: &mut dyn CpuEngine, value: u64) {
        engine
            .mem_write(STACK_ARG_VA, &value.to_le_bytes())
            .expect("write stack argument");
    }

    /// `NormalizationC`, the form every caller of a Windows-supplied string
    /// asks for first.
    const NORMALIZATION_C: u64 = 1;

    #[test]
    fn normalize_string_answers_the_size_query_and_then_copies() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_wide(&mut engine, SOURCE_VA, "Café");

        // Size query: no destination, no length.
        write_regs(&mut engine, NORMALIZATION_C, SOURCE_VA, u64::MAX, 0);
        write_stack_arg(&mut engine, 0);
        let query = handle_normalize_string(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("NormalizeString query");
        assert_eq!(query.return_value, 5, "four units plus the terminator");

        // Copy with room for exactly that.
        write_regs(&mut engine, NORMALIZATION_C, SOURCE_VA, u64::MAX, DEST_VA);
        write_stack_arg(&mut engine, 5);
        let copied = handle_normalize_string(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("NormalizeString copy");
        assert_eq!(copied.return_value, 4);
        assert_eq!(
            read_units(&mut engine, DEST_VA, 5),
            vec![67, 97, 102, 233, 0],
            "the text itself is passed through, terminated"
        );
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn normalize_string_refuses_a_destination_that_cannot_hold_the_text() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_wide(&mut engine, SOURCE_VA, "Café");
        write_regs(&mut engine, NORMALIZATION_C, SOURCE_VA, 4, DEST_VA);
        write_stack_arg(&mut engine, 3);

        let refused = handle_normalize_string(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("NormalizeString");
        assert_eq!(refused.return_value, 0);
        assert_eq!(state.process.last_error, ERROR_INSUFFICIENT_BUFFER);
    }

    #[test]
    fn normalize_string_rejects_an_unknown_form() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_wide(&mut engine, SOURCE_VA, "x");
        write_regs(&mut engine, 9, SOURCE_VA, u64::MAX, 0);
        write_stack_arg(&mut engine, 0);

        let refused = handle_normalize_string(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("NormalizeString");
        assert_eq!(refused.return_value, 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn is_normalized_string_accepts_a_readable_string() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_wide(&mut engine, SOURCE_VA, "already composed");
        write_regs(&mut engine, NORMALIZATION_C, SOURCE_VA, u64::MAX, 0);

        let answer = handle_is_normalized_string(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IsNormalizedString");
        assert_eq!(answer.return_value, 1);
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn idn_to_ascii_maps_non_ascii_units_to_a_placeholder() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_wide(&mut engine, SOURCE_VA, "bücher.de");
        write_regs(&mut engine, 0, SOURCE_VA, u64::MAX, DEST_VA);
        write_stack_arg(&mut engine, 16);

        let converted = handle_idn_to_ascii(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IdnToAscii");
        assert_eq!(converted.return_value, 9, "the source had nine units");
        assert_eq!(
            read_units(&mut engine, DEST_VA, 10),
            vec![
                b'b'.into(),
                b'?'.into(),
                b'c'.into(),
                b'h'.into(),
                b'e'.into(),
                b'r'.into(),
                b'.'.into(),
                b'd'.into(),
                b'e'.into(),
                0
            ]
        );
    }

    #[test]
    fn idn_to_unicode_and_nameprep_pass_text_through() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_wide(&mut engine, SOURCE_VA, "example.com");

        // Size query first: the documented "how much do I need" probe.
        write_regs(&mut engine, 0, SOURCE_VA, u64::MAX, 0);
        write_stack_arg(&mut engine, 0);
        let query = handle_idn_to_unicode(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IdnToUnicode query");
        assert_eq!(query.return_value, 12);

        write_regs(&mut engine, 0, SOURCE_VA, u64::MAX, DEST_VA);
        write_stack_arg(&mut engine, 12);
        let nameprep = handle_idn_to_nameprep_unicode(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IdnToNameprepUnicode");
        assert_eq!(nameprep.return_value, 11);
        assert_eq!(
            read_units(&mut engine, DEST_VA, 11),
            "example.com".encode_utf16().collect::<Vec<u16>>()
        );
    }
}
