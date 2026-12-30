//! Handles `SHLWAPI.dll` — the shell path/string utilities (`Path*`, `Str*`).
//!
//! Wine's PE `shlwapi.dll` implements none of these itself: its import table
//! names `kernelbase.dll` for the whole family, so Wine's `shlwapi` is a
//! forwarder layer. A guest copy therefore reaches these handlers twice over —
//! directly as `shlwapi.dll!PathCombineW`, and through Wine's own forwarder as
//! `kernelbase.dll!PathCombineW`, which [`crate::builtin_export_library`]
//! resolves here because `shlwapi.dll` is in `KERNELBASE_BUILTINS`.
//!
//! Only the utilities WIE's guests actually call are listed. Every other export
//! keeps the soft placeholder, so an unimplemented one still stops and names
//! itself instead of silently returning a wrong answer.
//!
//! The A and W halves share one body each: a path is read as a `Vec<u16>` of
//! units — UTF-16 code units for the W path, cp1252 bytes widened for the A
//! path — and written back in the same width. Returned pointers are unit
//! strides apart, so `pszPath + offset` is right for both.
//!
//! The functions that need nothing but their text are in [`text`].
//!
//! String dispatch, stateless apart from the two VFS probes
//! (`PathFileExistsW`, `PathIsDirectoryW`).

use anyhow::Result;

pub(crate) mod cch;
mod text;

use crate::guest_string::{encode_cp1252, read_ansi_lossy, read_utf16_lossy, write_utf16_units};
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

/// `HRESULT PathCreateFromUrlW(PCWSTR pszUrl, PWSTR pszPath, DWORD *pcchPath, DWORD dwFlags)`.
fn handle_path_create_from_url_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const S_OK: u64 = 0;
    const E_INVALIDARG: u64 = 0x8007_0057;
    const E_POINTER: u64 = 0x8000_4003;
    let url_va = read_arg(ctx.engine, ArgReg::Rcx, "PathCreateFromUrlW")?;
    let out_va = read_arg(ctx.engine, ArgReg::Rdx, "PathCreateFromUrlW")?;
    let cap_va = read_arg(ctx.engine, ArgReg::R8, "PathCreateFromUrlW")?;
    if url_va == 0 || out_va == 0 || cap_va == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let url = read_utf16_lossy(ctx.engine, url_va, PATH_MAX_UNITS)?;
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("file:///")
        .or_else(|| lower.strip_prefix("file://"))
        .map(|tail| &url[url.len() - tail.len()..])
    else {
        return ctx.finish(E_INVALIDARG);
    };
    let path = rest.replace('/', "\\");
    let units: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let cap = crate::guest_memory::read_u32(ctx.engine, cap_va)?;
    let needed = u32::try_from(units.len()).unwrap_or(u32::MAX);
    if cap < needed {
        crate::guest_memory::write_u32(ctx.engine, cap_va, needed)?;
        return ctx.finish(E_POINTER);
    }
    write_utf16_units(ctx.engine, out_va, &units)?;
    crate::guest_memory::write_u32(ctx.engine, cap_va, needed.saturating_sub(1))?;
    ctx.finish(S_OK)
}

/// Cap for a guest path argument, in units. Same 32 KiB window the `Path*`
/// buffers are read with; the page-safe reader stops at the NUL far earlier
/// for a real path.
const PATH_MAX_UNITS: usize = 32_768;
/// `MAX_PATH` — the destination budget the `Path*` writers work against. The
/// family has no size parameter, so the documented limit is the only bound
/// available.
const MAX_PATH: usize = 260;

