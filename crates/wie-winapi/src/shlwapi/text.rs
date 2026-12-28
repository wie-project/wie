//! The `Path*` and `Str*` functions that only look at their text.
//!
//! One body for both widths, as in the parent module: `WIDE` is the `W` form.
//! Case is folded for ASCII only, as in [`super::fold`].

use anyhow::Result;

use super::{
    MAX_PATH, PATH_MAX_UNITS, fold, glob_matches, is_separator, path_matches_spec, read_path,
    unit_address, unit_bytes, write_path,
};
use crate::win64_args::{ArgReg, arg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

pub(super) const BACKSLASH: u16 = b'\\' as u16;
pub(super) const COLON: u16 = b':' as u16;
pub(super) const DOT: u16 = b'.' as u16;
const QUOTE: u16 = b'"' as u16;
const SPACE: u16 = b' ' as u16;
/// `(DWORD)-1`
const MINUS_ONE: u64 = 0xffff_ffff;

pub(super) fn text<const WIDE: bool>(ctx: &mut HandlerContext<'_>, va: u64) -> Result<Vec<u16>> {
    read_path(ctx.engine, va, WIDE, "shlwapi")
}

/// The first two arguments, both strings, with the first one's address.
fn two_texts<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Result<(u64, Vec<u16>, Vec<u16>)> {
    let first_va = read_arg(ctx.engine, ArgReg::Rcx, "shlwapi")?;
    let second_va = read_arg(ctx.engine, ArgReg::Rdx, "shlwapi")?;
    let first = text::<WIDE>(ctx, first_va)?;
    let second = text::<WIDE>(ctx, second_va)?;
    Ok((first_va, first, second))
}

pub(super) fn write<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
    va: u64,
    room: usize,
    units: &[u16],
) -> Result<()> {
    write_path(ctx.engine, va, WIDE, room, units)
}

/// A 32-bit argument as a count.
fn count(value: u64) -> usize {
    usize::try_from(value & MINUS_ONE).unwrap_or(0)
}

/// Answer with the address of a unit of the string at `va`, or NULL.
fn pointer<const WIDE: bool>(ctx: &mut HandlerContext<'_>, va: u64, at: Option<usize>) -> Answer {
    ctx.finish(at.map_or(0, |at| unit_address(va, at, WIDE)))
}

/// A character argument, of which only the width's own bits count.
fn character<const WIDE: bool>(value: u64) -> u16 {
    u16::try_from(value & if WIDE { 0xffff } else { 0xff }).unwrap_or(0)
}

fn same(left: u16, right: u16, fold_case: bool) -> bool {
    left == right || fold_case && fold(left) == fold(right)
}

fn find(haystack: &[u16], needle: &[u16], fold_case: bool) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| {
        let mut pairs = window.iter().zip(needle);
        pairs.all(|(left, right)| same(*left, *right, fold_case))
    })
}

fn before_nul(units: &[u16]) -> &[u16] {
    units.split(|unit| *unit == 0).next().unwrap_or_default()
}

// ── Str* ────────────────────────────────────────────────────────────────────

/// `StrChr(str, ch)` and `StrChrI`; `LIMITED` is `StrChrN(str, ch, max)`.
pub(crate) fn str_chr<const WIDE: bool, const FOLD: bool, const LIMITED: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let wanted = character::<WIDE>(ctx.engine.read_rdx()?);
    let limit = if LIMITED {
        count(ctx.engine.read_r8()?)
    } else {
        usize::MAX
    };
    let units = text::<WIDE>(ctx, va)?;
    let at = units.iter().take(limit);
    let at = at.clone().position(|unit| same(*unit, wanted, FOLD));
    pointer::<WIDE>(ctx, va, at)
}

/// `StrRChr(str, end, ch)` and `StrRChrI`: the last one before `end`.
pub(crate) fn str_r_chr<const WIDE: bool, const FOLD: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let end = ctx.engine.read_rdx()?;
    let wanted = character::<WIDE>(ctx.engine.read_r8()?);
    let units = text::<WIDE>(ctx, va)?;
    let units = units.get(..units_until::<WIDE>(va, end, units.len()));
    let at = units
        .unwrap_or_default()
        .iter()
        .rposition(|unit| same(*unit, wanted, FOLD));
    pointer::<WIDE>(ctx, va, at)
}

