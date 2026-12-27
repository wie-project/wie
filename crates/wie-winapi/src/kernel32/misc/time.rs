use super::{
    Context, ERROR_INVALID_PARAMETER, HandlerContext, Result, TIME_ZONE_ID_INVALID,
    TIME_ZONE_ID_UNKNOWN, WinApiHandlerResult, checked_address, write_guest_u16, write_guest_u32,
    write_guest_u64,
};
use crate::guest_memory::read_u16;
use crate::guest_string::{read_utf16_lossy as read_guest_utf16_lossy, write_utf16_c_string};
use crate::win64_args::arg;

/// Handles `KERNEL32.dll!GetLocalTime`.
pub fn handle_get_local_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let system_time_va = engine
        .read_rcx()
        .context("failed to read RCX for GetLocalTime")?;

    if system_time_va != 0 {
        // SYSTEMTIME:
        // WORD wYear;         offset 0
        // WORD wMonth;        offset 2
        // WORD wDayOfWeek;    offset 4
        // WORD wDay;          offset 6
        // WORD wHour;         offset 8
        // WORD wMinute;       offset 10
        // WORD wSecond;       offset 12
        // WORD wMilliseconds; offset 14

        let year_address = checked_address(system_time_va, 0, "wYear");
        let month_address = checked_address(system_time_va, 2, "wMonth");
        let day_of_week_address = checked_address(system_time_va, 4, "wDayOfWeek");
        let day_address = checked_address(system_time_va, 6, "wDay");
        let hour_address = checked_address(system_time_va, 8, "wHour");
        let minute_address = checked_address(system_time_va, 10, "wMinute");
        let second_address = checked_address(system_time_va, 12, "wSecond");
        let milliseconds_address = checked_address(system_time_va, 14, "wMilliseconds");

        // Deterministic fake local time.
        write_guest_u16(engine, year_address, 2026)?;
        write_guest_u16(engine, month_address, 7)?;
        write_guest_u16(engine, day_of_week_address, 4)?;
        write_guest_u16(engine, day_address, 9)?;
        write_guest_u16(engine, hour_address, 12)?;
        write_guest_u16(engine, minute_address, 0)?;
        write_guest_u16(engine, second_address, 0)?;
        write_guest_u16(engine, milliseconds_address, 0)?;
    }

    ctx.finish(0)
}
/// Convert a `FILETIME` (100-ns units since 1601-01-01 UTC) to the eight
/// `WORD` fields of a `SYSTEMTIME` (`wYear`, `wMonth`, `wDayOfWeek`, `wDay`,
/// `wHour`, `wMinute`, `wSecond`, `wMilliseconds`) in UTC.
///
/// Shares the civil-date conversion (Hinnant's `civil_from_days` algorithm)
/// with no other code in this crate. Tested against the fixed-clock
/// [`FIXED_SYSTEM_FILETIME`] constant, which maps to 2024-01-01T00:00:00Z.
///
/// `None` for an instant Windows itself refuses: past 30827-08-31 the civil
/// year no longer fits a `SYSTEMTIME`'s `WORD`, and `FileTimeToSystemTime`
/// reports `ERROR_INVALID_PARAMETER` rather than wrapping. Callers that must
/// return a value anyway (`GetSystemTime` is `void`) saturate on that.
#[must_use]
pub(crate) fn filetime_to_system_time(filetime: u64) -> Option<[u16; 8]> {
    let hundred_ns = u128::from(filetime);
    // A u64 FILETIME is at most 1.8e12 whole seconds, so this never saturates.
    let total_seconds = i64::try_from(hundred_ns / 10_000_000).unwrap_or(i64::MAX);
    let sub_second = hundred_ns % 10_000_000;
    // Whole seconds from the UNIX epoch (1601-01-01 + 11_644_473_600 s). Signed:
    // FILETIMEs before 1970 are ordinary values (the FILETIME epoch itself is
    // 1601-01-01), and an unsigned subtraction here collapsed every one of them
    // onto 1970-01-01. `div_euclid`/`rem_euclid` keep the day split right on
    // both sides of the epoch.
    let unix_seconds = total_seconds - 11_644_473_600;
    let days_since_epoch = unix_seconds.div_euclid(86_400);
    let day_seconds = unix_seconds.rem_euclid(86_400);
    let hour = u16::try_from(day_seconds / 3_600).unwrap_or(0);
    let minute = u16::try_from((day_seconds % 3_600) / 60).unwrap_or(0);
    let second = u16::try_from(day_seconds % 60).unwrap_or(0);
    // 1 ms = 10,000 hundred-ns units; the sub-second part is < 1 s.
    let milliseconds = u16::try_from(sub_second / 10_000).unwrap_or(0);

    // Hinnant's civil_from_days: days since 1970-01-01 → (y, m, d).
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y0 = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u16::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(0);
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let mut year = y0;
    if month <= 2 {
        year += 1;
    }
    // Windows accepts 1601-01-01T00:00:00Z .. 30827-08-31; a `SYSTEMTIME` year
    // is a `WORD`, and `FileTimeToSystemTime` fails beyond that instead of
    // wrapping, so refuse here rather than produce a plausible wrong date.
    if !(1601..=30_827).contains(&year) {
        return None;
    }
    let month = u16::try_from(month).unwrap_or(0);
    let year = u16::try_from(year).unwrap_or(0);
    // 1970-01-01 was a Thursday = wDayOfWeek 4 (Sunday is 0).
    let day_of_week = u16::try_from(days_since_epoch.rem_euclid(7) + 4).unwrap_or(0) % 7;

    Some([
        year,
        month,
        day_of_week,
        day,
        hour,
        minute,
        second,
        milliseconds,
    ])
}

