//! Host handlers for `crypt32.dll`'s PKCS#12 (PFX) exports.
//!
//! `crypt32.dll` stays a guest module (fetched PE). System root certificates
//! are exposed through the standard Windows registry store
//! (`HKLM\SOFTWARE\Microsoft\SystemCertificates\Root\Certificates`), seeded in
//! [`crate::registry`]. The PFX exports that depend on PKCS#12 decryption are
//! served here through [`crate::host_exports`] on pure-Rust RustCrypto crates.
//!
//! # Why `PFXImportCertStore` is only a pre-flight
//!
//! The store an import returns is a guest object: `crypt32.dll` allocates it,
//! every later `Cert*` call is guest code, and a handle the host invented would
//! be dereferenced by the guest's own store implementation. Building one on the
//! host would mean asking the guest to create it — `CertOpenStore` for a memory
//! store plus one `CertAddEncodedCertificateToStore` per certificate — and
//! [`crate::guest_call`] cannot express that today: every step is a COM vtable
//! dispatch (a free function has no vtable to index), and no step form carries a
//! call's return value forward as a later argument, so `CertOpenStore`'s handle
//! could not reach the call that needs it. Attaching the private key would
//! additionally need a guest crypto provider, which `advapi32` serves as fake
//! handles only.
//!
//! So the host answers the two cases where its answer *is* the guest's answer —
//! a blob that is not a PFX, and a password that does not decrypt it — with
//! Windows' own `SetLastError` codes, and hands every importable PFX back to the
//! guest implementation with [`crate::host_exports::fall_through`]. The
//! certificate chain and key WIE decrypts here are therefore not used to build
//! a store; they only classify the call.

pub(crate) mod pfx;

use anyhow::Result;

use crate::guest_memory::{read_bytes, read_u32, read_u64};
use crate::{HandlerContext, WinApiHandlerResult};

/// The guest module these handlers belong to.
const LIBRARY: &str = "crypt32.dll";

/// Exports of [`LIBRARY`] served by the host.
pub(crate) const EXPORTS: &[&str] = &["PFXImportCertStore", "PFXIsPFXBlob", "PFXVerifyPassword"];

/// Upper bound on a PFX blob read from guest memory (64 MiB).
const MAX_PFX_BYTES: u32 = 64 << 20;
const MAX_PASSWORD_UNITS: usize = 1024;

/// `ERROR_INVALID_DATA` — the blob is not a PFX at all.
const ERROR_INVALID_DATA: u32 = 13;
/// `ERROR_NOT_SUPPORTED` — no guest implementation to hand the call to.
const ERROR_NOT_SUPPORTED: u32 = 50;
/// `ERROR_INVALID_PASSWORD` — the password does not decrypt the PFX.
const ERROR_INVALID_PASSWORD: u32 = 86;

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
        "pfximportcertstore" => handle_pfx_import_cert_store(ctx).map(Some),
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

/// `HCERTSTORE PFXImportCertStore(CRYPT_DATA_BLOB *pPFX, LPCWSTR szPassword,
/// DWORD dwFlags)`
///
/// The pre-flight described in the module docs: reject a blob that is not a
/// PFX and a password that does not decrypt it with Windows' error codes, and
/// let the guest's own implementation build the store for everything else.
/// `dwFlags` (`CRYPT_EXPORTABLE`, `CRYPT_USER_PROTECTED`, `CRYPT_MACHINE_KEYSET`,
/// `PKCS12_NO_PERSIST_KEY`, …) describes the key the guest will import, so it
/// travels with the fall-through untouched.
fn handle_pfx_import_cert_store(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let blob_va = ctx.engine.read_rcx()?;
    let password_va = ctx.engine.read_rdx()?;
    let Some(bytes) = read_crypt_data_blob(ctx, blob_va)? else {
        return pfx_import_failed(ctx, ERROR_INVALID_DATA);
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
    match pfx::import_preflight(&bytes, &password) {
        pfx::ImportPreflight::Imports => {
            match crate::host_exports::fall_through(ctx, LIBRARY, "PFXImportCertStore") {
                Ok(result) => Ok(result),
                // Reached without an intercepted import — a call from inside
                // `crypt32.dll` itself. There is no guest entry point to hand it
                // to, so report the import as unsupported rather than failing the
                // handler.
                Err(err) => {
                    tracing::warn!(%err, "PFXImportCertStore: no guest implementation to fall back to");
                    pfx_import_failed(ctx, ERROR_NOT_SUPPORTED)
                }
            }
        }
        pfx::ImportPreflight::WrongPassword => pfx_import_failed(ctx, ERROR_INVALID_PASSWORD),
        pfx::ImportPreflight::InvalidBlob => pfx_import_failed(ctx, ERROR_INVALID_DATA),
    }
}

/// `PFXImportCertStore`'s failure return: `NULL` with `error` as last error.
fn pfx_import_failed(ctx: &mut HandlerContext<'_>, error: u32) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(error);
    let return_address = ctx.engine.return_from_win64_api(0)?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: 0,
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

    #[test]
    fn import_cert_store_is_a_served_export() {
        assert!(EXPORTS.contains(&"PFXImportCertStore"));
        assert!(is_host_export(LIBRARY, "pfximportcertstore"));
        assert!(is_host_export("Crypt32.dll", "PFXImportCertStore"));
    }
}