/// How many of `len` units at `va` are before the address `end`, all for NULL.
fn units_until<const WIDE: bool>(va: u64, end: u64, len: usize) -> usize {
    if end == 0 {
        return len;
    }
    usize::try_from(end.saturating_sub(va) / unit_bytes(WIDE)).map_or(len, |units| units.min(len))
}

/// `StrStr(str, search)`; `LIMITED` is `StrStrN(str, search, max)`.
pub(crate) fn str_str<const WIDE: bool, const FOLD: bool, const LIMITED: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Answer {
    let limit = if LIMITED {
        count(ctx.engine.read_r8()?)
    } else {
        usize::MAX
    };
    let (va, haystack, needle) = two_texts::<WIDE>(ctx)?;
    let haystack = haystack.get(..limit).unwrap_or(&haystack);
    pointer::<WIDE>(ctx, va, find(haystack, &needle, FOLD))
}

/// `StrRStrI(str, end, search)`: the last one that starts before `end`.
pub(crate) fn str_r_str_i<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let end = ctx.engine.read_rdx()?;
    let needle_va = ctx.engine.read_r8()?;
    let haystack = text::<WIDE>(ctx, va)?;
    let needle = text::<WIDE>(ctx, needle_va)?;
    let starts = units_until::<WIDE>(va, end, haystack.len());
    let at = (0..starts).rev().find(|start| {
        let rest = haystack.get(*start..).unwrap_or_default();
        let rest = rest.get(..needle.len());
        rest.is_some_and(|rest| find(rest, &needle, true) == Some(0))
    });
    pointer::<WIDE>(ctx, va, at)
}

/// `StrSpn(str, set)`, the length of the start made of `set`, and with `!IN`
/// `StrCSpn`, of the start without any of it.
pub(crate) fn str_span<const WIDE: bool, const IN: bool, const FOLD: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Answer {
    let (_, units, set) = two_texts::<WIDE>(ctx)?;
    let ends = |unit: &u16| set.iter().any(|one| same(*one, *unit, FOLD)) != IN;
    let length = units.iter().position(ends).unwrap_or(units.len());
    ctx.finish(u64::try_from(length)?)
}

/// `StrPBrk(str, set)`: the first character that is one of `set`.
pub(crate) fn str_p_brk<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, units, set) = two_texts::<WIDE>(ctx)?;
    let at = units.iter().position(|unit| set.contains(unit));
    pointer::<WIDE>(ctx, va, at)
}

/// `StrCpyN(dst, src, max)`, and with `END` `StrCpyNX`, which answers with the
/// end of the copy.
pub(crate) fn str_cpy_n<const WIDE: bool, const END: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let room = count(ctx.engine.read_r8()?);
    let source_va = ctx.engine.read_rdx()?;
    let dest = ctx.engine.read_rcx()?;
    let source = text::<WIDE>(ctx, source_va)?;
    if dest == 0 || room == 0 {
        return ctx.finish(dest);
    }
    write::<WIDE>(ctx, dest, room, &source)?;
    let end = END.then(|| source.len().min(room - 1));
    pointer::<WIDE>(ctx, dest, Some(end.unwrap_or(0)))
}

/// `StrCatBuff(dst, src, max)`: `max` is the room of the whole buffer.
pub(crate) fn str_cat_buff<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let room = count(ctx.engine.read_r8()?);
    let (dest, mut units, added) = two_texts::<WIDE>(ctx)?;
    if dest != 0 && units.len() < room {
        units.extend(added);
        write::<WIDE>(ctx, dest, room, &units)?;
    }
    ctx.finish(dest)
}