/// Handles `KERNEL32.dll!GetSystemTime` — fill a UTC `SYSTEMTIME`.
///
/// Reads the current wall-clock `FILETIME` from the same clock source as
/// `GetSystemTimeAsFileTime` (so `WIE_FIXED_CLOCK=1` freezes it too) and
/// converts it to the sub-fielded `SYSTEMTIME`. Returns void.
pub fn handle_get_system_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let system_time_va = engine
        .read_rcx()
        .context("failed to read RCX for GetSystemTime")?;

    if system_time_va != 0
        && let Some(fields) =
            filetime_to_system_time(crate::kernel32::clock::system_time_filetime())
    {
        for (i, value) in fields.iter().enumerate() {
            let offset = u64::try_from(i * 2).unwrap_or(0);
            write_guest_u16(
                engine,
                checked_address(system_time_va, offset, "SYSTEMTIME"),
                *value,
            )?;
        }
    }

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!GetTimeZoneInformation`.
pub fn handle_get_time_zone_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let time_zone_info_va = engine
        .read_rcx()
        .context("failed to read RCX for GetTimeZoneInformation")?;

    let success = time_zone_info_va != 0;

    if success {
        fill_time_zone_information(engine, time_zone_info_va)?;
        ctx.last_error().set_process_last_error(0);
    } else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
    }

    let return_value = if success {
        TIME_ZONE_ID_UNKNOWN
    } else {
        TIME_ZONE_ID_INVALID
    };

    ctx.finish(return_value)
}

/// Write a deterministic UTC-like `TIME_ZONE_INFORMATION` at `base`.
///
/// Long, `StandardName`/`DaylightName`, both transition `SYSTEMTIME`s and all
/// three biases are zero: WIE has no host-zone mapping, and a zone with no bias
/// and no daylight rule is the only answer that keeps `LocalTime ==
/// SystemTime`, which is what the rest of the time surface reports.
fn fill_time_zone_information(engine: &mut dyn wie_cpu::CpuEngine, base: u64) -> Result<()> {
    // TIME_ZONE_INFORMATION:
    // LONG       Bias;              offset 0
    // WCHAR      StandardName[32];  offset 4
    // SYSTEMTIME StandardDate;      offset 68
    // LONG       StandardBias;      offset 84
    // WCHAR      DaylightName[32];  offset 88
    // SYSTEMTIME DaylightDate;      offset 152
    // LONG       DaylightBias;      offset 168

    let bias_address = checked_address(base, 0, "Bias");
    let standard_name_address = checked_address(base, 4, "StandardName");
    let standard_date_address = checked_address(base, 68, "StandardDate");
    let standard_bias_address = checked_address(base, 84, "StandardBias");
    let daylight_name_address = checked_address(base, 88, "DaylightName");
    let daylight_date_address = checked_address(base, 152, "DaylightDate");
    let daylight_bias_address = checked_address(base, 168, "DaylightBias");

    let empty_name = [0_u8; 64];
    let empty_system_time = [0_u8; 16];

    write_guest_u32(engine, bias_address, 0)?;
    engine
        .mem_write(standard_name_address, &empty_name)
        .context("failed to write TIME_ZONE_INFORMATION StandardName")?;
    engine
        .mem_write(standard_date_address, &empty_system_time)
        .context("failed to write TIME_ZONE_INFORMATION StandardDate")?;
    write_guest_u32(engine, standard_bias_address, 0)?;
    engine
        .mem_write(daylight_name_address, &empty_name)
        .context("failed to write TIME_ZONE_INFORMATION DaylightName")?;
    engine
        .mem_write(daylight_date_address, &empty_system_time)
        .context("failed to write TIME_ZONE_INFORMATION DaylightDate")?;
    write_guest_u32(engine, daylight_bias_address, 0)?;
    Ok(())
}

