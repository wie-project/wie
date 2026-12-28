//! `kernel32` profile APIs — the `.ini` reader and writer.
//!
//! Wine's PE `shell32.dll` reads its folder defaults out of the profile files
//! the same way the real shell does, so the shell layer needs a `.ini` reader
//! on the OS boundary. The file is resolved through the VFS like any other
//! guest path: an `.ini` inside the bottle is read, one outside every volume
//! does not exist and yields the caller's default.
//!
//! [`handle_get_private_profile_section_w`] and its A sibling walk a whole
//! section rather than one key: Wine's PE `msacm32.dll` and `avifil32.dll`
//! enumerate their driver sections from `DllMain`.
//!
//! Left out, and documented rather than faked: the registry-backed form
//! (`lpFileName == NULL`, which on NT maps through `IniFileMapping`), which
//! reads as a missing file and therefore yields the caller's default.

use super::{
    Context, ERROR_INVALID_PARAMETER, HandlerContext, Result, WinApiHandlerResult, WinApiState,
};
use crate::guest_string::{read_arg_string, write_out_string};
use crate::kernel32::{ERROR_INSUFFICIENT_BUFFER, ERROR_PATH_NOT_FOUND, resolve_full_windows_path};
use crate::win64_args::arg;

/// Section name of an `.ini` header line, if `line` is one.
fn ini_section_name(line: &str) -> Option<&str> {
    let (name, _) = line.strip_prefix('[')?.split_once(']')?;
    Some(name.trim())
}

/// Every `key=value` pair of `[app]`, in document order.
///
/// Windows semantics kept: section names and keys compare case-insensitively,
/// and spaces around the key and value are not part of either. A `;` at the
/// start of a line is a comment. The key keeps the spelling the document uses.
#[must_use]
fn ini_section_pairs(text: &str, app: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if let Some(name) = ini_section_name(line) {
            in_section = name.eq_ignore_ascii_case(app);
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        // A quoted value carries its spaces and `;`; the quotes themselves do
        // not.
        let value = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(value);
        pairs.push((name.trim().to_owned(), value.to_owned()));
    }
    pairs
}

/// Read `[app] key=value` out of an `.ini` document.
///
/// The first match wins; nothing is returned for a missing section or a
/// missing key.
#[must_use]
fn ini_lookup(text: &str, app: &str, key: &str) -> Option<String> {
    ini_section_pairs(text, app)
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
}

