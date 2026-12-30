//! Windows Credential Manager (`CredWrite`, `CredRead`, `CredDelete`,
//! `CredEnumerate`, `CredFree`) with per-bottle persistence.
//!
//! Electron apps (GitHub Desktop via `keytar`, VS Code, etc.) and Git
//! Credential Manager store OAuth tokens and passwords here. Credentials are
//! persisted inside `{bottle_root}/credentials.bin` with `0600` permissions on
//! Unix so logins survive restarts.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use foldhash::HashMap;

use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::guest_string::{encode_cp1252, read_ansi_lossy, read_utf16_lossy, utf16_units_to_le};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOT_FOUND: u32 = 1168;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;

/// Size of `CREDENTIALW` / `CREDENTIALA` on x64 (`wincred.h`).
const CREDENTIAL_SIZE: usize = 0x50;

/// Magic header for `{bottle_root}/credentials.bin`.
const STORE_MAGIC: &[u8; 8] = b"WIECRED1";

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredCredential {
    flags: u32,
    cred_type: u32,
    target_name: String,
    comment: String,
    last_written: u64,
    blob: Vec<u8>,
    persist: u32,
    target_alias: String,
    user_name: String,
}

#[derive(Debug, Default)]
struct CredentialStore {
    loaded_from: Option<PathBuf>,
    entries: HashMap<(u32, String), StoredCredential>,
}

impl CredentialStore {
    fn ensure_loaded(&mut self, bottle_root: Option<&Path>) {
        let Some(root) = bottle_root else {
            return;
        };
        let path = root.join("credentials.bin");
        if self.loaded_from.as_deref() == Some(path.as_path()) {
            return;
        }
        self.loaded_from = Some(path.clone());
        let Ok(bytes) = fs::read(&path) else {
            return;
        };
        if let Some(decoded) = decode_store(&bytes) {
            self.entries = decoded;
        }
    }

    fn save(&self) {
        let Some(path) = &self.loaded_from else {
            return;
        };
        if let Some(parent) = path.parent() {
            drop(fs::create_dir_all(parent));
        }
        let data = encode_store(&self.entries);
        if fs::write(path, &data).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                drop(fs::set_permissions(path, fs::Permissions::from_mode(0o600)));
            }
        }
    }
}

fn lock_store() -> std::sync::MutexGuard<'static, CredentialStore> {
    static STORE: OnceLock<Mutex<CredentialStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Mutex::new(CredentialStore::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn push_bytes(out: &mut Vec<u8>, data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
}

fn encode_store(entries: &HashMap<(u32, String), StoredCredential>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(STORE_MAGIC);
    let count = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&count.to_le_bytes());
    for entry in entries.values() {
        out.extend_from_slice(&entry.flags.to_le_bytes());
        out.extend_from_slice(&entry.cred_type.to_le_bytes());
        out.extend_from_slice(&entry.last_written.to_le_bytes());
        out.extend_from_slice(&entry.persist.to_le_bytes());
        push_bytes(&mut out, entry.target_name.as_bytes());
        push_bytes(&mut out, entry.comment.as_bytes());
        push_bytes(&mut out, &entry.blob);
        push_bytes(&mut out, entry.target_alias.as_bytes());
        push_bytes(&mut out, entry.user_name.as_bytes());
    }
    out
}

