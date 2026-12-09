//! Locale-name queries. WIE reports one fixed user locale.

use anyhow::{Context, Result};

use crate::{HandlerContext, WinApiHandlerResult};

const USER_LOCALE_NAME: &str = "en-US";
/// LCID of [`USER_LOCALE_NAME`].
const USER_LCID: u64 = 0x0409;
const LOCALE_NAME_MAX: usize = 85;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// `GetUserDefaultLocaleName(lpLocaleName, cchLocaleName)`: returns the length
/// written including the NUL, or 0 when the buffer cannot hold it.
pub fn handle_get_user_default_locale_name(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out_va = ctx.engine.read_rcx()?;
    let capacity = ctx.engine.read_rdx()? & 0xffff_ffff;
    let units: Vec<u16> = USER_LOCALE_NAME.encode_utf16().chain([0]).collect();
    let needed = u64::try_from(units.len()).context("locale name length")?;
    if out_va == 0 || capacity < needed {
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    ctx.engine
        .mem_write(out_va, &crate::guest_string::utf16_units_to_le(&units))
        .context("failed to write GetUserDefaultLocaleName output")?;
    ctx.finish(needed)
}

/// `LocaleNameToLCID(lpName, dwFlags)`: knows the user locale, which NULL also
/// names, and the empty invariant name.
pub fn handle_locale_name_to_lcid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `LOCALE_INVARIANT` (winnls.h).
    const INVARIANT_LCID: u64 = 0x007f;
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        return ctx.finish(USER_LCID);
    }
    let name = crate::guest_string::read_utf16_lossy(ctx.engine, name_va, LOCALE_NAME_MAX)?;
    let lcid = if name.is_empty() {
        INVARIANT_LCID
    } else if name.eq_ignore_ascii_case(USER_LOCALE_NAME) {
        USER_LCID
    } else {
        0
    };
    ctx.finish(lcid)
}

/// `GetUserDefaultLCID` / `GetSystemDefaultLCID` / `GetThreadLocale` and their
/// `…LangID` / `…UILanguage` siblings: the one fixed locale this module
/// reports.
///
/// They are one handler because they are one answer. A LANGID and the LCID of
/// its default sublanguage are numerically equal (`0x0409` is both), so the
/// numeric pairs agree without a lookup table.
///
/// Deliberately not `user32::lang::ui_language`: that value selects *which*
/// resource table a guest loads (`WIE_UI_LANGID` pins it), while these report
/// the locale a program formats dates and numbers with. WIE has one of those,
/// and [`USER_LOCALE_NAME`] names it.
pub fn handle_fixed_locale_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(USER_LCID)
}