/// Handles `KERNEL32.dll!GetDynamicTimeZoneInformation`.
///
/// `DYNAMIC_TIME_ZONE_INFORMATION` is a `TIME_ZONE_INFORMATION` followed by
/// `WCHAR TimeZoneKeyName[128]` (offset 172) and
/// `BOOLEAN DynamicDaylightTimeDisabled` (offset 428), so the same zone answers
/// it. The key name is empty and the flag is FALSE: this zone has no
/// registry-backed identity, and `FALSE` is the reading that says "use the
/// transition dates above" — which are all zero, i.e. no daylight saving.
pub fn handle_get_dynamic_time_zone_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dynamic_va = engine
        .read_rcx()
        .context("failed to read RCX for GetDynamicTimeZoneInformation")?;
    if dynamic_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(TIME_ZONE_ID_INVALID);
    }
    fill_time_zone_information(engine, dynamic_va)?;
    let key_name_address = checked_address(dynamic_va, 172, "TimeZoneKeyName");
    engine
        .mem_write(key_name_address, &[0_u8; 128])
        .context("failed to write DYNAMIC_TIME_ZONE_INFORMATION TimeZoneKeyName")?;
    engine
        .mem_write(
            checked_address(dynamic_va, 428, "DynamicDaylightTimeDisabled"),
            &[0_u8; 1],
        )
        .context("failed to clear DynamicDaylightTimeDisabled")?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(TIME_ZONE_ID_UNKNOWN)
}

// ── GetTimeFormatW / GetDateFormatW ────────────────────────────────────────

/// `DATE_LONGDATE` flag — the long date form (notepad's Edit → Time/Date uses
/// it; the default with no flag is the short date).
const DATE_LONGDATE: u32 = 0x0000_0002;

/// `SYSTEMTIME` fields read by the format engine (offsets in bytes).
#[derive(Debug, Clone, Copy)]
struct TimeParts {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
}

/// English month names (the `MMMM`/`MMM` specifiers of the long date).
const MONTH_NAMES: [&str; 12] = [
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

/// English weekday names (the `dddd`/`ddd` specifiers; Sunday = 0).
const WEEKDAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// Whether the locale's default time format uses a 12-hour clock.
///
/// Windows `LOCALE_ITIME`: en-US and en-CA default to `h:mm:ss tt`; the
/// overwhelming majority of other locales default to 24-hour time. This is a
/// fidelity heuristic — the exact per-locale `TIME_` constants are not
/// carried on the host.
#[must_use]
fn uses_12_hour_clock(locale: u32) -> bool {
    matches!(locale & 0xFFFF, 0x0409 | 0x1009)
}

/// The default time format string for `GetTimeFormat` with a NULL format.
#[must_use]
fn default_time_format(locale: u32) -> &'static str {
    if uses_12_hour_clock(locale) {
        "h:mm:ss tt"
    } else {
        "HH:mm:ss"
    }
}

