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