crate::soft_dispatch::soft_exports! {
    ("pathaddbackslasha", handle_path_add_backslash_a),
    ("pathaddbackslashw", handle_path_add_backslash_w),
    ("pathappenda", handle_path_append_a),
    ("pathappendw", handle_path_append_w),
    ("pathcombinea", handle_path_combine_a),
    ("pathcombinew", handle_path_combine_w),
    ("pathcreatefromurlw", handle_path_create_from_url_w),
    ("pathfileexistsa", handle_path_file_exists_a),
    ("pathfileexistsw", handle_path_file_exists_w),
    ("pathfindextensiona", handle_path_find_extension_a),
    ("pathfindextensionw", handle_path_find_extension_w),
    ("pathfindfilenamea", handle_path_find_file_name_a),
    ("pathfindfilenamew", handle_path_find_file_name_w),
    ("pathisdirectorya", handle_path_is_directory_a),
    ("pathisdirectoryw", handle_path_is_directory_w),
    ("pathisfilespeca", handle_path_is_file_spec_a),
    ("pathisfilespecw", handle_path_is_file_spec_w),
    ("pathisrelativea", handle_path_is_relative_a),
    ("pathisrelativew", handle_path_is_relative_w),
    ("pathisunca", handle_path_is_unc_a),
    ("pathisuncw", handle_path_is_unc_w),
    ("pathisuncservera", handle_path_is_unc_server_a),
    ("pathisuncserverw", handle_path_is_unc_server_w),
    ("pathisuncserversharea", handle_path_is_unc_server_share_a),
    ("pathisuncserversharew", handle_path_is_unc_server_share_w),
    ("pathisurla", handle_path_is_url_a),
    ("pathisurlw", handle_path_is_url_w),
    ("pathmatchspeca", handle_path_match_spec_a),
    ("pathmatchspecw", handle_path_match_spec_w),
    ("pathremovebackslasha", handle_path_remove_backslash_a),
    ("pathremovebackslashw", handle_path_remove_backslash_w),
    ("pathremovefilespeca", handle_path_remove_file_spec_a),
    ("pathremovefilespecw", handle_path_remove_file_spec_w),
    ("pathstrippatha", handle_path_strip_path_a),
    ("pathstrippathw", handle_path_strip_path_w),
    ("strcmpa", handle_str_cmp_a),
    ("strcmpia", handle_str_cmp_i_a),
    ("strcmpiw", handle_str_cmp_i_w),
    ("strcmpna", handle_str_cmp_n_a),
    ("strcmpnia", handle_str_cmp_n_i_a),
    ("strcmpniw", handle_str_cmp_n_i_w),
    ("strcmpnw", handle_str_cmp_n_w),
    ("strcmpw", handle_str_cmp_w),
    ("strstria", handle_str_str_i_a),
    ("strstriw", handle_str_str_i_w),
    ("urlisa", handle_url_is_a),
    ("urlisw", handle_url_is_w),
    ("chrcmpia", text::chr_cmp_i::<false>),
    ("chrcmpiw", text::chr_cmp_i::<true>),
    ("ischarspacea", text::is_char_space::<false>),
    ("ischarspacew", text::is_char_space::<true>),
    ("ischarblankw", text::is_char_blank_w),
    ("ischarcntrlw", text::is_char_cntrl_w),
    ("ischardigitw", text::is_char_digit_w),
    ("ischarpunctw", text::is_char_punct_w),
    ("ischarxdigitw", text::is_char_x_digit_w),
    ("pathaddextensiona", text::path_add_extension::<false>),
    ("pathaddextensionw", text::path_add_extension::<true>),
    ("pathcanonicalizea", text::path_canonicalize::<false>),
    ("pathcanonicalizew", text::path_canonicalize::<true>),
    ("pathcommonprefixa", text::path_common_prefix::<false>),
    ("pathcommonprefixw", text::path_common_prefix::<true>),
    ("pathfindnextcomponenta", text::path_find_next_component::<false>),
    ("pathfindnextcomponentw", text::path_find_next_component::<true>),
    ("pathgetargsa", text::path_get_args::<false>),
    ("pathgetargsw", text::path_get_args::<true>),
    ("pathgetchartypea", text::path_get_char_type::<false>),
    ("pathgetchartypew", text::path_get_char_type::<true>),
    ("pathgetdrivenumbera", text::path_get_drive_number::<false>),
    ("pathgetdrivenumberw", text::path_get_drive_number::<true>),
    ("pathislfnfilespeca", text::path_is_lfn_file_spec::<false>),
    ("pathislfnfilespecw", text::path_is_lfn_file_spec::<true>),
    ("pathisprefixa", text::path_is_prefix::<false>),
    ("pathisprefixw", text::path_is_prefix::<true>),
    ("pathisroota", text::path_is_root::<false>),
    ("pathisrootw", text::path_is_root::<true>),
    ("pathissameroota", text::path_is_same_root::<false>),
    ("pathissamerootw", text::path_is_same_root::<true>),
    ("pathmatchspecexa", text::path_match_spec_ex::<false>),
    ("pathmatchspecexw", text::path_match_spec_ex::<true>),
    ("pathparseiconlocationa", text::path_parse_icon_location::<false>),
    ("pathparseiconlocationw", text::path_parse_icon_location::<true>),
    ("pathquotespacesa", text::path_quote_spaces::<false>),
    ("pathquotespacesw", text::path_quote_spaces::<true>),
    ("pathrelativepathtoa", text::path_relative_path_to::<false>),
    ("pathrelativepathtow", text::path_relative_path_to::<true>),
    ("pathremoveblanksa", text::path_remove_blanks::<false>),
    ("pathremoveblanksw", text::path_remove_blanks::<true>),
    ("pathremoveextensiona", text::path_remove_extension::<false>),
    ("pathremoveextensionw", text::path_remove_extension::<true>),
    ("pathrenameextensiona", text::path_rename_extension::<false>),
    ("pathrenameextensionw", text::path_rename_extension::<true>),
    ("pathskiproota", text::path_skip_root::<false>),
    ("pathskiprootw", text::path_skip_root::<true>),
    ("pathstriptoroota", text::path_strip_to_root::<false>),
    ("pathstriptorootw", text::path_strip_to_root::<true>),
    ("pathunquotespacesa", text::path_unquote_spaces::<false>),
    ("pathunquotespacesw", text::path_unquote_spaces::<true>),
    ("strcatbuffa", text::str_cat_buff::<false>),
    ("strcatbuffw", text::str_cat_buff::<true>),
    ("strpbrka", text::str_p_brk::<false>),
    ("strpbrkw", text::str_p_brk::<true>),
    ("strrstria", text::str_r_str_i::<false>),
    ("strrstriw", text::str_r_str_i::<true>),
    ("strtointa", text::str_to_int::<false>),
    ("strtointw", text::str_to_int::<true>),
    ("strtrima", text::str_trim::<false>),
    ("strtrimw", text::str_trim::<true>),
    ("strchra", text::str_chr::<false, false, false>),
    ("strchrw", text::str_chr::<true, false, false>),
    ("strchria", text::str_chr::<false, true, false>),
    ("strchriw", text::str_chr::<true, true, false>),
    ("strchrnw", text::str_chr::<true, false, true>),
    ("strchrniw", text::str_chr::<true, true, true>),
    ("strrchra", text::str_r_chr::<false, false>),
    ("strrchrw", text::str_r_chr::<true, false>),
    ("strrchria", text::str_r_chr::<false, true>),
    ("strrchriw", text::str_r_chr::<true, true>),
    ("strstra", text::str_str::<false, false, false>),
    ("strstrw", text::str_str::<true, false, false>),
    ("strstrnw", text::str_str::<true, false, true>),
    ("strstrniw", text::str_str::<true, true, true>),
    ("strspna", text::str_span::<false, true, false>),
    ("strspnw", text::str_span::<true, true, false>),
    ("strcspna", text::str_span::<false, false, false>),
    ("strcspnw", text::str_span::<true, false, false>),
    ("strcspnia", text::str_span::<false, false, true>),
    ("strcspniw", text::str_span::<true, false, true>),
    ("strcpynw", text::str_cpy_n::<true, false>),
    ("strcpynxa", text::str_cpy_n::<false, true>),
    ("strcpynxw", text::str_cpy_n::<true, true>),
    ("strcatchainw", text::str_cat_chain_w),
    ("strcmplogicalw", text::str_cmp_logical_w),
    ("strtointexa", text::str_to_int_ex::<false, false>),
    ("strtointexw", text::str_to_int_ex::<true, false>),
    ("strtoint64exa", text::str_to_int_ex::<false, true>),
    ("strtoint64exw", text::str_to_int_ex::<true, true>),
    ("strcmpca", handle_str_cmp_a),
    ("strcmpcw", handle_str_cmp_w),
    ("strcmpica", handle_str_cmp_i_a),
    ("strcmpicw", handle_str_cmp_i_w),
    ("strcmpnca", handle_str_cmp_n_a),
    ("strcmpncw", handle_str_cmp_n_w),
    ("strcmpnica", handle_str_cmp_n_i_a),
    ("strcmpnicw", handle_str_cmp_n_i_w),
}

