//! Host handlers for `crypt32.dll`'s PKCS#12 (PFX) exports.
//!
//! `crypt32.dll` stays a guest module (fetched PE). System root certificates
//! are exposed through the standard Windows registry store
//! (`HKLM\SOFTWARE\Microsoft\SystemCertificates\Root\Certificates`), seeded in
//! [`crate::registry`]. The PFX exports that depend on PKCS#12 decryption are
//! served here through [`crate::host_exports`] on pure-Rust RustCrypto crates.

pub(crate) mod pfx;

use anyhow::Result;

use crate::guest_memory::{read_bytes, read_u32, read_u64};
use crate::{HandlerContext, WinApiHandlerResult};

/// The guest module these handlers belong to.
const LIBRARY: &str = "crypt32.dll";

/// Exports of [`LIBRARY`] served by the host.
pub(crate) const EXPORTS: &[&str] = &["PFXIsPFXBlob", "PFXVerifyPassword"];

/// Upper bound on a PFX blob read from guest memory (64 MiB).
const MAX_PFX_BYTES: u32 = 64 << 20;
const MAX_PASSWORD_UNITS: usize = 1024;

/// Is `library!name` an export of [`LIBRARY`] that a host handler serves?
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case(LIBRARY) && EXPORTS.iter().any(|e| e.eq_ignore_ascii_case(name))
}

/// Dispatch one of [`EXPORTS`]; `Ok(None)` for anything else.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    match name.to_ascii_lowercase().as_str() {
        "pfxispfxblob" => handle_pfx_is_pfx_blob(ctx).map(Some),
        "pfxverifypassword" => handle_pfx_verify_password(ctx).map(Some),
        _ => Ok(None),
    }
}

/// Read a guest `CRYPT_DATA_BLOB` (`{ DWORD cbData; BYTE *pbData; }`).
fn read_crypt_data_blob(ctx: &mut HandlerContext<'_>, blob_va: u64) -> Result<Option<Vec<u8>>> {
    if blob_va == 0 {
        return Ok(None);
    }
    let size = read_u32(ctx.engine, blob_va)?;
    let data_va = read_u64(ctx.engine, blob_va.wrapping_add(8))?;
    if data_va == 0 || size == 0 || size > MAX_PFX_BYTES {
        return Ok(None);
    }
    let mut buf = vec![0_u8; usize::try_from(size)?];
    read_bytes(ctx.engine, data_va, &mut buf)?;
    Ok(Some(buf))
}

/// `BOOL PFXIsPFXBlob(CRYPT_DATA_BLOB *pPFX)`
fn handle_pfx_is_pfx_blob(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let blob_va = ctx.engine.read_rcx()?;
    let return_value = u64::from(match read_crypt_data_blob(ctx, blob_va)? {
        Some(bytes) => pfx::is_pfx_blob(&bytes),
        None => false,
    });
    let return_address = ctx.engine.return_from_win64_api(return_value)?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value,
    })
}

/// `BOOL PFXVerifyPassword(CRYPT_DATA_BLOB *pPFX, LPCWSTR szPassword, DWORD dwFlags)`
fn handle_pfx_verify_password(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let blob_va = ctx.engine.read_rcx()?;
    let password_va = ctx.engine.read_rdx()?;
    let Some(bytes) = read_crypt_data_blob(ctx, blob_va)? else {
        let return_address = ctx.engine.return_from_win64_api(0)?;
        return Ok(WinApiHandlerResult {
            return_address,
            return_value: 0,
        });
    };
    let password = if password_va == 0 {
        String::new()
    } else {
        crate::guest_string::read_utf16(
            ctx.engine,
            password_va,
            MAX_PASSWORD_UNITS,
            crate::guest_string::Utf16Decode::Lossy,
        )?
    };
    let return_value = u64::from(pfx::verify_password(&bytes, &password));
    let return_address = ctx.engine.return_from_win64_api(return_value)?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_served_export_matches_case_insensitively() {
        for name in EXPORTS {
            assert!(is_host_export(LIBRARY, name));
            assert!(is_host_export("CRYPT32.DLL", &name.to_lowercase()));
        }
        assert!(!is_host_export(LIBRARY, "CertOpenSystemStoreW"));
    }
}