/// `DWORD StrCatChainW(dst, max, at, src)`: append at a known end, and answer
/// with the next one.
pub(crate) fn str_cat_chain_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let dest = ctx.engine.read_rcx()?;
    let room = count(ctx.engine.read_rdx()?);
    let at = ctx.engine.read_r8()? & MINUS_ONE;
    let source_va = ctx.engine.read_r9()?;
    let at = if at == MINUS_ONE {
        text::<true>(ctx, dest)?.len()
    } else {
        count(at)
    };
    let source = text::<true>(ctx, source_va)?;
    let Some(left) = room.checked_sub(at).filter(|left| *left > 0) else {
        return ctx.finish(u64::try_from(at)?);
    };
    write::<true>(ctx, unit_address(dest, at, true), left, &source)?;
    ctx.finish(u64::try_from(at + source.len().min(left - 1))?)
}

/// `StrTrim(str, set)`: drop the characters of `set` from both ends.
pub(crate) fn str_trim<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, units, set) = two_texts::<WIDE>(ctx)?;
    let trimmed = trim(&units, |unit| set.contains(&unit));
    let changed = trimmed.len() != units.len();
    if changed {
        write::<WIDE>(ctx, va, PATH_MAX_UNITS, trimmed)?;
    }
    ctx.finish(u64::from(changed))
}

fn trim(units: &[u16], drops: impl Fn(u16) -> bool) -> &[u16] {
    let start = units.iter().position(|unit| !drops(*unit));
    let end = units.iter().rposition(|unit| !drops(*unit));
    match (start, end) {
        (Some(start), Some(end)) => units.get(start..=end).unwrap_or_default(),
        _ => &[],
    }
}

/// The number a string starts with: decimal, or hexadecimal after `0x`.
fn number(units: &[u16], hexadecimal: bool) -> Option<i64> {
    let spaces = units.iter().take_while(|unit| is_space(**unit)).count();
    let text = String::from_utf16_lossy(units.get(spaces..)?);
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(&text)),
    };
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"));
    let (digits, radix) = match hex.filter(|_| hexadecimal) {
        // The sign of a hexadecimal number is not looked at.
        Some(digits) => (digits, 16),
        None => (text, 10),
    };
    let digits: Vec<u32> = digits
        .chars()
        .map_while(|digit| digit.to_digit(radix))
        .collect();
    let value = digits.iter().fold(0_i64, |value, digit| {
        value
            .wrapping_mul(i64::from(radix))
            .wrapping_add(i64::from(*digit))
    });
    let value = if negative && radix == 10 {
        value.wrapping_neg()
    } else {
        value
    };
    (!digits.is_empty()).then_some(value)
}

/// `int StrToInt(str)`: only a digit or a minus starts a number here.
pub(crate) fn str_to_int<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let units = text::<WIDE>(ctx, va)?;
    let starts = |unit: &u16| *unit == u16::from(b'-') || is_digit(*unit);
    let value = units
        .first()
        .is_some_and(starts)
        .then(|| number(&units, false));
    ctx.finish(value.flatten().unwrap_or(0).cast_unsigned() & MINUS_ONE)
}

/// `BOOL StrToIntEx(str, flags, int *)`, and with `LONG` `StrToInt64Ex`.
pub(crate) fn str_to_int_ex<const WIDE: bool, const LONG: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Answer {
    /// `STIF_SUPPORT_HEX`
    const SUPPORT_HEX: u64 = 1;
    let va = ctx.engine.read_rcx()?;
    let hexadecimal = ctx.engine.read_rdx()? & SUPPORT_HEX != 0;
    let out = ctx.engine.read_r8()?;
    let units = text::<WIDE>(ctx, va)?;
    let Some(value) = number(&units, hexadecimal).filter(|_| out != 0) else {
        return ctx.finish(0);
    };
    let bytes = value.to_le_bytes();
    let bytes = if LONG { &bytes[..] } else { &bytes[..4] };
    ctx.engine.mem_write(out, bytes)?;
    ctx.finish(1)
}