/// Dispatch a `SHLWAPI.dll` export by name (case-insensitive).
#[cfg(test)]
pub fn dispatch_shlwapi(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// Handles `SHLWAPI.dll!UrlIsA`.
pub fn handle_url_is_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    url_is(ctx, false, "UrlIsA")
}
/// Handles `SHLWAPI.dll!UrlIsW`.
pub fn handle_url_is_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    url_is(ctx, true, "UrlIsW")
}

/// `BOOL UrlIs(LPCTSTR pszUrl, URLIS UrlIs)`.
fn url_is(ctx: &mut HandlerContext<'_>, wide: bool, api_name: &str) -> Result<WinApiHandlerResult> {
    let url_va = read_arg(ctx.engine, ArgReg::Rcx, api_name)?;
    let question = read_arg(ctx.engine, ArgReg::Rdx, api_name)?;
    let url = String::from_utf16_lossy(&read_path(ctx.engine, url_va, wide, api_name)?);
    ctx.finish(u64::from(url_answers(&url, question & 0xffff_ffff)))
}

/// Handles `SHLWAPI.dll!PathIsURLA`.
fn handle_path_is_url_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_url(ctx, false, "PathIsURLA")
}
/// Handles `SHLWAPI.dll!PathIsURLW`.
fn handle_path_is_url_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_url(ctx, true, "PathIsURLW")
}

/// `BOOL PathIsURL(LPCTSTR pszPath)`; a NULL path is not one.
fn path_is_url(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let path_va = read_arg(ctx.engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let path = String::from_utf16_lossy(&read_path(ctx.engine, path_va, wide, api_name)?);
    ctx.finish(u64::from(url_answers(&path, 0)))
}

/// What `UrlIs` says of `url` for one `URLIS` value.
fn url_answers(url: &str, question: u64) -> bool {
    // One letter before the colon is a drive.
    let scheme = url
        .split_once(':')
        .map(|(scheme, _)| scheme.to_ascii_lowercase())
        .filter(|scheme| {
            let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte);
            scheme.len() > 1 && scheme.bytes().all(allowed)
        });
    let scheme = scheme.as_deref();
    match question {
        // URLIS_URL, URLIS_APPLIABLE
        0 | 4 => scheme.is_some(),
        // URLIS_OPAQUE, URLIS_NOHISTORY
        1 => matches!(
            scheme,
            Some("mailto" | "shell" | "javascript" | "vbscript" | "about")
        ),
        2 => matches!(scheme, Some("javascript" | "vbscript" | "about")),
        3 => scheme == Some("file"),                 // URLIS_FILEURL
        5 => scheme.is_some() && url.ends_with('/'), // URLIS_DIRECTORY
        6 => scheme.is_some() && url.contains('?'),  // URLIS_HASQUERY
        _ => false,
    }
}

/// `\` or `/` — the two separators every `Path*` routine accepts.
#[must_use]
fn is_separator(unit: u16) -> bool {
    unit == u16::from(b'\\') || unit == u16::from(b'/')
}

/// `unit`, ASCII-uppercased. `StrStrI*` compares case-insensitively; paths are
/// ASCII in practice, and leaving non-ASCII units alone is the honest scope for
/// a host fallback rather than a half-built case table.
#[must_use]
fn fold(unit: u16) -> u16 {
    if unit >= u16::from(b'a') && unit <= u16::from(b'z') {
        unit - (u16::from(b'a') - u16::from(b'A'))
    } else {
        unit
    }
}

/// Bytes per unit for the path width in play: one for the A path, two for W.
#[must_use]
fn unit_bytes(wide: bool) -> u64 {
    if wide { 2 } else { 1 }
}

/// Guest VA of the unit `offset` units into the string at `base`.
#[must_use]
fn unit_address(base: u64, offset: usize, wide: bool) -> u64 {
    base.saturating_add(
        u64::try_from(offset)
            .unwrap_or(u64::MAX)
            .saturating_mul(unit_bytes(wide)),
    )
}

/// The units of a guest path argument, with `NULL` read as empty.
///
/// The W path is exact UTF-16; the A path is decoded cp1252 (UTF-8 first, as
/// every A reader in WIE does) and re-encoded to the same bytes, so a path with
/// no characters outside the ACP round-trips unchanged.
fn read_path(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
    wide: bool,
    api_name: &str,
) -> Result<Vec<u16>> {
    if va == 0 {
        return Ok(Vec::new());
    }
    if wide {
        let text = read_utf16_lossy(engine, va, PATH_MAX_UNITS)
            .map_err(|err| err.context(format!("failed to read path for {api_name}")))?;
        Ok(text.encode_utf16().collect())
    } else {
        let text = read_ansi_lossy(engine, va, PATH_MAX_UNITS)
            .map_err(|err| err.context(format!("failed to read path for {api_name}")))?;
        Ok(encode_cp1252(&text).into_iter().map(u16::from).collect())
    }
}