/// The default date format string for `GetDateFormat` with a NULL format.
#[must_use]
fn default_date_format(flags: u32) -> &'static str {
    if flags & DATE_LONGDATE != 0 {
        "dddd, MMMM d, yyyy"
    } else {
        "M/d/yyyy"
    }
}

/// Handles `KERNEL32.dll!GetTimeFormatW`.
pub fn handle_get_time_format_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_time_date_format(ctx, true, "GetTimeFormatW")
}
/// Handles `KERNEL32.dll!GetDateFormatW`.
pub fn handle_get_date_format_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_time_date_format(ctx, false, "GetDateFormatW")
}

/// Shared `GetTimeFormatW` / `GetDateFormatW` implementation.
///
/// `GetTimeFormatW(locale, flags, lpTime, lpFormat, lpTimeStr, cchTime)` and
/// `GetDateFormatW(locale, flags, lpDate, lpFormat, lpDateStr, cchDate)` share
/// argument order and buffer semantics: returns the written character count
/// (0 on failure), reports the required size when `cch == 0`, and is
/// locale-aware for the NULL-format default.
fn handle_get_time_date_format(
    ctx: &mut HandlerContext<'_>,
    is_time: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let locale_raw = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let flags_raw = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let system_time_va = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;
    let format_va = engine
        .read_r9()
        .with_context(|| format!("failed to read R9 for {api_name}"))?;
    let buffer_va =
        arg(engine, 4).with_context(|| format!("failed to read 5th arg for {api_name}"))?;
    let buffer_len_raw =
        arg(engine, 5).with_context(|| format!("failed to read 6th arg for {api_name}"))?;

    let locale = u32::try_from(locale_raw & u64::from(u32::MAX)).unwrap_or(0);
    let flags = u32::try_from(flags_raw & u64::from(u32::MAX)).unwrap_or(0);

    let return_value = if system_time_va == 0 || buffer_va == 0 {
        0
    } else {
        let parts = read_system_time(engine, system_time_va)?;
        let format = if format_va == 0 {
            if is_time {
                default_time_format(locale).to_owned()
            } else {
                default_date_format(flags).to_owned()
            }
        } else {
            read_guest_utf16_lossy(engine, format_va, 256)?
        };
        let text = if is_time {
            format_time_parts(&parts, &format)
        } else {
            format_date_parts(&parts, &format)
        };
        // Required size includes the NUL terminator (cch == 0 asks for it).
        let required = text.encode_utf16().count().saturating_add(1);
        let buffer_len = usize::try_from(buffer_len_raw).unwrap_or(0);
        if buffer_len == 0 {
            u64::try_from(required).unwrap_or(0)
        } else if buffer_len < required {
            0
        } else {
            let copied = write_utf16_c_string(engine, buffer_va, buffer_len, &text)?;
            u64::try_from(copied).unwrap_or(0)
        }
    };

    ctx.last_error()
        .set_process_last_error(if return_value == 0 {
            ERROR_INVALID_PARAMETER
        } else {
            0
        });

    ctx.finish(return_value)
}

/// Days since 1970-01-01 for a civil date — Hinnant's `days_from_civil`, the
/// exact inverse of the `civil_from_days` step in [`filetime_to_system_time`].
///
/// Integer-only on purpose: jumping through a floating-point Julian day loses
/// the sub-second bound the FILETIME contract guarantees.
#[must_use]
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Days in `month` of `year`, Gregorian.
#[must_use]
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Seconds from 1601-01-01 to 1970-01-01 — the offset between the `FILETIME`
/// epoch and the UNIX one.
const FILETIME_UNIX_EPOCH_SECONDS: i64 = 11_644_473_600;
/// `FILETIME` ticks per second (100-ns units).
const FILETIME_TICKS_PER_SECOND: i64 = 10_000_000;
/// `FILETIME` ticks per millisecond.
const FILETIME_TICKS_PER_MILLISECOND: i64 = 10_000;

