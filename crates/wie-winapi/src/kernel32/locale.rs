//! Locale-name queries. WIE reports one fixed user locale.

use anyhow::{Context, Result};

use super::{ERROR_INVALID_PARAMETER, low_u32};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const USER_LOCALE_NAME: &str = "en-US";
/// LCID of [`USER_LOCALE_NAME`].
const USER_LCID: u64 = 0x0409;
const LOCALE_NAME_MAX: usize = 85;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_INVALID_FLAGS: u32 = 1004;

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
    let name_va = ctx.engine.read_rcx()?;
    let lcid = lcid_of_name(ctx.engine, name_va)?;
    ctx.finish(lcid)
}

/// `BOOL IsValidLocaleName(LPCWSTR lpLocaleName)`.
pub fn handle_is_valid_locale_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let valid = lcid_of_name(ctx.engine, name_va)? != 0;
    ctx.finish(u64::from(valid))
}

/// The LCID of the locale name at `name_va`, 0 for one WIE does not know.
pub(crate) fn lcid_of_name(engine: &mut dyn wie_cpu::CpuEngine, name_va: u64) -> Result<u64> {
    /// `LOCALE_INVARIANT` (winnls.h).
    const INVARIANT_LCID: u64 = 0x007f;
    if name_va == 0 {
        return Ok(USER_LCID);
    }
    let name = crate::guest_string::read_utf16_lossy(engine, name_va, LOCALE_NAME_MAX)?;
    Ok(if name.is_empty() {
        INVARIANT_LCID
    } else if name.eq_ignore_ascii_case(USER_LOCALE_NAME) {
        USER_LCID
    } else {
        0
    })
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

/// `ConvertDefaultLocale(Locale)`: a default or a neutral locale as the real one
/// it stands for, and any other as it is.
pub fn handle_convert_default_locale(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let locale = ctx.engine.read_rcx()? & 0xFFFF_FFFF;
    ctx.finish(match locale {
        // LOCALE_NEUTRAL, LOCALE_USER_DEFAULT, LOCALE_SYSTEM_DEFAULT.
        0 | 0x400 | 0x800 => USER_LCID,
        neutral @ 1..=0x3FF => neutral | 0x400,
        real => real,
    })
}

/// `SetThreadLocale(Locale)`: accepted, and without effect like the other
/// locales a program may ask for.
pub fn handle_set_thread_locale(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `SetThreadPreferredUILanguages(dwFlags, pwszLanguagesBuffer,
/// pulNumLanguages)`: accepted, and without effect, for WIE has one UI language.
pub fn handle_set_thread_preferred_ui_languages(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = ctx.engine.read_r8()?;
    if count_va != 0 {
        crate::guest_memory::write_u32(&mut *ctx.engine, count_va, 1)?;
    }
    ctx.finish(1)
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

/// Answer with a number in place of its text.
const LOCALE_RETURN_NUMBER: u32 = 0x2000_0000;

/// One `LOCALE_*` value (winnls.h) of the user locale, without the flags.
///
/// A number is the same answer read as decimal, except for `LOCALE_ILANGUAGE`.
fn locale_text(lc_type: u32) -> &'static str {
    const DAYS: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    // A run of names, one value after the other, cut to `letters` when short.
    let name = |names: &[&'static str], first: u32, letters: usize| {
        usize::try_from(lc_type.wrapping_sub(first))
            .ok()
            .and_then(|at| names.get(at))
            .and_then(|name| name.get(..letters.min(name.len())))
            .unwrap_or("")
    };
    match lc_type {
        0x0001 => "0409",                                      // LOCALE_ILANGUAGE
        0x0002 | 0x0072 | 0x0073 => "English (United States)", // LOCALE_S…DISPLAYNAME
        0x0003 => "ENU",                                       // LOCALE_SABBREVLANGNAME
        0x0004 | 0x006F | 0x1001 => "English",                 // LOCALE_S…LANGUAGENAME
        0x0005 | 0x000A => "1", // LOCALE_IDIALINGCODE, IDEFAULTCOUNTRY
        0x0006 | 0x0008 | 0x1002 => "United States", // LOCALE_S…COUNTRYNAME
        0x0007 | 0x0068 => "USA", // LOCALE_SABBREVCTRYNAME, SISO3166CTRYNAME2
        0x0009 => "0409",       // LOCALE_IDEFAULTLANGUAGE
        0x000B => "437",        // LOCALE_IDEFAULTCODEPAGE
        0x000C => ",",          // LOCALE_SLIST
        0x000D => "1",          // LOCALE_IMEASURE: US
        0x000E | 0x0016 => ".", // LOCALE_SDECIMAL, SMONDECIMALSEP
        0x000F | 0x0017 => ",", // LOCALE_STHOUSAND, SMONTHOUSANDSEP
        0x0010 | 0x0018 => "3;0", // LOCALE_SGROUPING, SMONGROUPING
        0x0011 | 0x0019 | 0x001A => "2", // LOCALE_I…DIGITS
        0x0012 => "1",          // LOCALE_ILZERO
        // LOCALE_SNATIVEDIGITS: Blink takes its ten characters unchecked.
        0x0013 => "0123456789",
        0x0014 => "$",                                        // LOCALE_SCURRENCY
        0x0015 => "USD",                                      // LOCALE_SINTLSYMBOL
        0x001B | 0x001C => "0",                               // LOCALE_ICURRENCY, INEGCURR
        0x001D => "/",                                        // LOCALE_SDATE
        0x001E => ":",                                        // LOCALE_STIME
        0x001F => "M/d/yyyy",                                 // LOCALE_SSHORTDATE
        0x0020 => "dddd, MMMM d, yyyy",                       // LOCALE_SLONGDATE
        0x0021..=0x0023 => "0", // LOCALE_IDATE, ILDATE, ITIME: 12-hour
        0x0024 => "1",          // LOCALE_ICENTURY
        0x0025..=0x0027 => "0", // LOCALE_ITLZERO, IDAYLZERO, IMONLZERO
        0x0028 => "AM",         // LOCALE_S1159
        0x0029 => "PM",         // LOCALE_S2359
        0x002A..=0x0030 => name(&DAYS, 0x002A, usize::MAX), // LOCALE_SDAYNAME1…
        0x0031..=0x0037 => name(&DAYS, 0x0031, 3), // LOCALE_SABBREVDAYNAME1…
        0x0038..=0x0043 => name(&MONTHS, 0x0038, usize::MAX), // LOCALE_SMONTHNAME1…
        0x0044..=0x004F => name(&MONTHS, 0x0044, 3), // LOCALE_SABBREVMONTHNAME1…
        0x0051 => "-",          // LOCALE_SNEGATIVESIGN
        0x0059 => "en",         // LOCALE_SISO639LANGNAME
        0x005A => "US",         // LOCALE_SISO3166CTRYNAME
        0x005B => "244",        // LOCALE_IGEOID
        0x005D => "h:mm:ss",    // LOCALE_SDURATION
        0x0060..=0x0066 => name(&DAYS, 0x0060, 2), // LOCALE_SSHORTESTDAYNAME1…
        0x0067 => "eng",        // LOCALE_SISO639LANGNAME2
        0x0069 => "NaN",        // LOCALE_SNAN
        0x006A => "\u{221E}",   // LOCALE_SPOSINFINITY
        0x006B => "-\u{221E}",  // LOCALE_SNEGINFINITY
        0x006C => "Latn;",      // LOCALE_SSCRIPTS
        0x006E | 0x007B => USER_LOCALE_NAME, // LOCALE_SCONSOLEFALLBACKNAME, SSORTLOCALE
        0x0074 | 0x0075 => "1", // LOCALE_INEGATIVEPERCENT, IPOSITIVEPERCENT
        0x0076 => "%",          // LOCALE_SPERCENT
        0x0077 => "\u{2030}",   // LOCALE_SPERMILLE
        0x0078 => "MMMM d",     // LOCALE_SMONTHDAY
        0x0079 => "h:mm tt",    // LOCALE_SSHORTTIME
        0x007A => "ENG ",       // LOCALE_SOPENTYPELANGUAGETAG
        0x007C => "dddd, MMMM d", // LOCALE_SRELATIVELONGDATE
        0x007E => "a",          // LOCALE_SSHORTESTAM
        0x007F => "p",          // LOCALE_SSHORTESTPM
        0x1003 => "h:mm:ss tt", // LOCALE_STIMEFORMAT
        0x1004 => "1252",       // LOCALE_IDEFAULTANSICODEPAGE
        0x1006 => "MMMM yyyy",  // LOCALE_SYEARMONTH
        0x1007 | 0x1008 => "US Dollar", // LOCALE_S…CURRNAME
        0x1009 | 0x100A => "1", // LOCALE_ICALENDARTYPE, IPAPERSIZE: letter
        0x100C => "6",          // LOCALE_IFIRSTDAYOFWEEK: Sunday
        0x1010 => "1",          // LOCALE_INEGNUMBER
        0x1011 => "10000",      // LOCALE_IDEFAULTMACCODEPAGE
        0x1012 => "37",         // LOCALE_IDEFAULTEBCDICCODEPAGE
        0x1013 => "Default",    // LOCALE_SSORTNAME
        0x1014 => "1",          // LOCALE_IDIGITSUBSTITUTION: none
        _ => "",
    }
}

/// `GetLocaleInfoEx(lpLocaleName, LCType, lpLCData, cchData)`.
///
/// As on Windows, any well-formed name is a locale. WIE knows one: another is
/// named and placed right (`fr-FR` below `fr` below the invariant one), and has
/// `en-US` values.
pub fn handle_get_locale_info_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let name = if name_va == 0 {
        USER_LOCALE_NAME.to_owned()
    } else {
        crate::guest_string::read_utf16_lossy(ctx.engine, name_va, LOCALE_NAME_MAX)?
    };
    let Some(name) = well_formed_locale_name(&name) else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };
    finish_locale_info(ctx, &name)
}