/// Order names as Explorer does: a run of digits counts as one number.
fn compare_logical(left: &[u16], right: &[u16]) -> std::cmp::Ordering {
    let (mut left, mut right) = (left.iter().peekable(), right.iter().peekable());
    loop {
        let (Some(&&a), Some(&&b)) = (left.peek(), right.peek()) else {
            return left.count().cmp(&right.count());
        };
        let ordering = if is_digit(a) && is_digit(b) {
            let run = |units: &mut std::iter::Peekable<std::slice::Iter<'_, u16>>| {
                let mut value = 0_u64;
                while let Some(digit) = units.next_if(|unit| is_digit(**unit)) {
                    let digit = u64::from(digit - u16::from(b'0'));
                    value = value.saturating_mul(10).saturating_add(digit);
                }
                value
            };
            run(&mut left).cmp(&run(&mut right))
        } else {
            let _both = (left.next(), right.next());
            // A number comes before any other character.
            is_digit(b).cmp(&is_digit(a)).then(fold(a).cmp(&fold(b)))
        };
        if ordering.is_ne() {
            return ordering;
        }
    }
}

/// `int StrCmpLogicalW(str1, str2)`.
pub(crate) fn str_cmp_logical_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let (_, left, right) = two_texts::<true>(ctx)?;
    let ordering = compare_logical(&left, &right) as i64;
    ctx.finish(ordering.cast_unsigned())
}

/// `BOOL ChrCmpI(ch1, ch2)`: whether they differ.
pub(crate) fn chr_cmp_i<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let left = character::<WIDE>(ctx.engine.read_rcx()?);
    let right = character::<WIDE>(ctx.engine.read_rdx()?);
    ctx.finish(u64::from(fold(left) != fold(right)))
}

fn is_space(unit: u16) -> bool {
    char::from_u32(unit.into()).is_some_and(char::is_whitespace)
}

fn is_digit(unit: u16) -> bool {
    char::from_u32(unit.into()).is_some_and(|unit| unit.is_ascii_digit())
}

fn class<const WIDE: bool>(ctx: &mut HandlerContext<'_>, test: fn(char) -> bool) -> Answer {
    let unit = character::<WIDE>(ctx.engine.read_rcx()?);
    ctx.finish(u64::from(char::from_u32(unit.into()).is_some_and(test)))
}

/// `BOOL IsCharSpace(ch)`.
pub(crate) fn is_char_space<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    class::<WIDE>(ctx, char::is_whitespace)
}

/// `BOOL IsCharBlankW(ch)`.
pub(crate) fn is_char_blank_w(ctx: &mut HandlerContext<'_>) -> Answer {
    class::<true>(ctx, |unit| matches!(unit, ' ' | '\t'))
}

/// `BOOL IsCharCntrlW(ch)`.
pub(crate) fn is_char_cntrl_w(ctx: &mut HandlerContext<'_>) -> Answer {
    class::<true>(ctx, char::is_control)
}

/// `BOOL IsCharDigitW(ch)`.
pub(crate) fn is_char_digit_w(ctx: &mut HandlerContext<'_>) -> Answer {
    class::<true>(ctx, char::is_numeric)
}

/// `BOOL IsCharPunctW(ch)`.
pub(crate) fn is_char_punct_w(ctx: &mut HandlerContext<'_>) -> Answer {
    class::<true>(ctx, |unit| unit.is_ascii_punctuation())
}

/// `BOOL IsCharXDigitW(ch)`.
pub(crate) fn is_char_x_digit_w(ctx: &mut HandlerContext<'_>) -> Answer {
    class::<true>(ctx, |unit| unit.is_ascii_hexdigit())
}

// ── Path* ───────────────────────────────────────────────────────────────────

/// Where the last component's extension starts, or the end.
pub(super) fn extension_at(path: &[u16]) -> usize {
    let name = path
        .iter()
        .rposition(|unit| is_separator(*unit))
        .map_or(0, |at| at + 1);
    let dot = path.iter().rposition(|unit| *unit == DOT);
    dot.filter(|dot| *dot >= name).unwrap_or(path.len())
}

pub(super) fn is_unc(path: &[u16]) -> bool {
    path.starts_with(&[BACKSLASH, BACKSLASH])
}

