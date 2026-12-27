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
const OA_ROOT_DIRECTORY: u64 = 8;
/// `OBJECT_ATTRIBUTES.ObjectName` — a `PUNICODE_STRING`.
const OA_OBJECT_NAME: u64 = 16;

/// `UNICODE_STRING.Buffer` (x64: `Length` u16 @0, `MaximumLength` u16 @2).
const UNICODE_BUFFER: u64 = 8;

/// Longest NT key path WIE reads, in UTF-16 units. Real keys stop far short of
/// this; the cap only bounds a bogus `Length`.
const MAX_PATH_UNITS: usize = 1024;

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
fn read_object_name(engine: &mut dyn wie_cpu::CpuEngine, name_va: u64) -> Result<Option<String>> {
    if name_va == 0 {
        return Ok(None);
    }
    let length_bytes = read_u16(engine, name_va).context("failed to read UNICODE_STRING.Length")?;
    let buffer = read_u64(engine, name_va.wrapping_add(UNICODE_BUFFER))
        .context("failed to read UNICODE_STRING.Buffer")?;
    if length_bytes == 0 || buffer == 0 {
        return Ok(None);
    }
    let units = usize::from(length_bytes / 2).min(MAX_PATH_UNITS);
    let name = read_utf16(engine, buffer, units, Utf16Decode::Lossy)
        .context("failed to read the NT key path")?;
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