/// Apply one `WritePrivateProfileString` edit to an `.ini` document.
///
/// `key == None` deletes `app` entirely (header included); `value == None`
/// deletes one key. Otherwise the key is replaced in place, or appended to the
/// end of its section, which is created when the document has none. Lines that
/// are neither the edited key nor an `[app]` header are preserved verbatim, so
/// comments and unrelated sections survive the round trip.
#[must_use]
fn update_ini(text: &str, app: &str, key: Option<&str>, value: Option<&str>) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut section_seen = false;
    let mut written = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(name) = ini_section_name(trimmed) {
            if in_section && !written {
                if let (Some(key), Some(value)) = (key, value) {
                    out.push(format!("{key}={value}"));
                }
                written = true;
            }
            in_section = name.eq_ignore_ascii_case(app);
            if in_section {
                section_seen = true;
                // A deleted section loses its header, not just its pairs.
                if key.is_none() {
                    continue;
                }
            }
            out.push(line.to_owned());
            continue;
        }
        if in_section {
            if let Some((name, _)) = trimmed.split_once('=')
                && let Some(key) = key
                && name.trim().eq_ignore_ascii_case(key)
            {
                if let Some(value) = value {
                    out.push(format!("{}={value}", name.trim()));
                }
                written = true;
                continue;
            }
            if key.is_none() {
                continue;
            }
        }
        out.push(line.to_owned());
    }

    if let (Some(key), Some(value)) = (key, value) {
        if !section_seen {
            if !out.is_empty() {
                out.push(String::new());
            }
            out.push(format!("[{app}]"));
        }
        if !written {
            out.push(format!("{key}={value}"));
        }
    }

    if out.is_empty() {
        return String::new();
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

/// Text of the `.ini` at guest path `file`, resolved through the VFS.
///
/// An `.ini` the guest writes is ANSI; UTF-8 is accepted as a superset, and a
/// cp1252 profile decodes to the same characters either way.
fn read_profile_text(state: &WinApiState, file: &str) -> Option<String> {
    if file.is_empty() {
        return None;
    }
    let full = resolve_full_windows_path(&state.file_io.cwd_utf8(), file);
    let map = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full)?;
    let bytes = std::fs::read(&map.host).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The value `GetPrivateProfileString*` answers for one call: the key's value
/// when the `.ini` names one, otherwise the caller's default.
pub(crate) fn profile_value(
    state: &WinApiState,
    app: &str,
    key: &str,
    default: &str,
    file: &str,
) -> String {
    if app.is_empty() || key.is_empty() {
        return default.to_owned();
    }
    read_profile_text(state, file)
        .and_then(|text| ini_lookup(&text, app, key))
        .unwrap_or_else(|| default.to_owned())
}

/// The encoded `key=value` lines of `[app]`, one buffer entry per line, each
/// already carrying its own NUL terminator.
///
/// A and W differ only in the encoding of one character: [`profile_section_lines`]
/// is the single place that decides, so both handlers fit and report the same
/// character counts.
fn profile_section_lines(state: &WinApiState, app: &str, file: &str, wide: bool) -> Vec<Vec<u8>> {
    let pairs = read_profile_text(state, file)
        .map(|text| ini_section_pairs(&text, app))
        .unwrap_or_default();
    let mut lines = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        let line = format!("{key}={value}");
        let mut units: Vec<u16> = line.encode_utf16().collect();
        units.push(0);
        if wide {
            lines.push(crate::guest_string::utf16_units_to_le(&units));
        } else {
            let mut bytes = crate::vfs::encode_acp(&line);
            bytes.push(0);
            lines.push(bytes);
        }
    }
    lines
}

/// Shared body of `GetPrivateProfileSectionA` / `GetPrivateProfileSectionW`.
///
/// The buffer takes `key=value` strings back to back, each NUL-terminated and
/// the whole run closed by a second NUL; the return value counts the characters
/// copied, excluding that final NUL. A buffer too small for every pair takes as
/// many complete lines as fit and reports `nSize - 2`, which is the documented
/// truncation contract.
fn get_private_profile_section(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let app_va = engine.read_rcx()?;
    let buffer_va = engine.read_rdx()?;
    let size = engine.read_r8()? & 0xffff_ffff;
    let file_va = engine.read_r9()?;

    let app = read_arg_string(engine, app_va, wide)
        .with_context(|| format!("{api} failed to read lpAppName"))?;
    let file = read_arg_string(engine, file_va, wide)
        .with_context(|| format!("{api} failed to read lpFileName"))?;
    if buffer_va == 0 || size == 0 {
        return ctx.finish(0);
    }

    // One "character" is two bytes for the W form and one for the A form.
    let unit_bytes = if wide { 2_u64 } else { 1 };
    let lines = profile_section_lines(ctx.state, &app, &file, wide);
    let mut payload: Vec<u8> = Vec::new();
    let mut characters = 0_u64;
    let mut complete = true;
    for line in &lines {
        let line_characters = u64::try_from(line.len()).unwrap_or(0) / unit_bytes;
        // The final terminator needs one character of its own.
        if characters.saturating_add(line_characters).saturating_add(1) > size {
            complete = false;
            break;
        }
        characters = characters.saturating_add(line_characters);
        payload.extend_from_slice(line);
    }
    payload.extend(std::iter::repeat_n(
        0_u8,
        usize::try_from(unit_bytes).unwrap_or(1),
    ));

    engine
        .mem_write(buffer_va, &payload)
        .with_context(|| format!("{api} failed to write lpReturnedString"))?;
    if complete {
        ctx.last_error().set_process_last_error(0);
        return ctx.finish(characters);
    }
    // `nSize - 2`: the truncated buffer ends in the NUL of its last whole line
    // plus the closing NUL, so Windows reports the size minus that pair.
    ctx.last_error()
        .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
    ctx.finish(size.saturating_sub(2))
}

