//! `kernel32` profile APIs — the `.ini` reader (`GetPrivateProfileString*`).
//!
//! Wine's PE `shell32.dll` reads its folder defaults out of the profile files
//! the same way the real shell does, so the shell layer needs a `.ini` reader
//! on the OS boundary. The file is resolved through the VFS like any other
//! guest path: an `.ini` inside the bottle is read, one outside every volume
//! does not exist and yields the caller's default.
//!
//! Left out, and documented rather than faked: the enumeration forms
//! (`lpAppName == NULL` or `lpKeyName == NULL`), the registry-backed form
//! (`lpFileName == NULL`, which on NT maps through `IniFileMapping`), and the
//! writer. Each of those answers the default value, which is what a caller
//! sees for a missing key.

use super::{Context, HandlerContext, Result, WinApiHandlerResult, WinApiState};
use crate::guest_string::{read_arg_string, write_out_string};
use crate::kernel32::read_stack_u64;

/// Read `[app] key=value` out of an `.ini` document.
///
/// Windows semantics kept: section names and keys compare case-insensitively,
/// the first match wins, and spaces around the key and value are not part of
/// either. A `;` at the start of a line is a comment. Nothing is returned for a
/// missing section or a missing key.
#[must_use]
fn ini_lookup(text: &str, app: &str, key: &str) -> Option<String> {
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
            in_section = name.0.trim().eq_ignore_ascii_case(app);
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case(key) {
            continue;
        }
        let value = value.trim();
        // A quoted value carries its spaces and `;`; the quotes themselves do
        // not.
        let value = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(value);
        return Some(value.to_owned());
    }
    None
}

/// The value `GetPrivateProfileString*` answers for one call: the key's value
/// when the `.ini` names one, otherwise the caller's default.
fn profile_value(state: &WinApiState, app: &str, key: &str, default: &str, file: &str) -> String {
    if app.is_empty() || key.is_empty() || file.is_empty() {
        return default.to_owned();
    }
    let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, file) else {
        return default.to_owned();
    };
    let Ok(bytes) = std::fs::read(&map.host) else {
        return default.to_owned();
    };
    // An `.ini` the guest writes is ANSI; UTF-8 is accepted as a superset so a
    // profile seeded by the host reads the same either way.
    let text = String::from_utf8_lossy(&bytes);
    ini_lookup(&text, app, key).unwrap_or_else(|| default.to_owned())
}

/// Shared body of `GetPrivateProfileStringA` / `GetPrivateProfileStringW`.
fn get_private_profile_string(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let app_va = engine.read_rcx()?;
    let key_va = engine.read_rdx()?;
    let default_va = engine.read_r8()?;
    let buffer_va = engine.read_r9()?;
    let size = read_stack_u64(engine, 0x28)?;
    let file_va = read_stack_u64(engine, 0x30)?;

    let app = read_arg_string(engine, app_va, wide)
        .with_context(|| format!("{api} failed to read lpAppName"))?;
    let key = read_arg_string(engine, key_va, wide)
        .with_context(|| format!("{api} failed to read lpKeyName"))?;
    let default = read_arg_string(engine, default_va, wide)
        .with_context(|| format!("{api} failed to read lpDefault"))?;
    let file = if file_va == 0 {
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
    get_private_profile_string(ctx, true, "GetPrivateProfileStringW")
}

/// Handles `KERNEL32.dll!GetPrivateProfileStringA`.
pub fn handle_get_private_profile_string_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_private_profile_string(ctx, false, "GetPrivateProfileStringA")
}