/// `GetLocaleInfoW`: [`handle_get_locale_info_ex`] with an LCID for the name.
pub fn handle_get_locale_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_locale_info(ctx, USER_LOCALE_NAME)
}

fn finish_locale_info(ctx: &mut HandlerContext<'_>, name: &str) -> Result<WinApiHandlerResult> {
    const LOCALE_ILANGUAGE: u32 = 0x0001;
    const LOCALE_SNAME: u32 = 0x005C;
    const LOCALE_SPARENT: u32 = 0x006D;
    const LOCALE_INEUTRAL: u32 = 0x0071;
    let requested = low_u32(ctx.engine.read_rdx()?, "GetLocaleInfo LCType")?;
    let lc_type = requested & 0xFFFF;
    let parent = name.rsplit_once('-').map(|(parent, _)| parent);
    let text = match lc_type {
        LOCALE_SNAME => name,
        LOCALE_SPARENT => parent.unwrap_or(""),
        LOCALE_INEUTRAL if parent.is_some() => "0",
        LOCALE_INEUTRAL => "1",
        _ => locale_text(lc_type),
    };
    let units = if requested & LOCALE_RETURN_NUMBER == 0 {
        text.encode_utf16().chain([0]).collect()
    } else {
        let radix = if lc_type == LOCALE_ILANGUAGE { 16 } else { 10 };
        number_units(u32::from_str_radix(text, radix).unwrap_or(0))
    };
    let out_va = ctx.engine.read_r8()?;
    let capacity = low_u32(ctx.engine.read_r9()?, "GetLocaleInfo cchData")?;
    finish_units(ctx, &units, out_va, capacity)
}