/// Write `units` over the path at `va`, NUL-terminated, truncating to `cap`
/// units including the terminator.
fn write_path(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
    wide: bool,
    capacity: usize,
    units: &[u16],
) -> Result<()> {
    let mut buffer: Vec<u16> = units
        .iter()
        .take(capacity.saturating_sub(1))
        .copied()
        .collect();
    buffer.push(0);
    if wide {
        write_utf16_units(engine, va, &buffer).map_err(|err| err.context("write guest units"))
    } else {
        let bytes: Vec<u8> = buffer
            .iter()
            .map(|unit| u8::try_from(*unit).unwrap_or(b'?'))
            .collect();
        engine.mem_write(va, &bytes).map_err(Into::into)
    }
}

/// `LPWSTR PathFindFileNameW` / `LPSTR PathFindFileNameA` — pointer to the last
/// component.
///
/// The last separator wins, matching Wine's `kernelbase` loop: a trailing
/// separator yields a pointer to the terminating NUL, and a path with no
/// separator yields the argument itself. `NULL` yields `NULL`.
fn path_find_file_name(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let start = units
        .iter()
        .rposition(|unit| is_separator(*unit))
        .map_or(0, |index| index + 1);
    ctx.finish(unit_address(path_va, start, wide))
}

/// `LPWSTR PathFindExtensionW` / `LPSTR PathFindExtensionA` — pointer to the
/// `.` that starts the last component's extension.
///
/// The `Path*` contract: a dot in a directory name is not an extension (the
/// scan resets at every separator), and a component with no dot yields a
/// pointer to the terminating NUL, so `PathFindExtensionW(p)` is a safe
/// "no extension" answer to read from.
fn path_find_extension(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let mut last_dot = None;
    for (index, unit) in units.iter().enumerate() {
        match *unit {
            unit if is_separator(unit) => last_dot = None,
            unit if unit == u16::from(b'.') => last_dot = Some(index),
            _ => {}
        }
    }
    ctx.finish(unit_address(path_va, last_dot.unwrap_or(units.len()), wide))
}

/// `BOOL PathRemoveFileSpec*` — drop the last component and the separators
/// before it, in place.
///
/// `C:\Users\WIE\Documents\shell_test.txt` becomes `C:\Users\WIE\Documents`; a
/// path that is already bare is left alone and answers FALSE. The documented
/// Windows quirk is preserved: `C:\file.txt` becomes `C:` (the separator that
/// ended the root goes with the file name).
fn path_remove_file_spec(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let name_start = units
        .iter()
        .rposition(|unit| is_separator(*unit))
        .map_or(0, |index| index + 1);
    if name_start == 0 {
        // No separator: the whole string is a file name, nothing to remove.
        return ctx.finish(0);
    }
    let mut end = name_start;
    while end > 0 && is_separator(units[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return ctx.finish(0);
    }
    write_path(engine, path_va, wide, MAX_PATH, &units[..end])?;
    ctx.finish(1)
}

/// `LPWSTR PathCombineW` / `LPSTR PathCombineA` — join a directory and a file
/// name into `pszDest`.
///
/// A drive-qualified or rooted `pszFile` wins outright, matching `PathCombine`;
/// otherwise the directory's trailing separators are collapsed to one. `.` and
/// `..` are NOT resolved — this is the concat the callers WIE runs depend on,
/// and canonicalisation is what `PathCanonicalize*` is for.
fn path_combine(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dest_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    let dir_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    let file_va = read_arg(engine, ArgReg::R8, api_name)?;
    if dest_va == 0 {
        return ctx.finish(0);
    }
    let dir = read_path(engine, dir_va, wide, api_name)?;
    let file = read_path(engine, file_va, wide, api_name)?;

    let rooted = file.first().is_some_and(|unit| is_separator(*unit))
        || (file.get(1) == Some(&u16::from(b':')));
    let mut combined: Vec<u16> = Vec::new();
    if !rooted {
        let trimmed = dir
            .iter()
            .rposition(|unit| !is_separator(*unit))
            .map_or(&dir[..0], |index| &dir[..=index]);
        combined.extend_from_slice(trimmed);
        if !trimmed.is_empty() && !file.is_empty() {
            combined.push(u16::from(b'\\'));
        }
    }
    combined.extend_from_slice(&file);

    write_path(engine, dest_va, wide, MAX_PATH, &combined)?;
    ctx.finish(dest_va)
}

/// The `StrCmp*` family: `psz1` against `psz2`, answering <0, 0, >0 the way
/// the C runtimes do.
///
/// Only the `N` variants are `limited` to a count, in R8. `insensitive` folds ASCII case, the documented scope of every
/// `Str*I*` helper.
fn str_cmp(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    insensitive: bool,
    limited: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let left_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    let right_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    let capacity = read_arg(engine, ArgReg::R8, api_name)?;
    let left = read_path(engine, left_va, wide, api_name)?;
    let right = read_path(engine, right_va, wide, api_name)?;
    let limit = if limited {
        usize::try_from(capacity & 0xffff_ffff).unwrap_or(usize::MAX)
    } else {
        usize::MAX
    };
    let mut answer = 0_i64;
    for index in 0..limit {
        let left_char = left.get(index).copied().unwrap_or(0);
        let right_char = right.get(index).copied().unwrap_or(0);
        let (left_char, right_char) = if insensitive {
            (fold(left_char), fold(right_char))
        } else {
            (left_char, right_char)
        };
        if left_char != right_char {
            answer = i64::from(left_char) - i64::from(right_char);
            break;
        }
        if left_char == 0 {
            break;
        }
    }
    ctx.finish(answer as u64)
}

/// Handles `SHLWAPI.dll!StrCmpA`.
pub fn handle_str_cmp_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, false, false, false, "StrCmpA")
}
/// Handles `SHLWAPI.dll!StrCmpIA`.
pub fn handle_str_cmp_i_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, false, true, false, "StrCmpIA")
}
/// Handles `SHLWAPI.dll!StrCmpIW`.
pub fn handle_str_cmp_i_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, true, true, false, "StrCmpIW")
}
/// Handles `SHLWAPI.dll!StrCmpNA`.
pub fn handle_str_cmp_n_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, false, false, true, "StrCmpNA")
}
/// Handles `SHLWAPI.dll!StrCmpNIA`.
pub fn handle_str_cmp_n_i_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, false, true, true, "StrCmpNIA")
}
/// Handles `SHLWAPI.dll!StrCmpNIW`.
pub fn handle_str_cmp_n_i_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, true, true, true, "StrCmpNIW")
}
/// Handles `SHLWAPI.dll!StrCmpNW`.
pub fn handle_str_cmp_n_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, true, false, true, "StrCmpNW")
}
/// Handles `SHLWAPI.dll!StrCmpW`.
pub fn handle_str_cmp_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_cmp(ctx, true, false, false, "StrCmpW")
}