/// Convert the eight `WORD` fields of a `SYSTEMTIME` (`wYear`, `wMonth`,
/// `wDayOfWeek`, `wDay`, `wHour`, `wMinute`, `wSecond`, `wMilliseconds`) to a
/// `FILETIME`: 100-ns units since 1601-01-01 UTC.
///
/// `wDayOfWeek` is redundant and ignored, as on Windows — the weekday follows
/// from the date. `None` for a field Windows rejects (a month outside 1–12, a
/// day past the month's length, a time past 23:59:59.999, a year outside the
/// 1601–30827 range a `FILETIME` spans) rather than clamping: the caller
/// reports `ERROR_INVALID_PARAMETER`, which is what `SystemTimeToFileTime`
/// documents.
#[must_use]
pub(crate) fn system_time_to_filetime(fields: [u16; 8]) -> Option<u64> {
    let [
        year,
        month,
        _day_of_week,
        day,
        hour,
        minute,
        second,
        milliseconds,
    ] = fields;
    let (year, month, day) = (i64::from(year), i64::from(month), i64::from(day));
    let (hour, minute, second, milliseconds) = (
        i64::from(hour),
        i64::from(minute),
        i64::from(second),
        i64::from(milliseconds),
    );
    if !(1601..=30_827).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
        || !(0..1000).contains(&milliseconds)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let unix_seconds = days
        .checked_mul(86_400)?
        .checked_add(hour.checked_mul(3_600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)?;
    let ticks = unix_seconds
        .checked_add(FILETIME_UNIX_EPOCH_SECONDS)?
        .checked_mul(FILETIME_TICKS_PER_SECOND)?
        .checked_add(milliseconds.checked_mul(FILETIME_TICKS_PER_MILLISECOND)?)?;
    u64::try_from(ticks).ok()
}

/// Handles `KERNEL32.dll!SystemTimeToFileTime`.
///
/// The inverse of `FileTimeToSystemTime`; round-tripping a `SYSTEMTIME`
/// through both lands on the same instant.
pub fn handle_system_time_to_file_time(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let system_time_va = engine.read_rcx()?;
    let file_time_va = engine.read_rdx()?;

    if system_time_va == 0 || file_time_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // SYSTEMTIME field offsets (winbase.h): eight WORDs, 16 bytes.
    let mut fields = [0_u16; 8];
    for (index, field) in fields.iter_mut().enumerate() {
        let offset = u64::try_from(index).unwrap_or(0).saturating_mul(2);
        *field = read_u16(
            engine,
            checked_address(system_time_va, offset, "SYSTEMTIME"),
        )?;
    }
    let Some(file_time) = system_time_to_filetime(fields) else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };
    write_guest_u64(engine, file_time_va, file_time)?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Read the `SYSTEMTIME` fields the format engine needs.
fn read_system_time(engine: &mut dyn wie_cpu::CpuEngine, system_time_va: u64) -> Result<TimeParts> {
    Ok(TimeParts {
        year: read_u16(engine, checked_address(system_time_va, 0, "wYear"))?,
        month: read_u16(engine, checked_address(system_time_va, 2, "wMonth"))?,
        day_of_week: read_u16(engine, checked_address(system_time_va, 4, "wDayOfWeek"))?,
        day: read_u16(engine, checked_address(system_time_va, 6, "wDay"))?,
        hour: read_u16(engine, checked_address(system_time_va, 8, "wHour"))?,
        minute: read_u16(engine, checked_address(system_time_va, 10, "wMinute"))?,
        second: read_u16(engine, checked_address(system_time_va, 12, "wSecond"))?,
    })
}

/// Format a time with a Windows time-format picture string.
///
/// Tokens are runs of one ASCII letter: `h`/`hh` 12-hour, `H`/`HH` 24-hour,
/// `m`/`mm` minutes, `s`/`ss` seconds, `t`/`tt` AM/PM marker. Punctuation and
/// unknown letters pass through literally (Windows tokenization).
#[must_use]
fn format_time_parts(parts: &TimeParts, format: &str) -> String {
    let mut out = String::with_capacity(format.len().saturating_add(8));
    let mut chars = format.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_alphabetic() {
            let mut run_len = 1_usize;
            while chars.peek() == Some(&ch) {
                chars.next();
                run_len = run_len.saturating_add(1);
            }
            push_time_token(&mut out, parts, ch, run_len);
        } else {
            out.push(ch);
        }
    }
    out
}