/// Handles `KERNEL32.dll!GetPrivateProfileSectionW`.
pub fn handle_get_private_profile_section_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_private_profile_section(ctx, true, "GetPrivateProfileSectionW")
}

/// Handles `KERNEL32.dll!GetPrivateProfileSectionA`.
pub fn handle_get_private_profile_section_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_private_profile_section(ctx, false, "GetPrivateProfileSectionA")
}

/// Handles `KERNEL32.dll!WritePrivateProfileStringW`.
///
/// `lpKeyName == NULL` deletes the whole section and an empty `lpString`
/// deletes the key, both as documented. The edited document is rewritten
/// through the VFS; a file outside every volume fails rather than silently
/// dropping the write.
pub fn handle_write_private_profile_string_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let app_va = engine.read_rcx()?;
    let key_va = engine.read_rdx()?;
    let value_va = engine.read_r8()?;
    let file_va = engine.read_r9()?;

    let app = read_arg_string(engine, app_va, true)
        .context("WritePrivateProfileStringW failed to read lpAppName")?;
    let key = if key_va == 0 {
        None
    } else {
        Some(
            read_arg_string(engine, key_va, true)
                .context("WritePrivateProfileStringW failed to read lpKeyName")?,
        )
    };
    let value = if value_va == 0 {
        None
    } else {
        Some(
            read_arg_string(engine, value_va, true)
                .context("WritePrivateProfileStringW failed to read lpString")?,
        )
    };
    let file = read_arg_string(engine, file_va, true)
        .context("WritePrivateProfileStringW failed to read lpFileName")?;

    // A NULL key with a NULL value has nothing to edit; Windows fails it.
    if app.is_empty() || file.is_empty() || (key.is_none() && value.is_none()) {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // An empty string deletes the key, so it becomes "no value".
    let delete_key = value.as_deref() == Some("");
    let key = key.as_deref();
    let value = if delete_key { None } else { value.as_deref() };

    state.file_io.sync_volumes();
    let full = resolve_full_windows_path(&state.file_io.cwd_utf8(), &file);
    let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full) else {
        ctx.last_error()
            .set_process_last_error(ERROR_PATH_NOT_FOUND);
        return ctx.finish(0);
    };
    let existing = read_profile_text(state, &file).unwrap_or_default();
    let text = update_ini(&existing, &app, key, value);
    let written = crate::vfs::create_host_file(&map.host)
        .and_then(|()| crate::vfs::host_write_at(&map.host, 0, text.as_bytes()));
    if written.is_err() {
        ctx.last_error()
            .set_process_last_error(ERROR_PATH_NOT_FOUND);
        return ctx.finish(0);
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Shared body of `GetPrivateProfileStringA` / `GetPrivateProfileStringW`.
fn get_private_profile_string(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    win_ini: bool,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let app_va = engine.read_rcx()?;
    let key_va = engine.read_rdx()?;
    let default_va = engine.read_r8()?;
    let buffer_va = engine.read_r9()?;
    let size = arg(engine, 4)?;
    let file_va = if win_ini { 0 } else { arg(engine, 5)? };

    let app = read_arg_string(engine, app_va, wide)
        .with_context(|| format!("{api} failed to read lpAppName"))?;
    let key = read_arg_string(engine, key_va, wide)
        .with_context(|| format!("{api} failed to read lpKeyName"))?;
    let default = read_arg_string(engine, default_va, wide)
        .with_context(|| format!("{api} failed to read lpDefault"))?;
    let file = if win_ini {
        "C:\\Windows\\win.ini".to_owned()
    } else if file_va == 0 {
        String::new()
    } else {
        read_arg_string(engine, file_va, wide)
            .with_context(|| format!("{api} failed to read lpFileName"))?
    };

    let value = profile_value(state, &app, &key, &default, &file);
    if buffer_va == 0 || size == 0 {
        return ctx.finish(0);
    }
    let copied = write_out_string(engine, buffer_va, size, &value, wide)?;
    ctx.finish(copied)
}

/// Handles `KERNEL32.dll!GetPrivateProfileStringW`.
pub fn handle_get_private_profile_string_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_private_profile_string(ctx, true, false, "GetPrivateProfileStringW")
}