/// `LPWSTR StrStrIW` / `LPSTR StrStrIA` — first case-insensitive occurrence of
/// `pszSrch` in `pszFirst`.
///
/// An empty needle matches at `pszFirst`, as on Windows. No match — or either
/// pointer NULL — answers NULL.
fn str_str_i(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let haystack_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    let needle_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    if haystack_va == 0 || needle_va == 0 {
        return ctx.finish(0);
    }
    let haystack = read_path(engine, haystack_va, wide, api_name)?;
    let needle = read_path(engine, needle_va, wide, api_name)?;
    let match_at = if needle.is_empty() {
        Some(0)
    } else {
        haystack.windows(needle.len()).position(|window| {
            window
                .iter()
                .zip(&needle)
                .all(|(left, right)| fold(*left) == fold(*right))
        })
    };
    let answer = match_at.map_or(0, |offset| unit_address(haystack_va, offset, wide));
    ctx.finish(answer)
}

/// `LPWSTR PathAddBackslashW` / `LPSTR PathAddBackslashA` — append a `\` if the
/// path does not already end in one, in place, and return a pointer to the
/// terminating NUL.
///
/// A path that already ends in a separator answers a pointer to its NUL
/// unchanged, and the empty path is left alone. `NULL` answers `NULL`.
fn path_add_backslash(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let mut units = read_path(engine, path_va, wide, api_name)?;
    if units.is_empty() || units.last().is_some_and(|unit| is_separator(*unit)) {
        return ctx.finish(unit_address(path_va, units.len(), wide));
    }
    units.push(u16::from(b'\\'));
    write_path(engine, path_va, wide, MAX_PATH, &units)?;
    ctx.finish(unit_address(path_va, units.len(), wide))
}

/// `BOOL PathAppendW` / `BOOL PathAppendA` — append `pszMore` to the directory
/// in `pszPath`, in place.
///
/// A UNC or drive-qualified `pszMore` replaces the destination outright;
/// otherwise its leading separators are dropped and the two are joined with
/// exactly one. Wine's shell32 appends `\AppData\Roaming` to the profile this
/// way. Nothing is
/// resolved — `.` and `..` stay as written, which is `PathCanonicalize*`'s job.
/// A result that does not fit `MAX_PATH` leaves the destination untouched and
/// answers FALSE, as on Windows.
fn path_append(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    let more_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    if path_va == 0 || more_va == 0 {
        return ctx.finish(0);
    }
    let path = read_path(engine, path_va, wide, api_name)?;
    let more = read_path(engine, more_va, wide, api_name)?;
    let separators = more.iter().take_while(|unit| is_separator(**unit)).count();
    // A UNC path starts with exactly two.
    let absolute = separators == 2 || more.get(1) == Some(&u16::from(b':'));
    let more = more
        .get(if absolute { 0 } else { separators }..)
        .unwrap_or_default();
    if more.is_empty() {
        return ctx.finish(1);
    }
    let combined: Vec<u16> = if absolute {
        more.to_vec()
    } else {
        let body = path
            .iter()
            .rposition(|unit| !is_separator(*unit))
            .map_or(0, |index| index + 1);
        let mut joined = path[..body].to_vec();
        if !joined.is_empty() {
            joined.push(u16::from(b'\\'));
        }
        joined.extend_from_slice(more);
        joined
    };
    if combined.len() >= MAX_PATH {
        return ctx.finish(0);
    }
    write_path(engine, path_va, wide, MAX_PATH, &combined)?;
    ctx.finish(1)
}

/// `LPWSTR PathRemoveBackslashW` / `LPSTR PathRemoveBackslashA` — drop the one
/// trailing separator, in place, and return a pointer to the terminating NUL.
///
/// One, not all: `C:\` becomes `C:` — the same documented quirk
/// `PathRemoveFileSpec*` keeps for its root.
fn path_remove_backslash(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let Some(last) = units.len().checked_sub(1) else {
        return ctx.finish(path_va);
    };
    if !is_separator(units[last]) {
        return ctx.finish(unit_address(path_va, units.len(), wide));
    }
    write_path(engine, path_va, wide, MAX_PATH, &units[..last])?;
    ctx.finish(unit_address(path_va, last, wide))
}