/// The length of `C:\` or `\\server\share\`, which `path` must go on after.
pub(super) fn root_length(path: &[u16]) -> Option<usize> {
    if is_unc(path) {
        let mut ends = path.iter().enumerate().skip(2);
        let mut next = || ends.find(|(_, unit)| **unit == BACKSLASH);
        let _server = next()?;
        return Some(next()?.0 + 1);
    }
    (path.get(1..3)? == [COLON, BACKSLASH]).then_some(3)
}

pub(super) fn is_root(path: &[u16]) -> bool {
    if is_unc(path) {
        return path
            .iter()
            .skip(2)
            .filter(|unit| **unit == BACKSLASH)
            .count()
            <= 1;
    }
    path == [BACKSLASH] || root_length(path) == Some(path.len())
}

fn common_prefix(left: &[u16], right: &[u16]) -> usize {
    if is_unc(left) != is_unc(right) {
        return 0;
    }
    let ends = |path: &[u16], at: usize| path.get(at).is_none_or(|unit| *unit == BACKSLASH);
    let start = if is_unc(left) { 2 } else { 0 };
    let equal = left.iter().zip(right).skip(start);
    let equal = start + equal.take_while(|(a, b)| same(**a, **b, true)).count();
    let length = (start..=equal)
        .rev()
        .find(|at| ends(left, *at) && ends(right, *at));
    match length.unwrap_or(0) {
        // The drive's root keeps its separator.
        2 => left.len().min(3),
        length => length,
    }
}

pub(super) fn canonical(path: &[u16]) -> Vec<u16> {
    let root = match root_length(path) {
        Some(root) => root,
        None if is_unc(path) => 2,
        None => usize::from(path.first() == Some(&BACKSLASH)),
    };
    let (root, rest) = path.split_at(root);
    let mut parts: Vec<&[u16]> = Vec::new();
    for part in rest.split(|unit| *unit == BACKSLASH) {
        match part {
            [DOT] => {}
            [DOT, DOT] => {
                let _parent = parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let mut whole = root.to_vec();
    whole.extend(parts.join(&BACKSLASH));
    match whole.as_slice() {
        [] => whole.push(BACKSLASH),
        [_, COLON] => whole.push(BACKSLASH),
        _ => {}
    }
    whole
}

/// The parts from `from`, a folder, up and then down to `to`.
fn relative(from: &[u16], to: &[u16]) -> Option<Vec<u16>> {
    let common = common_prefix(from, to);
    if common == 0 {
        return None;
    }
    let parts = |path: &[u16]| {
        let rest = path.get(common..).unwrap_or_default().to_vec();
        let parts = rest.split(|unit| *unit == BACKSLASH);
        let parts = parts.filter(|part| !part.is_empty());
        parts.map(<[u16]>::to_vec).collect::<Vec<_>>()
    };
    let up = parts(from).len();
    let mut path = match up {
        0 => vec![DOT],
        _ => vec![vec![DOT, DOT]; up].join(&BACKSLASH),
    };
    for part in parts(to) {
        path.push(BACKSLASH);
        path.extend(part);
    }
    Some(path)
}

pub(super) fn without_file(path: &[u16]) -> &[u16] {
    let end = path
        .iter()
        .rposition(|unit| *unit == BACKSLASH)
        .unwrap_or(0);
    let end = root_length(path).map_or(end, |root| end.max(root));
    path.get(..end).unwrap_or(path)
}

/// `int PathGetDriveNumber(path)`: 0 for A, or -1.
pub(crate) fn path_get_drive_number<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    let long: Vec<u16> = r"\\?\".encode_utf16().collect();
    let path = path.strip_prefix(long.as_slice()).unwrap_or(&path);
    let number = match path {
        [letter, COLON, ..] => fold(*letter).checked_sub(u16::from(b'A')),
        _ => None,
    };
    let number = number.filter(|number| *number < 26);
    ctx.finish(number.map_or(MINUS_ONE, u64::from))
}

/// `BOOL PathAddExtension(path, ext)`: to a name that has none.
pub(crate) fn path_add_extension<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, path, extension) = two_texts::<WIDE>(ctx)?;
    let fits = path.len() + extension.len() < MAX_PATH;
    if va == 0 || extension.is_empty() || extension_at(&path) != path.len() || !fits {
        return ctx.finish(0);
    }
    write::<WIDE>(ctx, va, MAX_PATH, &[path, extension].concat())?;
    ctx.finish(1)
}