/// How a number is written: `NUMBERFMTW`, or the user locale's.
struct NumberFormat {
    digits: usize,
    leading_zero: bool,
    /// `3` for `1,234,567`, `32` for `12,34,567`, `30` to group once.
    grouping: u32,
    decimal: String,
    thousands: String,
    negative_order: u32,
}

/// `GetNumberFormatW(Locale, dwFlags, lpValue, lpFormat, lpNumberStr,
/// cchNumber)`, and `GetNumberFormatEx` with a name for the locale.
pub fn handle_get_number_format(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const MAX_DIGITS: usize = 256;
    let value_va = ctx.engine.read_r8()?;
    let format_va = ctx.engine.read_r9()?;
    let out_va = arg(ctx.engine, 4)?;
    let capacity = low_u32(arg(ctx.engine, 5)?, "GetNumberFormat cchNumber")?;
    let value = crate::guest_string::read_utf16_lossy(ctx.engine, value_va, MAX_DIGITS)?;
    let format = if format_va == 0 {
        NumberFormat {
            digits: 2,
            leading_zero: true,
            grouping: 3,
            decimal: locale_text(0x000E).to_owned(),
            thousands: locale_text(0x000F).to_owned(),
            negative_order: 1,
        }
    } else {
        let mut text = |offset: u64| {
            let va = crate::guest_memory::read_u64(ctx.engine, format_va + offset)?;
            crate::guest_string::read_utf16_lossy(ctx.engine, va, MAX_DIGITS)
        };
        let (decimal, thousands) = (text(16)?, text(24)?);
        let mut number = |offset: u64| super::read_u32(ctx.engine, format_va + offset);
        NumberFormat {
            digits: usize::try_from(number(0)?)?,
            leading_zero: number(4)? != 0,
            grouping: number(8)?,
            decimal,
            thousands,
            negative_order: number(32)?,
        }
    };
    let Some(text) = format_number(&value, &format).filter(|_| format.digits <= 9) else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    finish_units(ctx, &units, out_va, capacity)
}