/// `void PathStripPathW` / `void PathStripPathA` — reduce a fully qualified
/// path to its last component, in place.
///
/// The name is moved to the front of the same buffer; a path that is already
/// bare is left where it is.
fn path_strip_path(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let start = units
        .iter()
        .rposition(|unit| is_separator(*unit))
        .map_or(0, |index| index + 1);
    if start == 0 {
        return ctx.finish(0);
    }
    write_path(engine, path_va, wide, MAX_PATH, &units[start..])?;
    ctx.finish(0)
}

/// `PathMatchSpec`'s `*.*` — the one spec that is not a plain glob.
const MATCH_ANY_NAME: [u16; 3] = [b'*' as u16, b'.' as u16, b'*' as u16];

/// Glob-match one pattern against `path`: `*` any run of units, `?` exactly
/// one, everything else literal and ASCII case-insensitive.
///
/// Backtracking rather than recursion, so a pathological spec cannot grow the
/// stack: the remembered `*` position is the only state a retry needs.
#[must_use]
fn glob_matches(path: &[u16], pattern: &[u16]) -> bool {
    let mut path_at = 0;
    let mut pattern_at = 0;
    let mut star: Option<usize> = None;
    let mut star_path_at = 0;
    while path_at < path.len() {
        match pattern.get(pattern_at) {
            Some(&unit) if unit == u16::from(b'?') || fold(unit) == fold(path[path_at]) => {
                pattern_at += 1;
                path_at += 1;
            }
            Some(&unit) if unit == u16::from(b'*') => {
                star = Some(pattern_at);
                star_path_at = path_at;
                pattern_at += 1;
            }
            _ => match star {
                Some(star_at) => {
                    pattern_at = star_at + 1;
                    star_path_at += 1;
                    path_at = star_path_at;
                }
                None => return false,
            },
        }
    }
    while pattern
        .get(pattern_at)
        .is_some_and(|unit| *unit == u16::from(b'*'))
    {
        pattern_at += 1;
    }
    pattern_at == pattern.len()
}

/// `BOOL PathMatchSpec(path, spec)`.
///
/// A spec is a `;`-separated list of patterns and the call succeeds on any of
/// them; `*.*` is special-cased to mean "any name at all", which is how a
/// caller writes "every file" without also requiring a dot in the name.
#[must_use]
fn path_matches_spec(path: &[u16], spec: &[u16]) -> bool {
    spec.split(|unit| *unit == u16::from(b';'))
        .filter(|pattern| !pattern.is_empty())
        .any(|pattern| pattern == MATCH_ANY_NAME || glob_matches(path, pattern))
}

/// `BOOL PathMatchSpec*` — the shared body.
fn path_match_spec(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    let spec_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    if path_va == 0 || spec_va == 0 {
        return ctx.finish(0);
    }
    let path = read_path(engine, path_va, wide, api_name)?;
    let spec = read_path(engine, spec_va, wide, api_name)?;
    ctx.finish(u64::from(path_matches_spec(&path, &spec)))
}

/// Handles `SHLWAPI.dll!PathMatchSpecA`.
pub fn handle_path_match_spec_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_match_spec(ctx, false, "PathMatchSpecA")
}

/// Handles `SHLWAPI.dll!PathMatchSpecW`.
pub fn handle_path_match_spec_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_match_spec(ctx, true, "PathMatchSpecW")
}

/// `BOOL PathIsRelativeW` / `BOOL PathIsRelativeA` — TRUE when the path is not
/// absolute, i.e. has neither a drive prefix nor a leading separator.
///
/// Windows counts the empty path as relative; `NULL` answers TRUE as well,
/// which is what Wine's `kernelbase` does.
fn path_is_relative(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(1);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let absolute = units.first().is_some_and(|unit| is_separator(*unit))
        || units.get(1) == Some(&u16::from(b':'));
    ctx.finish(u64::from(!absolute))
}

/// `BOOL PathIsFileSpec*` — a name alone, without a drive or a separator.
fn path_is_file_spec(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let elsewhere = |unit: &u16| *unit == u16::from(b'\\') || *unit == u16::from(b':');
    ctx.finish(u64::from(!units.iter().any(elsewhere)))
}

/// Which of the `PathIsUNC*` predicates a call is.
///
/// The family differs only in how much of the `\\server\share` form it
/// requires, so one reader answers all three.
#[derive(Clone, Copy)]
enum UncForm {
    /// `PathIsUNC*` — `\\server\share` or any deeper `\\`-rooted path,
    /// but not the `\\?\` / `\\.\` device prefixes.
    Unc,
    /// `PathIsUNCServer*` — exactly `\\server`, with nothing after it.
    Server,
    /// `PathIsUNCServerShare*` — exactly `\\server\share`.
    ServerShare,
}

/// The components after a leading `\\`, as `(server, share)`; `None` when the
/// path does not start with the UNC prefix.
fn unc_components(units: &[u16]) -> Option<(Vec<u16>, Vec<u16>)> {
    let first = units.first()?;
    let second = units.get(1)?;
    if !is_separator(*first) || !is_separator(*second) {
        return None;
    }
    let rest: Vec<u16> = units.get(2..)?.to_vec();
    let mut parts = rest.split(|unit| is_separator(*unit));
    let server = parts.next().unwrap_or(&[]).to_vec();
    let share = parts.next().unwrap_or(&[]).to_vec();
    Some((server, share))
}