/// `BOOL PathRenameExtension(path, ext)`.
pub(crate) fn path_rename_extension<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, mut path, extension) = two_texts::<WIDE>(ctx)?;
    path.truncate(extension_at(&path));
    if va == 0 || path.len() + extension.len() >= MAX_PATH {
        return ctx.finish(0);
    }
    write::<WIDE>(ctx, va, MAX_PATH, &[path, extension].concat())?;
    ctx.finish(1)
}

/// Change the path in RCX in place, and answer whether it did.
fn edit<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
    change: impl Fn(&[u16]) -> Option<Vec<u16>>,
) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    match change(&path).filter(|changed| va != 0 && *changed != path) {
        Some(changed) => {
            write::<WIDE>(ctx, va, PATH_MAX_UNITS, &changed)?;
            ctx.finish(1)
        }
        None => ctx.finish(0),
    }
}

/// `void PathRemoveExtension(path)`.
pub(crate) fn path_remove_extension<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    edit::<WIDE>(ctx, |path| {
        path.get(..extension_at(path)).map(<[u16]>::to_vec)
    })
}

/// `BOOL PathQuoteSpaces(path)`.
pub(crate) fn path_quote_spaces<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    edit::<WIDE>(ctx, |path| {
        let quoted = || [&[QUOTE], path, &[QUOTE]].concat();
        (path.contains(&SPACE) && path.len() + 3 <= MAX_PATH).then(quoted)
    })
}

fn unquoted(path: &[u16]) -> Option<Vec<u16>> {
    match path {
        [QUOTE, inside @ .., QUOTE] => Some(inside.to_vec()),
        _ => None,
    }
}

/// `BOOL PathUnquoteSpaces(path)`.
pub(crate) fn path_unquote_spaces<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    edit::<WIDE>(ctx, unquoted)
}

/// `void PathRemoveBlanks(path)`.
pub(crate) fn path_remove_blanks<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    edit::<WIDE>(ctx, |path| Some(trim(path, |unit| unit == SPACE).to_vec()))
}

/// `BOOL PathCanonicalize(buffer, path)`: without `.` and `..`.
pub(crate) fn path_canonicalize<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let source = ctx.engine.read_rdx()?;
    let (dest, _, path) = two_texts::<WIDE>(ctx)?;
    if dest == 0 || source == 0 {
        return ctx.finish(0);
    }
    write::<WIDE>(ctx, dest, MAX_PATH, &canonical(&path))?;
    ctx.finish(1)
}

/// `int PathCommonPrefix(file1, file2, out)`.
pub(crate) fn path_common_prefix<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = ctx.engine.read_r8()?;
    let (_, left, right) = two_texts::<WIDE>(ctx)?;
    let length = common_prefix(&left, &right);
    if out != 0 {
        let prefix = left.get(..length).unwrap_or_default();
        write::<WIDE>(ctx, out, MAX_PATH, prefix)?;
    }
    ctx.finish(u64::try_from(length)?)
}

/// `BOOL PathIsPrefix(prefix, path)`.
pub(crate) fn path_is_prefix<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (_, prefix, path) = two_texts::<WIDE>(ctx)?;
    ctx.finish(u64::from(common_prefix(&prefix, &path) == prefix.len()))
}

/// `BOOL PathIsSameRoot(path1, path2)`.
pub(crate) fn path_is_same_root<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (_, left, right) = two_texts::<WIDE>(ctx)?;
    let answer = root_length(&left).is_some_and(|root| root <= common_prefix(&left, &right) + 1);
    ctx.finish(u64::from(answer))
}

/// `BOOL PathIsRoot(path)`.
pub(crate) fn path_is_root<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    ctx.finish(u64::from(is_root(&path)))
}

