//! `NtCreateKey` / `NtOpenKey`: the NT key surface Wine's COM DLLs
//! (`combase`, `ole32`) import from ntdll.
//!
//! Both are the `RegCreateKeyEx` / `RegOpenKeyEx` semantics behind an NTSTATUS
//! return and the NT namespace, so they map onto WIE's existing key model —
//! `advapi32`'s `RegistryKey` records and [`crate::registry::RegistryState`] —
//! instead of a parallel handle space. A handle these two return is therefore
//! the same handle `RegSetValueEx` / `RegQueryValueEx` / `RegEnumKeyEx` accept,
//! and a key `RegCreateKeyEx` created opens here.
//!
//! Path resolution is the NT namespace, not DOS drive letters:
//! `\Registry\Machine\...` is `HKLM`. The first component under
//! `\Registry\User` is an account SID; WIE emulates a single user, so every SID
//! there (the current one, `.Default`, `S-1-5-18`) resolves to `HKCU` — the
//! same collapse [`crate::registry::root_prefix`] already makes for
//! `HKEY_USERS`.
//!
//! Documented gaps: `KeyHandleInformation`, `KeyFullInformation` and the rest
//! of the `NtQuery*Key` family are absent (no guest in `guest-dlls/wine`
//! imports them), and a key that exists only as stored values — seeded into
//! the hive without a `RegistryKey` record — reads as
//! `STATUS_OBJECT_NAME_NOT_FOUND`, exactly as it does through `RegOpenKeyEx`.

use anyhow::{Context, Result};

use super::{
    STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_OBJECT_NAME_NOT_FOUND,
    STATUS_OBJECT_PATH_NOT_FOUND, STATUS_SUCCESS,
};
use crate::advapi32::{REG_OPENED_EXISTING_KEY, open_or_create_registry_key};
use crate::guest_memory::{
    read_u16, read_u64, write_u32 as write_guest_u32, write_u64 as write_guest_u64,
};
use crate::guest_string::{Utf16Decode, read_utf16};
use crate::registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `OBJECT_ATTRIBUTES.RootDirectory` (x64: `Length` u32 @0, pointer @8).
pub(super) const OA_ROOT_DIRECTORY: u64 = 8;
/// `OBJECT_ATTRIBUTES.ObjectName` — a `PUNICODE_STRING`.
pub(super) const OA_OBJECT_NAME: u64 = 16;

/// `UNICODE_STRING.Buffer` (x64: `Length` u16 @0, `MaximumLength` u16 @2).
const UNICODE_BUFFER: u64 = 8;

/// Handles `NTDLL.dll!NtCreateKey` — `RegCreateKeyEx` for the NT namespace.
pub(super) fn handle_nt_create_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_key(ctx, true)
}

/// Handles `NTDLL.dll!NtOpenKey` — `RegOpenKeyEx` for the NT namespace: opens
/// only, and a missing key is `STATUS_OBJECT_NAME_NOT_FOUND`.
pub(super) fn handle_nt_open_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_key(ctx, false)
}