fn take_u32(cursor: &mut &[u8]) -> Option<u32> {
    let (head, tail) = cursor.split_at_checked(4)?;
    *cursor = tail;
    let bytes: [u8; 4] = head.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn take_u64(cursor: &mut &[u8]) -> Option<u64> {
    let (head, tail) = cursor.split_at_checked(8)?;
    *cursor = tail;
    let bytes: [u8; 8] = head.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn take_vec(cursor: &mut &[u8]) -> Option<Vec<u8>> {
    let len = usize::try_from(take_u32(cursor)?).ok()?;
    let (head, tail) = cursor.split_at_checked(len)?;
    *cursor = tail;
    Some(head.to_vec())
}

fn decode_store(bytes: &[u8]) -> Option<HashMap<(u32, String), StoredCredential>> {
    let (magic, mut cursor) = bytes.split_at_checked(STORE_MAGIC.len())?;
    if magic != STORE_MAGIC {
        return None;
    }
    let count = usize::try_from(take_u32(&mut cursor)?).ok()?;
    let mut map = HashMap::default();
    for _ in 0..count {
        let flags = take_u32(&mut cursor)?;
        let cred_type = take_u32(&mut cursor)?;
        let last_written = take_u64(&mut cursor)?;
        let persist = take_u32(&mut cursor)?;
        let target_name = String::from_utf8(take_vec(&mut cursor)?).ok()?;
        let comment = String::from_utf8(take_vec(&mut cursor)?).ok()?;
        let blob = take_vec(&mut cursor)?;
        let target_alias = String::from_utf8(take_vec(&mut cursor)?).ok()?;
        let user_name = String::from_utf8(take_vec(&mut cursor)?).ok()?;
        let key = (cred_type, target_name.to_ascii_lowercase());
        map.insert(
            key,
            StoredCredential {
                flags,
                cred_type,
                target_name,
                comment,
                last_written,
                blob,
                persist,
                target_alias,
                user_name,
            },
        );
    }
    Some(map)
}

fn read_opt_string(engine: &mut dyn wie_cpu::CpuEngine, ptr: u64, wide: bool) -> Result<String> {
    if ptr == 0 {
        return Ok(String::new());
    }
    if wide {
        read_utf16_lossy(engine, ptr, 4096)
    } else {
        read_ansi_lossy(engine, ptr, 4096)
    }
}

fn encode_string_bytes(text: &str, wide: bool) -> Vec<u8> {
    if wide {
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        utf16_units_to_le(&units)
    } else {
        let mut bytes = encode_cp1252(text);
        bytes.push(0);
        bytes
    }
}

/// Serialize one `StoredCredential` into `buf` starting at `struct_offset`,
/// appending its variable-length strings and blob at the end of `buf` and
/// patching pointers relative to `base_va`.
fn pack_credential(
    cred: &StoredCredential,
    base_va: u64,
    struct_offset: usize,
    wide: bool,
    buf: &mut Vec<u8>,
) {
    let mut write_str = |s: &str| -> u64 {
        if s.is_empty() {
            return 0;
        }
        let off = buf.len();
        let bytes = encode_string_bytes(s, wide);
        buf.extend_from_slice(&bytes);
        base_va.saturating_add(u64::try_from(off).unwrap_or(0))
    };

    let target_va = write_str(&cred.target_name);
    let comment_va = write_str(&cred.comment);
    let alias_va = write_str(&cred.target_alias);
    let user_va = write_str(&cred.user_name);
    let blob_va = if cred.blob.is_empty() {
        0
    } else {
        let off = buf.len();
        buf.extend_from_slice(&cred.blob);
        base_va.saturating_add(u64::try_from(off).unwrap_or(0))
    };

    let blob_size = u32::try_from(cred.blob.len()).unwrap_or(u32::MAX);
    let mut record = [0_u8; CREDENTIAL_SIZE];
    record[0x00..0x04].copy_from_slice(&cred.flags.to_le_bytes());
    record[0x04..0x08].copy_from_slice(&cred.cred_type.to_le_bytes());
    record[0x08..0x10].copy_from_slice(&target_va.to_le_bytes());
    record[0x10..0x18].copy_from_slice(&comment_va.to_le_bytes());
    record[0x18..0x20].copy_from_slice(&cred.last_written.to_le_bytes());
    record[0x20..0x24].copy_from_slice(&blob_size.to_le_bytes());
    record[0x28..0x30].copy_from_slice(&blob_va.to_le_bytes());
    record[0x30..0x34].copy_from_slice(&cred.persist.to_le_bytes());
    record[0x40..0x48].copy_from_slice(&alias_va.to_le_bytes());
    record[0x48..0x50].copy_from_slice(&user_va.to_le_bytes());

    if let Some(slot) = buf.get_mut(struct_offset..struct_offset + CREDENTIAL_SIZE) {
        slot.copy_from_slice(&record);
    }
}

fn alloc_guest_bytes(ctx: &mut HandlerContext<'_>, size: usize) -> u64 {
    ctx.state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(&mut *ctx.engine, u64::try_from(size.max(1)).unwrap_or(1))
}

/// `BOOL CredWrite{W,A}(PCREDENTIAL Credential, DWORD Flags)`.
pub(crate) fn handle_cred_write<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let cred_va = arg(&mut *ctx.engine, 0)?;
    if cred_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let flags = read_u32(&mut *ctx.engine, cred_va)?;
    let cred_type = read_u32(&mut *ctx.engine, cred_va.saturating_add(0x04))?;
    let target_va = read_u64(&mut *ctx.engine, cred_va.saturating_add(0x08))?;
    let comment_va = read_u64(&mut *ctx.engine, cred_va.saturating_add(0x10))?;
    let last_written = read_u64(&mut *ctx.engine, cred_va.saturating_add(0x18))?;
    let blob_size =
        usize::try_from(read_u32(&mut *ctx.engine, cred_va.saturating_add(0x20))?).unwrap_or(0);
    let blob_va = read_u64(&mut *ctx.engine, cred_va.saturating_add(0x28))?;
    let persist = read_u32(&mut *ctx.engine, cred_va.saturating_add(0x30))?;
    let alias_va = read_u64(&mut *ctx.engine, cred_va.saturating_add(0x40))?;
    let user_va = read_u64(&mut *ctx.engine, cred_va.saturating_add(0x48))?;

    let target_name = read_opt_string(&mut *ctx.engine, target_va, WIDE)?;
    if target_name.is_empty() {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let comment = read_opt_string(&mut *ctx.engine, comment_va, WIDE)?;
    let target_alias = read_opt_string(&mut *ctx.engine, alias_va, WIDE)?;
    let user_name = read_opt_string(&mut *ctx.engine, user_va, WIDE)?;
    let mut blob = vec![0_u8; blob_size.min(64 * 1024)];
    if !blob.is_empty() && blob_va != 0 {
        read_bytes(&mut *ctx.engine, blob_va, &mut blob)?;
    }

    let bottle_root = ctx.state.file_io.bottle_root.clone();
    let mut store = lock_store();
    store.ensure_loaded(bottle_root.as_deref());
    let key = (cred_type, target_name.to_ascii_lowercase());
    store.entries.insert(
        key,
        StoredCredential {
            flags,
            cred_type,
            target_name,
            comment,
            last_written,
            blob,
            persist,
            target_alias,
            user_name,
        },
    );
    store.save();
    drop(store);
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// `BOOL CredRead{W,A}(LPCTSTR TargetName, DWORD Type, DWORD Flags, PCREDENTIAL *Credential)`.
pub(crate) fn handle_cred_read<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let target_va = arg(&mut *ctx.engine, 0)?;
    let cred_type = u32::try_from(arg(&mut *ctx.engine, 1)? & 0xFFFF_FFFF).unwrap_or(0);
    let out_va = arg(&mut *ctx.engine, 3)?;
    if target_va == 0 || out_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let target_name = read_opt_string(&mut *ctx.engine, target_va, WIDE)?;
    let bottle_root = ctx.state.file_io.bottle_root.clone();
    let found = {
        let mut store = lock_store();
        store.ensure_loaded(bottle_root.as_deref());
        store
            .entries
            .get(&(cred_type, target_name.to_ascii_lowercase()))
            .cloned()
    };
    let Some(cred) = found else {
        write_u64(&mut *ctx.engine, out_va, 0)?;
        ctx.state.set_last_error(ERROR_NOT_FOUND);
        return ctx.finish(0);
    };

    // Measure required buffer size, allocate once, then pack with final base VA.
    let mut scratch = vec![0_u8; CREDENTIAL_SIZE];
    pack_credential(&cred, 0, 0, WIDE, &mut scratch);
    let base_va = alloc_guest_bytes(ctx, scratch.len());
    if base_va == 0 {
        ctx.state.set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return ctx.finish(0);
    }
    let mut final_buf = vec![0_u8; CREDENTIAL_SIZE];
    pack_credential(&cred, base_va, 0, WIDE, &mut final_buf);
    write_bytes(&mut *ctx.engine, base_va, &final_buf)?;
    write_u64(&mut *ctx.engine, out_va, base_va)?;
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// `BOOL CredDelete{W,A}(LPCTSTR TargetName, DWORD Type, DWORD Flags)`.
pub(crate) fn handle_cred_delete<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let target_va = arg(&mut *ctx.engine, 0)?;
    let cred_type = u32::try_from(arg(&mut *ctx.engine, 1)? & 0xFFFF_FFFF).unwrap_or(0);
    if target_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let target_name = read_opt_string(&mut *ctx.engine, target_va, WIDE)?;
    let bottle_root = ctx.state.file_io.bottle_root.clone();
    let mut store = lock_store();
    store.ensure_loaded(bottle_root.as_deref());
    let removed = store
        .entries
        .remove(&(cred_type, target_name.to_ascii_lowercase()))
        .is_some();
    if removed {
        store.save();
    }
    drop(store);
    if !removed {
        ctx.state.set_last_error(ERROR_NOT_FOUND);
        return ctx.finish(0);
    }
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

fn matches_filter(target: &str, filter: &str) -> bool {
    if filter.is_empty() || filter == "*" {
        return true;
    }
    if let Some(prefix) = filter.strip_suffix('*') {
        target
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    } else {
        target.eq_ignore_ascii_case(filter)
    }
}

/// `BOOL CredEnumerate{W,A}(LPCTSTR Filter, DWORD Flags, DWORD *Count, PCREDENTIAL **Credentials)`.
pub(crate) fn handle_cred_enumerate<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let filter_va = arg(&mut *ctx.engine, 0)?;
    let count_va = arg(&mut *ctx.engine, 2)?;
    let out_va = arg(&mut *ctx.engine, 3)?;
    if count_va == 0 || out_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let filter = read_opt_string(&mut *ctx.engine, filter_va, WIDE)?;
    let bottle_root = ctx.state.file_io.bottle_root.clone();
    let matched: Vec<StoredCredential> = {
        let mut store = lock_store();
        store.ensure_loaded(bottle_root.as_deref());
        store
            .entries
            .values()
            .filter(|c| matches_filter(&c.target_name, &filter))
            .cloned()
            .collect()
    };
    if matched.is_empty() {
        write_u32(&mut *ctx.engine, count_va, 0)?;
        write_u64(&mut *ctx.engine, out_va, 0)?;
        ctx.state.set_last_error(ERROR_NOT_FOUND);
        return ctx.finish(0);
    }

    let ptr_table_bytes = matched.len().saturating_mul(8);
    let structs_bytes = matched.len().saturating_mul(CREDENTIAL_SIZE);
    let header_len = ptr_table_bytes.saturating_add(structs_bytes);

    let mut scratch = vec![0_u8; header_len];
    for (idx, cred) in matched.iter().enumerate() {
        let off = ptr_table_bytes.saturating_add(idx.saturating_mul(CREDENTIAL_SIZE));
        pack_credential(cred, 0, off, WIDE, &mut scratch);
    }
    let base_va = alloc_guest_bytes(ctx, scratch.len());
    if base_va == 0 {
        ctx.state.set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return ctx.finish(0);
    }
    let mut final_buf = vec![0_u8; header_len];
    for (idx, cred) in matched.iter().enumerate() {
        let struct_off = ptr_table_bytes.saturating_add(idx.saturating_mul(CREDENTIAL_SIZE));
        let struct_va = base_va.saturating_add(u64::try_from(struct_off).unwrap_or(0));
        let ptr_off = idx.saturating_mul(8);
        if let Some(slot) = final_buf.get_mut(ptr_off..ptr_off + 8) {
            slot.copy_from_slice(&struct_va.to_le_bytes());
        }
        pack_credential(cred, base_va, struct_off, WIDE, &mut final_buf);
    }
    write_bytes(&mut *ctx.engine, base_va, &final_buf)?;
    write_u32(
        &mut *ctx.engine,
        count_va,
        u32::try_from(matched.len()).unwrap_or(u32::MAX),
    )?;
    write_u64(&mut *ctx.engine, out_va, base_va)?;
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// `VOID CredFree(PVOID Buffer)`.
pub(crate) fn handle_cred_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = arg(&mut *ctx.engine, 0)?;
    if ptr != 0 {
        let _freed = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .free(ptr);
    }
    ctx.finish(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_round_trips_credentials() {
        let mut map = HashMap::default();
        map.insert(
            (1, "github - https://api.github.com".to_owned()),
            StoredCredential {
                flags: 0,
                cred_type: 1,
                target_name: "GitHub - https://api.github.com".to_owned(),
                comment: String::new(),
                last_written: 12345,
                blob: b"gho_secret_token".to_vec(),
                persist: 2,
                target_alias: String::new(),
                user_name: "yanis".to_owned(),
            },
        );
        let encoded = encode_store(&map);
        let decoded = decode_store(&encoded).expect("decode store");
        assert_eq!(decoded, map);
    }
}