/// `PathSkipRoot(path)`: what follows the root.
pub(crate) fn path_skip_root<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    pointer::<WIDE>(ctx, va, root_length(&path))
}

/// `BOOL PathStripToRoot(path)`: empty when it has none.
pub(crate) fn path_strip_to_root<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    if va == 0 || is_root(&path) {
        return ctx.finish(u64::from(va != 0));
    }
    let root = match root_length(&path) {
        // The separator after a share is not part of it.
        Some(root) if is_unc(&path) => root - 1,
        Some(root) => root,
        None => usize::from(path.first() == Some(&BACKSLASH)),
    };
    write::<WIDE>(ctx, va, MAX_PATH, path.get(..root).unwrap_or_default())?;
    ctx.finish(u64::from(root != 0))
}

/// `PathFindNextComponent(path)`.
pub(crate) fn path_find_next_component<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    let slash = path.iter().position(|unit| *unit == BACKSLASH);
    let next = match slash {
        Some(at) if path.get(at + 1) == Some(&BACKSLASH) => at + 2,
        Some(at) => at + 1,
        None => path.len(),
    };
    pointer::<WIDE>(ctx, va, (!path.is_empty()).then_some(next))
}

/// `PathGetArgs(path)`: what follows the first space outside quotes.
pub(crate) fn path_get_args<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    let mut quoted = false;
    let space = path.iter().position(|unit| {
        quoted ^= *unit == QUOTE;
        *unit == SPACE && !quoted
    });
    let at = space.map_or(path.len(), |at| at + 1);
    pointer::<WIDE>(ctx, va, (va != 0).then_some(at))
}

/// `UINT PathGetCharType(ch)`.
pub(crate) fn path_get_char_type<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    // `GCT_LFNCHAR`, `GCT_SHORTCHAR`, `GCT_WILD`, `GCT_SEPARATOR`; 0 is invalid.
    let unit = character::<WIDE>(ctx.engine.read_rcx()?);
    let kind = match char::from_u32(unit.into()) {
        Some('\0'..' ' | '<' | '>' | '"' | '|' | '/') => 0,
        Some('*' | '?') => 4,
        Some('\\' | ':') => 8,
        Some(' ' | ',' | ';' | '+' | '=' | '[' | ']') => 1,
        _ => 3,
    };
    ctx.finish(kind)
}

/// `BOOL PathIsLFNFileSpec(path)`: whether it does not fit 8.3.
pub(crate) fn path_is_lfn_file_spec<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    let mut parts = path.split(|unit| *unit == DOT).map(<[u16]>::len);
    let name = parts.next().unwrap_or(0);
    let extension = parts.next().unwrap_or(0);
    let long = path.contains(&SPACE) || name > 8 || extension > 3 || parts.next().is_some();
    ctx.finish(u64::from(long))
}

/// `HRESULT PathMatchSpecEx(path, spec, flags)`.
pub(crate) fn path_match_spec_ex<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    /// `PMSF_MULTIPLE`: the specification is a list.
    const MULTIPLE: u64 = 1;
    let flags = ctx.engine.read_r8()?;
    let (_, path, spec) = two_texts::<WIDE>(ctx)?;
    let matches = if flags & MULTIPLE != 0 {
        path_matches_spec(&path, &spec)
    } else {
        glob_matches(&path, trim(&spec, |unit| unit == SPACE))
    };
    // `S_OK` or `S_FALSE`.
    ctx.finish(u64::from(!matches))
}

/// `int PathParseIconLocation(path)`: cut `file,number` at the comma.
pub(crate) fn path_parse_icon_location<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = ctx.engine.read_rcx()?;
    let path = text::<WIDE>(ctx, va)?;
    let mut parts = path.splitn(2, |unit| *unit == u16::from(b','));
    let file = parts.next().unwrap_or_default();
    let index = parts.next().and_then(|index| number(index, false));
    if va != 0 {
        let file = unquoted(file).unwrap_or_else(|| file.to_vec());
        write::<WIDE>(ctx, va, PATH_MAX_UNITS, &file)?;
    }
    ctx.finish(index.unwrap_or(0).cast_unsigned() & MINUS_ONE)
}