/// Shared `NtCreateKey` / `NtOpenKey` body.
///
/// `NtCreateKey(PHANDLE KeyHandle, ACCESS_MASK DesiredAccess, POBJECT_ATTRIBUTES
/// ObjectAttributes, ULONG TitleIndex, PUNICODE_STRING Class, ULONG
/// CreateOptions, PULONG Disposition)` and `NtOpenKey(PHANDLE, ACCESS_MASK,
/// POBJECT_ATTRIBUTES)` agree on the first three arguments, so only
/// `Disposition` (argument 6) differs. `DesiredAccess`, `TitleIndex`, `Class`
/// and `CreateOptions` are ignored: WIE's model has no per-key ACL, class or
/// volatility, and it grants every access the guest asks for the same way the
/// `Reg*` handlers do.
fn open_key(ctx: &mut HandlerContext<'_>, allow_create: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key_handle_va = engine
        .read_rcx()
        .context("failed to read RCX (KeyHandle) for NtCreateKey/NtOpenKey")?;
    let attributes_va = engine
        .read_r8()
        .context("failed to read R8 (ObjectAttributes) for NtCreateKey/NtOpenKey")?;
    let disposition_va = if allow_create {
        arg(engine, 6).context("failed to read NtCreateKey Disposition")?
    } else {
        0
    };

    if key_handle_va == 0 || attributes_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let root_directory = read_u64(engine, attributes_va.wrapping_add(OA_ROOT_DIRECTORY))
        .context("failed to read OBJECT_ATTRIBUTES.RootDirectory")?;
    let name_va = read_u64(engine, attributes_va.wrapping_add(OA_OBJECT_NAME))
        .context("failed to read OBJECT_ATTRIBUTES.ObjectName")?;
    let Some(name) = read_object_name(engine, name_va)? else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };

    let state = &mut *ctx.state;
    let resolved = if root_directory != 0 {
        // Relative name: the parent must be a key handle this session knows
        // (a hive root constant or a key record), or the open is against
        // nothing and `STATUS_INVALID_HANDLE` is the honest answer.
        if !is_key_handle(state, root_directory) {
            return ctx.finish(STATUS_INVALID_HANDLE);
        }
        Some((root_directory, name))
    } else {
        split_nt_path(&name)
    };
    let Some((parent, subkey)) = resolved else {
        write_guest_u64(engine, key_handle_va, 0)?;
        return ctx.finish(STATUS_OBJECT_PATH_NOT_FOUND);
    };

    // An absolute path that names a hive root itself (`\Registry\Machine`) has
    // no subkey to look up: the root handle is the answer.
    if subkey.is_empty() {
        write_guest_u64(engine, key_handle_va, parent)?;
        if disposition_va != 0 {
            write_guest_u32(engine, disposition_va, REG_OPENED_EXISTING_KEY)?;
        }
        return ctx.finish(STATUS_SUCCESS);
    }

    let Some((handle, disposition)) =
        open_or_create_registry_key(state, parent, subkey, allow_create)?
    else {
        write_guest_u64(engine, key_handle_va, 0)?;
        return ctx.finish(STATUS_OBJECT_NAME_NOT_FOUND);
    };

    write_guest_u64(engine, key_handle_va, handle)?;
    if disposition_va != 0 {
        write_guest_u32(engine, disposition_va, disposition)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// True when `handle` names a registry key this session can resolve: a
/// well-known hive root, or a key record `RegCreateKeyEx` / `NtCreateKey`
/// created.
fn is_key_handle(state: &crate::WinApiState, handle: u64) -> bool {
    crate::registry::root_prefix(handle).is_some()
        || state
            .process
            .registry_keys
            .iter()
            .any(|key| key.handle == handle)
}

/// The text of a `PUNICODE_STRING` at `name_va`, or `None` when the pointer or
/// its length is zero (a nameless open, which NT rejects).
pub(super) fn read_object_name(
    engine: &mut dyn wie_cpu::CpuEngine,
    name_va: u64,
) -> Result<Option<String>> {
    if name_va == 0 {
        return Ok(None);
    }
    let length_bytes = read_u16(engine, name_va).context("failed to read UNICODE_STRING.Length")?;
    let buffer = read_u64(engine, name_va.wrapping_add(UNICODE_BUFFER))
        .context("failed to read UNICODE_STRING.Buffer")?;
    if length_bytes == 0 || buffer == 0 {
        return Ok(None);
    }
    let units = usize::from(length_bytes / 2);
    let name = read_utf16(engine, buffer, units, Utf16Decode::Lossy)
        .context("failed to read the NT object name")?;
    Ok(Some(name))
}

/// Split an absolute NT key path into the hive root it starts at and the subkey
/// path below that root.
///
/// `\Registry\Machine\Software\Classes` is `HKLM` + `Software\Classes`.
/// `\Registry\User\<sid>\Software` is `HKCU` + `Software`: the SID component is
/// consumed, because WIE's registry store keys everything under one user.
/// Anything else — `\Registry\A`, a `\??\` device path, a relative name reached
/// because `RootDirectory` was NULL — has no hive and returns `None`.
fn split_nt_path(path: &str) -> Option<(u64, String)> {
    let mut components = path.split('\\').filter(|part| !part.is_empty());
    if !components.next()?.eq_ignore_ascii_case("registry") {
        return None;
    }
    let hive = components.next()?.to_ascii_lowercase();
    match hive.as_str() {
        "machine" => Some((
            HKEY_LOCAL_MACHINE,
            components.collect::<Vec<_>>().join("\\"),
        )),
        "user" => {
            // The SID (or `.Default`) names the account whose hive HKCU is.
            let _sid = components.next()?;
            Some((HKEY_CURRENT_USER, components.collect::<Vec<_>>().join("\\")))
        }
        _ => None,
    }
}

/// Handles `NTDLL.dll!NtDeleteKey` — `RegDeleteKey` for a handle this session
/// opened: the key record and every record below it are dropped, and the stored
/// values at-or-under the key go with them, so a later open of the same path
/// sees a key that is gone.
///
/// `NtDeleteKey` takes no subkey name; the handle *is* the key, which is why a
/// well-known hive root is `STATUS_INVALID_HANDLE` — Windows refuses to delete a
/// root key, and no record names it.
pub(super) fn handle_nt_delete_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let key_handle = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX (KeyHandle) for NtDeleteKey")?;
    let state = &mut *ctx.state;
    if !state
        .process
        .registry_keys
        .iter()
        .any(|key| key.handle == key_handle)
    {
        return ctx.finish(STATUS_INVALID_HANDLE);
    }
    let Some(path) = crate::advapi32::registry_key_full_path(state, key_handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    let prefix = format!("{path}\\");
    // Same shape `RegDeleteKey` uses: the key's own record and every record
    // whose full path continues it. Collected first so the paths are resolved
    // from an immutable state before the records are dropped.
    let doomed: Vec<u64> = state
        .process
        .registry_keys
        .iter()
        .filter(|key| {
            let Some(other) = crate::advapi32::registry_key_full_path(state, key.handle) else {
                return false;
            };
            other == path || other.starts_with(&prefix)
        })
        .map(|key| key.handle)
        .collect();
    state
        .process
        .registry_keys
        .retain(|key| !doomed.contains(&key.handle));
    let root = state.file_io.bottle_root.clone();
    {
        let store = state.registry();
        store.ensure_loaded(root.as_deref());
        let _removed = store.delete_key(&path);
    }
    if root.is_some() {
        state.registry().persist(root.as_deref());
    }
    ctx.finish(STATUS_SUCCESS)
}

/// The full hive path of a key handle (`HKCU\Software\Foo`), for the tests to
/// assert what a created key actually resolves to.
#[cfg(test)]
pub(super) fn key_path(state: &crate::WinApiState, handle: u64) -> Option<String> {
    crate::advapi32::registry_key_full_path(state, handle)
}

/// Handles `NtQueryValueKey(KeyHandle, ValueName, Class, Information, Length,
/// *ResultLength)`: the basic, full and partial classes, and the 64-bit aligned
/// form of the partial one.
pub(super) fn handle_nt_query_value_key(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const STATUS_BUFFER_OVERFLOW: u64 = 0x8000_0005;
    let engine = &mut *ctx.engine;
    let key = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let class = engine.read_r8()? & 0xFFFF_FFFF;
    let info_va = engine.read_r9()?;
    let room = usize::try_from(arg(engine, 4)? & 0xFFFF_FFFF)?;
    let result_va = arg(engine, 5)?;
    let name = read_object_name(engine, name_va)?.unwrap_or_default();

    let state = &mut *ctx.state;
    let Some(path) = crate::advapi32::registry_key_full_path(state, key) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    let root = state.file_io.bottle_root.clone();
    let store = state.registry();
    store.ensure_loaded(root.as_deref());
    store.ensure_virtual_subtree(&path);
    let Some(value) = store.get_value(&path, &name) else {
        return ctx.finish(STATUS_OBJECT_NAME_NOT_FOUND);
    };

    let word = |length: usize| u32::try_from(length).unwrap_or(u32::MAX).to_le_bytes();
    let name: Vec<u8> = value
        .name
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let kind = value.value_type.to_le_bytes();
    // TitleIndex, then what the class has, then the text and the bytes. `fixed`
    // is the part a caller must have room for to get anything at all.
    let (info, fixed) = match class {
        0 => ([&[0; 4], &kind, &word(name.len()), &name[..]].concat(), 12),
        1 => {
            let data_at = (20 + name.len()).next_multiple_of(8);
            let mut info = [
                &[0; 4],
                &kind,
                &word(data_at),
                &word(value.data.len()),
                &word(name.len()),
                &name[..],
            ]
            .concat();
            info.resize(data_at, 0);
            info.extend_from_slice(&value.data);
            (info, 20)
        }
        2 => {
            let length = word(value.data.len());
            ([&[0; 4], &kind, &length, &value.data[..]].concat(), 12)
        }
        4 => {
            let length = word(value.data.len());
            ([&kind, &length, &value.data[..]].concat(), 8)
        }
        _ => return ctx.finish(STATUS_INVALID_PARAMETER),
    };
    let engine = &mut *ctx.engine;
    if result_va != 0 {
        write_guest_u32(engine, result_va, u32::try_from(info.len())?)?;
    }
    if room < fixed {
        return ctx.finish(super::STATUS_BUFFER_TOO_SMALL);
    }
    engine.mem_write(info_va, info.get(..room).unwrap_or(&info))?;
    ctx.finish(if room < info.len() {
        STATUS_BUFFER_OVERFLOW
    } else {
        STATUS_SUCCESS
    })
}

/// Handles `NtSetValueKey(KeyHandle, ValueName, TitleIndex, Type, Data,
/// DataSize)`.
pub(super) fn handle_nt_set_value_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let kind = u32::try_from(engine.read_r9()? & 0xFFFF_FFFF)?;
    let data_va = arg(engine, 4)?;
    let size = u32::try_from(arg(engine, 5)? & 0xFFFF_FFFF)?;
    let name = read_object_name(engine, name_va)?.unwrap_or_default();
    let answer = crate::advapi32::set_registry_value(
        engine,
        &mut *ctx.state,
        key,
        name,
        kind,
        data_va,
        size,
    )?;
    // The registry call answers with a Win32 code, 0 for success.
    let code = u32::try_from(answer.return_value & 0xFFFF_FFFF)?;
    let status = crate::kernel32::os_floor::packet_ntstatus(code);
    ctx.engine.write_rax(status)?;
    Ok(WinApiHandlerResult {
        return_value: status,
        ..answer
    })
}