fn push_time_token(out: &mut String, parts: &TimeParts, token: char, run_len: usize) {
    // 12-hour hour: 0..11 → 12, 1..11 → as-is (Windows 12-hour clock).
    let hour12 = parts.hour % 12;
    let hour12 = if hour12 == 0 { 12 } else { hour12 };
    match token {
        'h' => push_padded(out, hour12, if run_len >= 2 { 2 } else { 1 }),
        'H' => push_padded(out, parts.hour, if run_len >= 2 { 2 } else { 1 }),
        'm' => push_padded(out, parts.minute, if run_len >= 2 { 2 } else { 1 }),
        's' => push_padded(out, parts.second, if run_len >= 2 { 2 } else { 1 }),
        't' => {
            let is_am = parts.hour < 12;
            if run_len >= 2 {
                out.push_str(if is_am { "AM" } else { "PM" });
            } else {
                out.push(if is_am { 'A' } else { 'P' });
            }
        }
        other => {
            for _ in 0..run_len {
                out.push(other);
            }
        }
    }
}

/// Format a date with a Windows date-format picture string.
///
/// Tokens: `d`/`dd` day, `ddd`/`dddd` weekday, `M`/`MM` month, `MMM`/`MMMM`
/// month name, `y`/`yy`/`yyyy` year (run length = digit count). Punctuation
/// and unknown letters pass through literally.
#[must_use]
fn format_date_parts(parts: &TimeParts, format: &str) -> String {
    let mut out = String::with_capacity(format.len().saturating_add(8));
    let mut chars = format.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_alphabetic() {
            let mut run_len = 1_usize;
            while chars.peek() == Some(&ch) {
                chars.next();
                run_len = run_len.saturating_add(1);
            }
            push_date_token(&mut out, parts, ch, run_len);
        } else {
            out.push(ch);
        }
    }
    out
}

fn push_date_token(out: &mut String, parts: &TimeParts, token: char, run_len: usize) {
    match token {
        'M' => {
            // Windows month is 1-based; a 0 (uninitialised) SYSTEMTIME clamps
            // to January rather than indexing off the front of the table.
            let index = usize::from(parts.month.saturating_sub(1)).min(MONTH_NAMES.len() - 1);
            match run_len {
                1 => out.push_str(&parts.month.to_string()),
                2 => push_padded(out, parts.month, 2),
                _ => out.push_str(MONTH_NAMES.get(index).copied().unwrap_or("")),
            }
        }
        'd' => {
            let index = usize::from(parts.day_of_week).min(WEEKDAY_NAMES.len() - 1);
            match run_len {
                1 => out.push_str(&parts.day.to_string()),
                2 => push_padded(out, parts.day, 2),
                3 => out.push_str(
                    WEEKDAY_NAMES
                        .get(index)
                        .map_or("", |name| name.get(..3).unwrap_or(name)),
                ),
                _ => out.push_str(WEEKDAY_NAMES.get(index).copied().unwrap_or("")),
            }
        }
        'y' => match run_len {
            1 => out.push_str(&parts.year.to_string()),
            2 => push_padded(out, parts.year % 100, 2),
            3 => push_padded(out, parts.year % 1000, 3),
            _ => out.push_str(&parts.year.to_string()),
        },
        other => {
            for _ in 0..run_len {
                out.push(other);
            }
        }
    }
}