/// `value` (`-1234.5`) in `format`, or `None` when it is not a number.
fn format_number(value: &str, format: &NumberFormat) -> Option<String> {
    let (negative, digits) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let numeric = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if digits.is_empty() || !numeric(whole) || !numeric(fraction) {
        return None;
    }
    // Every digit that stays, as one number, rounded on the first that goes.
    let whole = whole.trim_start_matches('0');
    let kept: String = fraction
        .chars()
        .chain(std::iter::repeat('0'))
        .take(format.digits)
        .collect();
    let mut number: Vec<u8> = [b"0", whole.as_bytes(), kept.as_bytes()].concat();
    if fraction
        .as_bytes()
        .get(format.digits)
        .is_some_and(|digit| *digit >= b'5')
    {
        for digit in number.iter_mut().rev() {
            if *digit != b'9' {
                *digit += 1;
                break;
            }
            *digit = b'0';
        }
    }
    let negative = negative && number.iter().any(|digit| *digit != b'0');
    let number = String::from_utf8(number).ok()?;
    let (whole, fraction) = number.split_at(number.len() - format.digits);
    let mut whole = whole.trim_start_matches('0').to_owned();
    if whole.is_empty() && (format.leading_zero || format.digits == 0) {
        whole.push('0');
    }

    // Group sizes from the right; the last repeats, unless a zero follows it.
    let sizes: Vec<usize> = format
        .grouping
        .to_string()
        .bytes()
        .map(|digit| usize::from(digit - b'0'))
        .collect();
    let mut groups: Vec<&str> = Vec::new();
    let mut rest = whole.as_str();
    let mut at = 0;
    while let Some(&size) = sizes
        .get(at.min(sizes.len() - 1))
        .filter(|size| **size != 0)
    {
        let Some((left, group)) = rest
            .len()
            .checked_sub(size)
            .filter(|left| *left != 0)
            .map(|left| rest.split_at(left))
        else {
            break;
        };
        groups.push(group);
        rest = left;
        at += 1;
    }
    groups.push(rest);
    groups.reverse();
    let mut text = groups.join(&format.thousands);
    if format.digits != 0 {
        text = text + &format.decimal + fraction;
    }
    Some(match (negative, format.negative_order) {
        (false, _) => text,
        (true, 0) => format!("({text})"),
        (true, 1) => format!("-{text}"),
        (true, 2) => format!("- {text}"),
        (true, 3) => format!("{text}-"),
        (true, 4) => format!("{text} -"),
        _ => return None,
    })
}