/// `BOOL PathIsUNC*` / `PathIsUNCServer*` / `PathIsUNCServerShare*`.
///
/// The device prefixes `\\?\` and `\\.\` are not UNC server names — Wine's
/// `kernelbase` rejects them explicitly — and a bare `\\` names no server.
fn path_is_unc(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    form: UncForm,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let Some((server, share)) = unc_components(&units) else {
        return ctx.finish(0);
    };
    if server.is_empty() || server == [u16::from(b'?')] || server == [u16::from(b'.')] {
        return ctx.finish(0);
    }
    let answer = match form {
        UncForm::Unc => true,
        UncForm::Server => share.is_empty() && units.len() == server.len().saturating_add(2),
        UncForm::ServerShare => {
            !share.is_empty()
                && units.len() == server.len().saturating_add(share.len()).saturating_add(3)
        }
    };
    ctx.finish(u64::from(answer))
}

/// `BOOL PathIsUNCA`.
fn handle_path_is_unc_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_unc(ctx, false, UncForm::Unc, "PathIsUNCA")
}

/// `BOOL PathIsUNCW`.
fn handle_path_is_unc_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_unc(ctx, true, UncForm::Unc, "PathIsUNCW")
}

/// `BOOL PathIsUNCServerA`.
fn handle_path_is_unc_server_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_unc(ctx, false, UncForm::Server, "PathIsUNCServerA")
}

/// `BOOL PathIsUNCServerW`.
fn handle_path_is_unc_server_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_unc(ctx, true, UncForm::Server, "PathIsUNCServerW")
}

/// `BOOL PathIsUNCServerShareA`.
fn handle_path_is_unc_server_share_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_unc(ctx, false, UncForm::ServerShare, "PathIsUNCServerShareA")
}

/// `BOOL PathIsUNCServerShareW`.
fn handle_path_is_unc_server_share_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_unc(ctx, true, UncForm::ServerShare, "PathIsUNCServerShareW")
}

/// `BOOL PathFileExists*` — TRUE when the path names an existing file or
/// directory in the bottle.
///
/// The answer comes from the VFS: a guest path that maps outside every volume
/// (a registry-only name, an unmapped drive) does not exist. Unlike
/// `GetFileAttributes*` this reports no error code of its own — the caller
/// asked a yes/no question.
fn path_file_exists(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let path = String::from_utf16_lossy(&units);
    let exists = crate::vfs::guest_path_to_host(&state.file_io.volumes, &path)
        .is_some_and(|map| map.host.exists());
    ctx.finish(u64::from(exists))
}

/// `BOOL PathIsDirectory*` — TRUE when the path names an existing directory in
/// the bottle.
fn path_is_directory(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let path_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    if path_va == 0 {
        return ctx.finish(0);
    }
    let units = read_path(engine, path_va, wide, api_name)?;
    let path = String::from_utf16_lossy(&units);
    let is_dir = crate::vfs::guest_path_to_host(&state.file_io.volumes, &path)
        .is_some_and(|map| map.host.is_dir());
    ctx.finish(u64::from(is_dir))
}

/// Handles `SHLWAPI.dll!PathAddBackslashA`.
pub fn handle_path_add_backslash_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_add_backslash(ctx, false, "PathAddBackslashA")
}
/// Handles `SHLWAPI.dll!PathAddBackslashW`.
pub fn handle_path_add_backslash_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_add_backslash(ctx, true, "PathAddBackslashW")
}
/// Handles `SHLWAPI.dll!PathAppendA`.
pub fn handle_path_append_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_append(ctx, false, "PathAppendA")
}
/// Handles `SHLWAPI.dll!PathAppendW`.
pub fn handle_path_append_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_append(ctx, true, "PathAppendW")
}
/// Handles `SHLWAPI.dll!PathCombineA`.
pub fn handle_path_combine_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_combine(ctx, false, "PathCombineA")
}
/// Handles `SHLWAPI.dll!PathCombineW`.
pub fn handle_path_combine_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_combine(ctx, true, "PathCombineW")
}
/// Handles `SHLWAPI.dll!PathFileExistsA`.
pub fn handle_path_file_exists_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_file_exists(ctx, false, "PathFileExistsA")
}
/// Handles `SHLWAPI.dll!PathFileExistsW`.
pub fn handle_path_file_exists_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_file_exists(ctx, true, "PathFileExistsW")
}
/// Handles `SHLWAPI.dll!PathFindFileNameA`.
pub fn handle_path_find_file_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_find_file_name(ctx, false, "PathFindFileNameA")
}
/// Handles `SHLWAPI.dll!PathFindFileNameW`.
pub fn handle_path_find_file_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_find_file_name(ctx, true, "PathFindFileNameW")
}
/// Handles `SHLWAPI.dll!PathFindExtensionA`.
pub fn handle_path_find_extension_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_find_extension(ctx, false, "PathFindExtensionA")
}
/// Handles `SHLWAPI.dll!PathFindExtensionW`.
pub fn handle_path_find_extension_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_find_extension(ctx, true, "PathFindExtensionW")
}
/// Handles `SHLWAPI.dll!PathIsDirectoryA`.
pub fn handle_path_is_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_directory(ctx, false, "PathIsDirectoryA")
}
/// Handles `SHLWAPI.dll!PathIsDirectoryW`.
pub fn handle_path_is_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_directory(ctx, true, "PathIsDirectoryW")
}
/// Handles `SHLWAPI.dll!PathIsFileSpecA`.
pub fn handle_path_is_file_spec_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_file_spec(ctx, false, "PathIsFileSpecA")
}
/// Handles `SHLWAPI.dll!PathIsFileSpecW`.
pub fn handle_path_is_file_spec_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_file_spec(ctx, true, "PathIsFileSpecW")
}
/// Handles `SHLWAPI.dll!PathIsRelativeA`.
pub fn handle_path_is_relative_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_relative(ctx, false, "PathIsRelativeA")
}
/// Handles `SHLWAPI.dll!PathIsRelativeW`.
pub fn handle_path_is_relative_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_is_relative(ctx, true, "PathIsRelativeW")
}
/// Handles `SHLWAPI.dll!PathRemoveBackslashA`.
pub fn handle_path_remove_backslash_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_remove_backslash(ctx, false, "PathRemoveBackslashA")
}
/// Handles `SHLWAPI.dll!PathRemoveBackslashW`.
pub fn handle_path_remove_backslash_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_remove_backslash(ctx, true, "PathRemoveBackslashW")
}
/// Handles `SHLWAPI.dll!PathRemoveFileSpecA`.
pub fn handle_path_remove_file_spec_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_remove_file_spec(ctx, false, "PathRemoveFileSpecA")
}
/// Handles `SHLWAPI.dll!PathRemoveFileSpecW`.
pub fn handle_path_remove_file_spec_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_remove_file_spec(ctx, true, "PathRemoveFileSpecW")
}
/// Handles `SHLWAPI.dll!PathStripPathA`.
pub fn handle_path_strip_path_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_strip_path(ctx, false, "PathStripPathA")
}
/// Handles `SHLWAPI.dll!PathStripPathW`.
pub fn handle_path_strip_path_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    path_strip_path(ctx, true, "PathStripPathW")
}
/// Handles `SHLWAPI.dll!StrStrIA`.
pub fn handle_str_str_i_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_str_i(ctx, false, "StrStrIA")
}
/// Handles `SHLWAPI.dll!StrStrIW`.
pub fn handle_str_str_i_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    str_str_i(ctx, true, "StrStrIW")
}