/// Write `value` right-aligned in `width` digits with leading zeros.
fn push_padded(out: &mut String, value: u16, width: usize) {
    let text = value.to_string();
    for _ in text.len()..width {
        out.push('0');
    }
    out.push_str(&text);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> TimeParts {
        TimeParts {
            year: 2026,
            month: 7,
            day_of_week: 4,
            day: 9,
            hour: 14,
            minute: 5,
            second: 3,
        }
    }

    #[test]
    fn default_time_format_en_us_is_12_hour() {
        assert_eq!(default_time_format(0x0409), "h:mm:ss tt");
        assert_eq!(format_time_parts(&parts(), "h:mm:ss tt"), "2:05:03 PM");
    }

    #[test]
    fn default_time_format_other_locales_are_24_hour() {
        // de-DE / fr-FR / ja-JP all default to 24-hour time.
        for locale in [0x0407, 0x040C, 0x0411] {
            assert_eq!(
                default_time_format(locale),
                "HH:mm:ss",
                "locale {locale:#x}"
            );
        }
        assert_eq!(format_time_parts(&parts(), "HH:mm:ss"), "14:05:03");
    }

    #[test]
    fn explicit_time_format_handles_specifiers() {
        let morning = TimeParts { hour: 9, ..parts() };
        assert_eq!(format_time_parts(&morning, "h:mm:ss tt"), "9:05:03 AM");
        assert_eq!(format_time_parts(&morning, "hh:mm:ss tt"), "09:05:03 AM");
        // Punctuation passes through literally; apostrophes are just characters.
        assert_eq!(format_time_parts(&morning, "[hh]mm"), "[09]05");
        // Windows tokenizes recognized single letters even inside words: 't'
        // is the AM/PM marker, 'm' is minutes, while 'i'/'e' are literals.
        assert_eq!(format_time_parts(&morning, "time"), "Ai5e");
    }

    #[test]
    fn default_date_format_short_and_long() {
        assert_eq!(default_date_format(0), "M/d/yyyy");
        assert_eq!(default_date_format(DATE_LONGDATE), "dddd, MMMM d, yyyy");
        assert_eq!(format_date_parts(&parts(), "M/d/yyyy"), "7/9/2026");
        assert_eq!(
            format_date_parts(&parts(), "dddd, MMMM d, yyyy"),
            "Thursday, July 9, 2026"
        );
    }

    #[test]
    fn explicit_date_format_handles_specifiers() {
        assert_eq!(format_date_parts(&parts(), "MM/dd/yy"), "07/09/26");
        assert_eq!(format_date_parts(&parts(), "yyyy-MM-dd"), "2026-07-09");
        assert_eq!(format_date_parts(&parts(), "ddd"), "Thu");
        assert_eq!(format_date_parts(&parts(), "MMMM"), "July");
    }

    /// GetSystemTime fills a UTC SYSTEMTIME — the pure conversion core is
    /// pinned against known FILETIMEs:
    /// - the fixed-clock `FIXED_SYSTEM_FILETIME` (2024-01-01T00:00:00Z, Monday),
    /// - the UNIX epoch (1970-01-01T00:00:00Z, Thursday),
    /// - a real date/time (2026-07-09T14:05:03Z, Thursday).
    #[test]
    fn filetime_to_system_time_matches_known_utc_instants() {
        assert_eq!(
            filetime_to_system_time(crate::kernel32::FIXED_SYSTEM_FILETIME),
            Some([2024, 1, 1, 1, 0, 0, 0, 0]),
            "fixed clock = 2024-01-01T00:00:00Z, Monday"
        );
        let epoch = 11_644_473_600_u64.saturating_mul(10_000_000);
        assert_eq!(
            filetime_to_system_time(epoch),
            Some([1970, 1, 4, 1, 0, 0, 0, 0]),
            "UNIX epoch = 1970-01-01T00:00:00Z, Thursday"
        );
        // 2026-07-09T14:05:03Z in 100-ns FILETIME units.
        let filetime = 11_644_473_600_u64
            .saturating_add(1_783_605_903)
            .saturating_mul(10_000_000);
        assert_eq!(
            filetime_to_system_time(filetime),
            Some([2026, 7, 4, 9, 14, 5, 3, 0]),
            "a real UTC instant round-trips"
        );
        // Windows refuses instants past 30827-08-31 rather than wrapping the
        // year; the top of the u64 range is far past it.
        assert_eq!(filetime_to_system_time(u64::MAX), None, "out of range");
        // 1601-01-01T00:00:00Z is the FILETIME epoch itself — the low bound.
        assert_eq!(
            filetime_to_system_time(0),
            Some([1601, 1, 1, 1, 0, 0, 0, 0])
        );
    }

    /// `SystemTimeToFileTime` is the exact inverse of `FileTimeToSystemTime`:
    /// a SYSTEMTIME that survives the round trip must land on the same
    /// instant, and the known FILETIMEs pin the epoch offset itself.
    #[test]
    fn system_time_to_filetime_is_the_inverse_of_the_filetime_conversion() {
        // 1601-01-01T00:00:00Z is tick 0.
        assert_eq!(
            system_time_to_filetime([1601, 1, 1, 1, 0, 0, 0, 0]),
            Some(0)
        );
        // The UNIX epoch is 11 644 473 600 s of FILETIME ticks.
        let epoch = 11_644_473_600_u64.saturating_mul(10_000_000);
        assert_eq!(
            system_time_to_filetime([1970, 1, 4, 1, 0, 0, 0, 0]),
            Some(epoch)
        );
        assert_eq!(
            system_time_to_filetime([2024, 1, 1, 1, 0, 0, 0, 0]),
            Some(crate::kernel32::FIXED_SYSTEM_FILETIME)
        );
        // 2026-07-09T14:05:03.500Z: the sub-second part is 10 000 ticks per ms.
        let filetime = 11_644_473_600_u64
            .saturating_add(1_783_605_903)
            .saturating_mul(10_000_000)
            .saturating_add(5_000_000);
        assert_eq!(
            system_time_to_filetime([2026, 7, 4, 9, 14, 5, 3, 500]),
            Some(filetime)
        );
        // Round trip every field back out of the FILETIME.
        assert_eq!(
            filetime_to_system_time(filetime),
            Some([2026, 7, 4, 9, 14, 5, 3, 500])
        );
    }

    #[test]
    fn system_time_to_filetime_rejects_the_fields_windows_rejects() {
        // A day past the month's length, in a non-leap and a leap year.
        assert_eq!(system_time_to_filetime([2023, 2, 3, 29, 0, 0, 0, 0]), None);
        assert!(system_time_to_filetime([2024, 2, 4, 29, 0, 0, 0, 0]).is_some());
        assert_eq!(system_time_to_filetime([2024, 4, 1, 31, 0, 0, 0, 0]), None);
        // Out-of-range times and calendar fields.
        assert_eq!(system_time_to_filetime([2024, 1, 1, 1, 24, 0, 0, 0]), None);
        assert_eq!(system_time_to_filetime([2024, 1, 1, 1, 0, 60, 0, 0]), None);
        assert_eq!(system_time_to_filetime([2024, 1, 1, 1, 0, 0, 60, 0]), None);
        assert_eq!(
            system_time_to_filetime([2024, 1, 1, 1, 0, 0, 0, 1000]),
            None
        );
        assert_eq!(system_time_to_filetime([2024, 13, 1, 1, 0, 0, 0, 0]), None);
        assert_eq!(system_time_to_filetime([2024, 0, 1, 1, 0, 0, 0, 0]), None);
        assert_eq!(system_time_to_filetime([2024, 1, 1, 0, 0, 0, 0, 0]), None);
        // The FILETIME window itself: 1600 and past 30827 are not representable.
        assert_eq!(system_time_to_filetime([1600, 12, 6, 31, 0, 0, 0, 0]), None);
        assert_eq!(system_time_to_filetime([30_828, 1, 1, 1, 0, 0, 0, 0]), None);
    }
}