/// A number as the two WCHARs `LOCALE_RETURN_NUMBER` writes it as.
fn number_units(number: u32) -> Vec<u16> {
    vec![(number & 0xFFFF) as u16, (number >> 16) as u16]
}

/// Write `units` for a call that takes a WCHAR capacity, zero to ask for the
/// length, and returns the length.
fn finish_units(
    ctx: &mut HandlerContext<'_>,
    units: &[u16],
    out_va: u64,
    capacity: u32,
) -> Result<WinApiHandlerResult> {
    let needed = u64::try_from(units.len()).context("locale value length")?;
    if out_va == 0 || capacity == 0 {
        return ctx.finish(needed);
    }
    if u64::from(capacity) < needed {
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    ctx.engine
        .mem_write(out_va, &crate::guest_string::utf16_units_to_le(units))
        .context("failed to write a locale value")?;
    ctx.finish(needed)
}

/// `name` in its usual case (`en-US`, `zh-Hans-CN`), or `None` when no locale
/// can be called that.
fn well_formed_locale_name(name: &str) -> Option<String> {
    let mut parts = Vec::new();
    for (at, part) in name.split('-').enumerate() {
        let is_word =
            (2..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric());
        if !is_word && !name.is_empty() {
            return None;
        }
        parts.push(match part.len() {
            _ if at == 0 => part.to_ascii_lowercase(),
            2 => part.to_ascii_uppercase(),
            4 => {
                let (first, rest) = part.split_at(1);
                first.to_ascii_uppercase() + &rest.to_ascii_lowercase()
            }
            _ => part.to_owned(),
        });
    }
    Some(parts.join("-"))
}

/// `ResolveLocaleName(lpNameToResolve, lpLocaleName, cchLocaleName)`.
pub fn handle_resolve_locale_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let out_va = ctx.engine.read_rdx()?;
    let capacity = low_u32(ctx.engine.read_r8()?, "ResolveLocaleName cch")?;
    let name = if name_va == 0 {
        String::new()
    } else {
        crate::guest_string::read_utf16_lossy(ctx.engine, name_va, LOCALE_NAME_MAX)?
    };
    // A language alone resolves to a place that speaks it; `en` to the user's.
    let resolved = match well_formed_locale_name(&name) {
        Some(name) if name == "en" => USER_LOCALE_NAME.to_owned(),
        Some(name) => name,
        None => String::new(),
    };
    let units: Vec<u16> = resolved.encode_utf16().chain([0]).collect();
    finish_units(ctx, &units, out_va, capacity)
}

/// `GetCalendarInfoEx(lpLocaleName, Calendar, lpReserved, CalType, lpCalData,
/// cchData, lpValue)`: the Gregorian calendar, whose names and formats are the
/// locale's own.
pub fn handle_get_calendar_info_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let cal_type = low_u32(ctx.engine.read_r9()?, "GetCalendarInfoEx CalType")?;
    let data_va = arg(ctx.engine, 4)?;
    let capacity = low_u32(arg(ctx.engine, 5)?, "GetCalendarInfoEx cchData")?;
    let value_va = arg(ctx.engine, 6)?;
    let text = calendar_text(cal_type & 0xFFFF);
    if cal_type & LOCALE_RETURN_NUMBER != 0 {
        let Ok(number) = text.parse::<u32>() else {
            ctx.last_error().set_process_last_error(ERROR_INVALID_FLAGS);
            return ctx.finish(0);
        };
        if value_va != 0 {
            crate::guest_memory::write_u32(ctx.engine, value_va, number)?;
        }
        return ctx.finish(2);
    }
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    finish_units(ctx, &units, data_va, capacity)
}