/// The `PathMatchSpec` matcher and its handler, without the guest plumbing the
/// rest of the module needs.
#[cfg(test)]
mod match_spec_tests {
    use super::{MAX_PATH, path_append, path_matches_spec, read_path, url_answers, write_path};
    use crate::HandlerContext;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn matches(path: &str, spec: &str) -> bool {
        path_matches_spec(&units(path), &units(spec))
    }

    #[test]
    fn star_and_question_mark_are_globs() {
        assert!(matches("report.txt", "*.txt"));
        assert!(!matches("report.txt", "*.log"));
        assert!(matches("a.txt", "?.txt"));
        assert!(!matches("ab.txt", "?.txt"));
        assert!(matches("anything", "*"));
    }

    #[test]
    fn matching_is_case_insensitive() {
        assert!(matches("README.TXT", "*.txt"));
        assert!(matches("readme.txt", "*.TXT"));
    }

    /// `*.*` means "any name", including one with no dot at all — the single
    /// place the spec is not a plain glob.
    #[test]
    fn star_dot_star_matches_a_name_without_a_dot() {
        assert!(matches("Makefile", "*.*"));
        assert!(matches("a.txt", "*.*"));
    }

    #[test]
    fn a_semicolon_list_takes_any_of_its_patterns() {
        assert!(matches("a.tmp", "*.log;*.tmp"));
        assert!(!matches("a.dat", "*.log;*.tmp"));
        // An empty spec, and an empty item inside one, match nothing.
        assert!(!matches("a.txt", ""));
        assert!(!matches("a.txt", ";;"));
    }

    /// The handler reads two guest strings and answers a `BOOL`.
    #[test]
    fn handler_reads_both_arguments() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        const PATH_VA: u64 = 0x4000;
        const SPEC_VA: u64 = 0x5000;
        let mut buffer = Vec::new();
        for unit in "notes.md".encode_utf16() {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        engine.mem_write(PATH_VA, &buffer).expect("write path");
        buffer.clear();
        for unit in "*.md".encode_utf16() {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        engine.mem_write(SPEC_VA, &buffer).expect("write spec");

        engine.write_rcx(PATH_VA).ok();
        engine.write_rdx(SPEC_VA).ok();
        // Through the module's own table, so a missing row fails here too.
        let result = super::dispatch_shlwapi(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
            "PathMatchSpecW",
        )
        .expect("PathMatchSpecW dispatch")
        .expect("the export is in the soft table");
        assert_eq!(result.return_value, 1);
        assert_eq!(
            read_path(&mut engine, PATH_VA, true, "probe").expect("read back"),
            units("notes.md")
        );
    }

    #[test]
    fn path_append_joins_with_one_separator() {
        const PATH_VA: u64 = 0x3000;
        const MORE_VA: u64 = 0x3400;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        for (path, more, expected) in [
            (r"C:\a", "b", r"C:\a\b"),
            (r"C:\a\", r"\b", r"C:\a\b"),
            (r"C:\a", r"D:\b", r"D:\b"),
            (r"C:\a", r"\\host\share", r"\\host\share"),
            (r"C:\a", "", r"C:\a"),
            ("", "b", "b"),
        ] {
            write_path(&mut engine, PATH_VA, true, MAX_PATH, &units(path)).expect("path");
            write_path(&mut engine, MORE_VA, true, MAX_PATH, &units(more)).expect("more");
            engine.write_rcx(PATH_VA).expect("rcx");
            engine.write_rdx(MORE_VA).expect("rdx");
            let result = path_append(
                &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
                true,
                "PathAppendW",
            )
            .expect("PathAppendW");
            assert_eq!(result.return_value, 1);
            assert_eq!(
                read_path(&mut engine, PATH_VA, true, "probe").expect("read back"),
                units(expected),
                "{path} + {more}"
            );
        }
    }

    #[test]
    fn url_is_answers_by_scheme_and_shape() {
        assert!(url_answers("https://a/b?c", 0));
        assert!(url_answers("https://a/b?c", 6));
        assert!(url_answers("https://a/", 5));
        assert!(url_answers("file:///C:/a", 3));
        assert!(url_answers("mailto:a", 1));
        assert!(
            !url_answers(r"C:\Windows\cmd.exe", 0),
            "a drive is no scheme"
        );
        assert!(!url_answers("cmd", 0));
    }
}