/// `GetThreadPreferredUILanguages(dwFlags, pulNumLanguages,
/// pwszLanguagesBuffer, pcchLanguagesBuffer)`
///
/// WIE has one UI language, so the thread's list is the single entry
/// [`USER_LOCALE_NAME`] as a `MULTI_SZ` — that name plus its own terminator and
/// the list's. `*pcchLanguagesBuffer` is WCHARs in on entry and out on success.
///
/// A NULL buffer is the size probe every MUI caller opens with: it answers
/// TRUE with the required size and the language count, so the caller allocates
/// and asks again. A *short* buffer is the error the docs describe — FALSE with
/// `ERROR_INSUFFICIENT_BUFFER` and the required size — because there the caller
/// has already committed to a buffer and needs to know it was too small.
pub fn handle_get_thread_preferred_ui_languages(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine.read_rcx()?;
    let count_va = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let size_va = engine.read_r9()?;

    // "en-US" plus the entry terminator and the list terminator.
    let mut units: Vec<u16> = USER_LOCALE_NAME.encode_utf16().collect();
    units.push(0);
    units.push(0);
    let needed = u64::try_from(units.len()).context("preferred UI language length")?;

    let capacity = if size_va == 0 {
        0
    } else {
        crate::guest_memory::read_u32(engine, size_va).map(u64::from)?
    };
    // A NULL buffer is the size probe every MUI caller opens with: report the
    // size and succeed, so the caller allocates and asks again.
    if buffer_va == 0 {
        if size_va != 0 {
            crate::guest_memory::write_u32(engine, size_va, u32::try_from(needed).unwrap_or(0))?;
        }
        if count_va != 0 {
            crate::guest_memory::write_u32(engine, count_va, 1)?;
        }
        return ctx.finish(1);
    }
    if capacity < needed {
        if size_va != 0 {
            crate::guest_memory::write_u32(engine, size_va, u32::try_from(needed).unwrap_or(0))?;
        }
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    engine
        .mem_write(buffer_va, &crate::guest_string::utf16_units_to_le(&units))
        .context("failed to write GetThreadPreferredUILanguages buffer")?;
    if count_va != 0 {
        crate::guest_memory::write_u32(engine, count_va, 1)?;
    }
    if size_va != 0 {
        crate::guest_memory::write_u32(engine, size_va, u32::try_from(needed).unwrap_or(0))?;
    }
    ctx.finish(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state};
    use wie_cpu::CpuEngine;

    /// 0x100_0000 + 0x1_0000 - 0x100, with room for the return address.
    const STACK_TOP: u64 = 0x100_FF00;
    const BUFFER: u64 = 0x3000;
    const COUNT: u64 = 0x3100;
    const SIZE: u64 = 0x3200;

    /// The thread's preferred UI languages are the one locale, as a `MULTI_SZ`.
    /// The NULL-buffer probe reports the size and succeeds; a short buffer
    /// reports the size and fails, so the caller knows it was too small.
    #[test]
    fn preferred_ui_languages_is_the_single_locale() {
        let mut engine = test_engine();
        let mut state = test_state();

        let call =
            |engine: &mut wie_cpu::IcedCpu, state: &mut crate::WinApiState, capacity: u32| -> u64 {
                engine
                    .mem_write(SIZE, &capacity.to_le_bytes())
                    .expect("write size");
                engine.write_rcx(0).ok();
                engine.write_rdx(COUNT).ok();
                engine.write_r8(BUFFER).ok();
                engine.write_r9(SIZE).ok();
                engine.write_rsp(STACK_TOP).ok();
                handle_get_thread_preferred_ui_languages(&mut HandlerContext::new(
                    engine,
                    test_environment(),
                    state,
                ))
                .expect("GetThreadPreferredUILanguages")
                .return_value
            };

        // "en-US" (5) + entry NUL + list NUL.
        assert_eq!(
            call(&mut engine, &mut state, 16),
            1,
            "a large enough buffer succeeds"
        );
        let mut units = [0_u8; 14];
        engine.mem_read(BUFFER, &mut units).expect("read buffer");
        let text: Vec<u16> = units
            .chunks(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(
            text,
            vec![
                b'e' as u16,
                b'n' as u16,
                b'-' as u16,
                b'U' as u16,
                b'S' as u16,
                0,
                0
            ]
        );
        let mut count = [0_u8; 4];
        engine.mem_read(COUNT, &mut count).expect("read count");
        assert_eq!(u32::from_le_bytes(count), 1, "one language");

        // The probe: NULL buffer, size still reported, success.
        engine.write_rcx(0).ok();
        engine.write_rdx(COUNT).ok();
        engine.write_r8(0).ok();
        engine.write_r9(SIZE).ok();
        engine.write_rsp(STACK_TOP).ok();
        let probe = handle_get_thread_preferred_ui_languages(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetThreadPreferredUILanguages probe")
        .return_value;
        assert_eq!(probe, 1, "the NULL-buffer probe succeeds");
        let mut size = [0_u8; 4];
        engine.mem_read(SIZE, &mut size).expect("read probe size");
        assert_eq!(u32::from_le_bytes(size), 7, "and reports the required size");

        assert_eq!(call(&mut engine, &mut state, 4), 0, "a short buffer fails");
        assert_eq!(
            state.process.last_error, ERROR_INSUFFICIENT_BUFFER,
            "and says which error it was"
        );
        engine.mem_read(SIZE, &mut size).expect("read size");
        assert_eq!(
            u32::from_le_bytes(size),
            7,
            "the size is WCHARs, terminators included"
        );
    }
}