/// One `CAL_*` value (winnls.h) of the Gregorian calendar.
fn calendar_text(cal_type: u32) -> &'static str {
    // Runs of names that both number spaces have in the same order.
    let same = |first: u32, locale_first: u32| {
        locale_text(cal_type.wrapping_sub(first).wrapping_add(locale_first))
    };
    match cal_type {
        0x01 => "1",                       // CAL_ICALINTVALUE
        0x02 => "Gregorian Calendar",      // CAL_SCALNAME
        0x04 | 0x3B => "A.D.",             // CAL_SERASTRING, SENGLISHERANAME
        0x39 | 0x3C => "AD",               // CAL_S…ABBREVERASTRING
        0x05 => locale_text(0x001F),       // CAL_SSHORTDATE
        0x06 => locale_text(0x0020),       // CAL_SLONGDATE
        0x07..=0x0D => same(0x07, 0x002A), // CAL_SDAYNAME1…
        0x0E..=0x14 => same(0x0E, 0x0031), // CAL_SABBREVDAYNAME1…
        0x15..=0x20 => same(0x15, 0x0038), // CAL_SMONTHNAME1…
        0x22..=0x2D => same(0x22, 0x0044), // CAL_SABBREVMONTHNAME1…
        0x2F => locale_text(0x1006),       // CAL_SYEARMONTH
        0x30 => "2049",                    // CAL_ITWODIGITYEARMAX
        0x31..=0x37 => same(0x31, 0x0060), // CAL_SSHORTESTDAYNAME1…
        0x38 => locale_text(0x0078),       // CAL_SMONTHDAY
        0x3A => locale_text(0x007C),       // CAL_SRELATIVELONGDATE
        _ => "",
    }
}

/// `EnumCalendarInfoExEx`, `EnumCalendarInfoW`, `EnumTimeFormatsEx`: nothing to
/// enumerate.
///
/// shortcut: the callback is never called; .NET then uses its invariant formats.
/// Call it per format when a guest shows the wrong ones.
pub fn handle_enumerate_no_formats(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.last_error().set_process_last_error(ERROR_INVALID_FLAGS);
    ctx.finish(0)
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

    #[test]
    fn numbers_are_grouped_rounded_and_signed() {
        let format = |digits, grouping, negative_order| NumberFormat {
            digits,
            leading_zero: true,
            grouping,
            decimal: ".".to_owned(),
            thousands: ",".to_owned(),
            negative_order,
        };
        let written = |value, format| format_number(value, &format);
        for (value, expected) in [
            ("1234567.891", "1,234,567.89"),
            ("999.995", "1,000.00"),
            ("-0.001", "0.00"),
            (".5", "0.50"),
            ("-123", "-123.00"),
        ] {
            assert_eq!(written(value, format(2, 3, 1)).as_deref(), Some(expected));
        }
        assert_eq!(
            written("12345678", format(0, 32, 1)).as_deref(),
            Some("1,23,45,678")
        );
        assert_eq!(
            written("12345678", format(0, 30, 1)).as_deref(),
            Some("12345,678")
        );
        assert_eq!(written("12345", format(0, 0, 1)).as_deref(), Some("12345"));
        assert_eq!(written("-5", format(0, 3, 0)).as_deref(), Some("(5)"));
        assert_eq!(written("12a", format(0, 3, 1)), None);
        assert_eq!(written("", format(0, 3, 1)), None);
    }
}