/// Handles `KERNEL32.dll!GetPrivateProfileStringA`.
pub fn handle_get_private_profile_string_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_private_profile_string(ctx, false, false, "GetPrivateProfileStringA")
}

/// Handles `KERNEL32.dll!GetProfileStringW`: the same on `win.ini`.
pub fn handle_get_profile_string_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_private_profile_string(ctx, true, true, "GetProfileStringW")
}

/// Handles `KERNEL32.dll!GetProfileStringA`.
pub fn handle_get_profile_string_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_private_profile_string(ctx, false, true, "GetProfileStringA")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::vfs::VolumeConfig;
    use wie_cpu::{CpuEngine, IcedCpu};

    /// Guest addresses used by the handler tests.
    const APP_VA: u64 = 0x3000;
    const FILE_VA: u64 = 0x4000;
    const BUFFER_VA: u64 = 0x5000;
    const STRING_VA: u64 = 0x8000;

    fn temp_bottle(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("wie-ini-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle");
        root
    }

    fn write_wide(engine: &mut IcedCpu, address: u64, text: &str) {
        let mut bytes = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        engine
            .mem_write(address, &bytes)
            .expect("write wide string");
    }

    fn write_regs(engine: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        engine.write_rcx(rcx).ok();
        engine.write_rdx(rdx).ok();
        engine.write_r8(r8).ok();
        engine.write_r9(r9).ok();
    }

    fn read_bytes(engine: &mut IcedCpu, address: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        engine.mem_read(address, &mut bytes).expect("read buffer");
        bytes
    }

    /// The wide units of a buffer as text, splitting on the NULs and dropping
    /// the empty tail the double terminator leaves.
    fn wide_lines(engine: &mut IcedCpu, address: u64, units: usize) -> Vec<String> {
        let bytes = read_bytes(engine, address, units.saturating_mul(2));
        let mut lines = Vec::new();
        let mut current = Vec::new();
        for pair in bytes.as_chunks::<2>().0 {
            let unit = u16::from_le_bytes(*pair);
            if unit == 0 {
                lines.push(String::from_utf16_lossy(&current));
                current.clear();
            } else {
                current.push(unit);
            }
        }
        if !current.is_empty() {
            lines.push(String::from_utf16_lossy(&current));
        }
        lines
    }

    #[test]
    fn ini_section_pairs_keeps_document_order_and_comments_out() {
        let text = "; a comment\n[Drivers]\nwav=1\n; mid\nmid = 2 \n[Other]\nx=9\n";
        assert_eq!(
            ini_section_pairs(text, "drivers"),
            vec![
                ("wav".to_owned(), "1".to_owned()),
                ("mid".to_owned(), "2".to_owned()),
            ]
        );
        assert!(ini_section_pairs(text, "missing").is_empty());
    }

    #[test]
    fn ini_lookup_strips_surrounding_quotes() {
        let text = "[App]\npath=\"C:\\My Files\\x\"\n";
        assert_eq!(
            ini_lookup(text, "app", "PATH"),
            Some(r"C:\My Files\x".to_owned())
        );
    }

    #[test]
    fn update_ini_replaces_appends_and_deletes() {
        let text = "[App]\nkey=old\nother=1\n[Next]\nk=v\n";
        // Replace in place, keeping every other line.
        assert_eq!(
            update_ini(text, "App", Some("key"), Some("new")),
            "[App]\nkey=new\nother=1\n[Next]\nk=v\n"
        );
        // A key the section does not have is appended to that section, not to
        // the end of the file.
        assert_eq!(
            update_ini(text, "App", Some("added"), Some("2")),
            "[App]\nkey=old\nother=1\nadded=2\n[Next]\nk=v\n"
        );
        // A missing section is created at the end.
        assert_eq!(
            update_ini(text, "Fresh", Some("k"), Some("v")),
            "[App]\nkey=old\nother=1\n[Next]\nk=v\n\n[Fresh]\nk=v\n"
        );
        // A NULL value deletes the key; a NULL key drops the whole section.
        assert_eq!(
            update_ini(text, "App", Some("key"), None),
            "[App]\nother=1\n[Next]\nk=v\n"
        );
        assert_eq!(update_ini(text, "App", None, None), "[Next]\nk=v\n");
    }

    #[test]
    fn get_private_profile_section_w_returns_double_nul_pairs() {
        let root = temp_bottle("section-w");
        std::fs::write(
            root.join("drive_c").join("app.ini"),
            "[Drivers]\r\nwav=1\r\nmid=2\r\n[Other]\r\nx=9\r\n",
        )
        .expect("seed ini");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root),
            drive_d_root: None,
        };
        write_wide(&mut engine, APP_VA, "Drivers");
        write_wide(&mut engine, FILE_VA, r"C:\app.ini");
        write_regs(&mut engine, APP_VA, BUFFER_VA, 256, FILE_VA);

        let result = crate::kernel32::handle_get_private_profile_section_w(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("GetPrivateProfileSectionW");

        // "wav=1\0mid=2\0\0": the count excludes only the extra closing NUL,
        // so each line's own terminator is part of it.
        assert_eq!(result.return_value, 12);
        assert_eq!(
            wide_lines(&mut engine, BUFFER_VA, 13),
            vec!["wav=1".to_owned(), "mid=2".to_owned(), String::new()]
        );
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn get_private_profile_section_w_truncates_to_whole_lines() {
        let root = temp_bottle("section-trunc");
        std::fs::write(
            root.join("drive_c").join("app.ini"),
            "[Drivers]\nwav=1\nmid=2\n",
        )
        .expect("seed ini");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root),
            drive_d_root: None,
        };
        write_wide(&mut engine, APP_VA, "Drivers");
        write_wide(&mut engine, FILE_VA, r"C:\app.ini");
        // Room for "wav=1\0" plus the closing NUL, not for "mid=2".
        write_regs(&mut engine, APP_VA, BUFFER_VA, 7, FILE_VA);

        let result = crate::kernel32::handle_get_private_profile_section_w(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("GetPrivateProfileSectionW");

        assert_eq!(result.return_value, 5, "nSize - 2 is the truncation answer");
        assert_eq!(state.process.last_error, ERROR_INSUFFICIENT_BUFFER);
    }

    #[test]
    fn get_private_profile_section_a_reports_ansi_bytes() {
        let root = temp_bottle("section-a");
        std::fs::write(root.join("drive_c").join("app.ini"), "[Mux]\ndev=0\n").expect("seed ini");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root),
            drive_d_root: None,
        };
        engine
            .mem_write(APP_VA, b"Mux\0")
            .expect("write ANSI app name");
        engine
            .mem_write(FILE_VA, b"C:\\app.ini\0")
            .expect("write ANSI file name");
        write_regs(&mut engine, APP_VA, BUFFER_VA, 64, FILE_VA);

        let result = crate::kernel32::handle_get_private_profile_section_a(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("GetPrivateProfileSectionA");

        // "dev=0\0\0" minus the closing NUL leaves 6 one-byte characters.
        assert_eq!(result.return_value, 6);
        assert_eq!(
            read_bytes(&mut engine, BUFFER_VA, 8),
            b"dev=0\0\0\0".to_vec()
        );
    }

    #[test]
    fn write_private_profile_string_w_persists_through_the_bottle() {
        let root = temp_bottle("write-w");
        let ini = root.join("drive_c").join("app.ini");
        std::fs::write(&ini, "[Drivers]\nwav=1\n").expect("seed ini");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root),
            drive_d_root: None,
        };
        write_wide(&mut engine, APP_VA, "Drivers");
        write_wide(&mut engine, FILE_VA, r"C:\app.ini");
        write_wide(&mut engine, STRING_VA, "2");
        // lpKeyName at STRING_VA + 0x100.
        write_wide(&mut engine, STRING_VA + 0x100, "mid");
        write_regs(&mut engine, APP_VA, STRING_VA + 0x100, STRING_VA, FILE_VA);

        let result = crate::kernel32::handle_write_private_profile_string_w(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("WritePrivateProfileStringW");

        assert_eq!(result.return_value, 1);
        assert_eq!(
            std::fs::read_to_string(&ini).expect("read back"),
            "[Drivers]\nwav=1\nmid=2\n"
        );
    }
}