/// `BOOL PathRelativePathTo(out, from, from_attributes, to, to_attributes)`.
pub(crate) fn path_relative_path_to<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    /// `FILE_ATTRIBUTE_DIRECTORY`
    const DIRECTORY: u64 = 0x10;
    let out = ctx.engine.read_rcx()?;
    let from_va = ctx.engine.read_rdx()?;
    let from_attributes = ctx.engine.read_r8()?;
    let to_va = ctx.engine.read_r9()?;
    let _to_attributes = arg(ctx.engine, 4)?;
    let from = text::<WIDE>(ctx, from_va)?;
    let to = text::<WIDE>(ctx, to_va)?;
    let from = if from_attributes & DIRECTORY == 0 {
        without_file(&from)
    } else {
        &from
    };
    let path = relative(from, before_nul(&to)).filter(|path| path.len() < MAX_PATH);
    if out != 0 {
        write::<WIDE>(ctx, out, MAX_PATH, path.as_deref().unwrap_or_default())?;
    }
    ctx.finish(u64::from(path.is_some() && out != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn string(units: &[u16]) -> String {
        String::from_utf16_lossy(units)
    }

    #[test]
    fn paths_are_taken_apart_as_windows_does() {
        for (path, expected) in [
            (r"C:\a\.\b\..\c.txt", r"C:\a\c.txt"),
            (r"C:\a\..\..", r"C:\"),
            (r"C:\a\b\", r"C:\a\b\"),
            (r"\\server\share\..\x", r"\\server\share\x"),
            (r"..\a", "a"),
            ("", r"\"),
        ] {
            assert_eq!(string(&canonical(&units(path))), expected, "{path}");
        }
        let prefix = |a: &str, b: &str| common_prefix(&units(a), &units(b));
        assert_eq!(prefix(r"C:\Users\me", r"c:\users\you"), 8);
        assert_eq!(prefix(r"C:\ab", r"C:\abc"), 3);
        assert_eq!(prefix(r"C:\a\b", r"C:\a\b"), 6);
        assert_eq!(prefix(r"C:\a", r"D:\a"), 0);
        let root = |path: &str| (is_root(&units(path)), root_length(&units(path)));
        assert_eq!(root(r"C:\"), (true, Some(3)));
        assert_eq!(root(r"C:\a"), (false, Some(3)));
        assert_eq!(root(r"\\server\share"), (true, None));
        assert_eq!(root(r"\\server\share\a"), (false, Some(15)));
        assert_eq!(extension_at(&units(r"a.b\c")), 5);
        assert_eq!(extension_at(&units(r"a.b\c.tar.gz")), 9);
        let to = |from: &str, to: &str| relative(&units(from), &units(to)).map(|p| string(&p));
        assert_eq!(to(r"C:\a\b\c", r"C:\a\d\e").as_deref(), Some(r"..\..\d\e"));
        assert_eq!(to(r"C:\a", r"C:\a\b").as_deref(), Some(r".\b"));
        assert_eq!(to(r"C:\a", r"D:\a"), None);
    }

    #[test]
    fn numbers_and_names_are_read_as_windows_does() {
        assert_eq!(number(&units(" -12abc"), false), Some(-12));
        assert_eq!(number(&units("0x1F"), true), Some(31));
        assert_eq!(number(&units("0x1F"), false), Some(0));
        assert_eq!(number(&units("abc"), true), None);
        let less = |a: &str, b: &str| compare_logical(&units(a), &units(b)).is_lt();
        assert!(less("file2.txt", "File10.txt"));
        assert!(!less("a1", "a") && less("a", "a1"));
        assert!(less("1", "a"));
        assert!(compare_logical(&units("A01"), &units("a1")).is_eq());
        assert_eq!(string(trim(&units("  a b "), |unit| unit == SPACE)), "a b");
        assert_eq!(find(&units("Hello"), &units("LL"), true), Some(2));
        assert_eq!(find(&units("Hello"), &units("LL"), false), None);
    }
}
