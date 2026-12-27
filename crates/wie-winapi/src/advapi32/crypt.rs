//! The CryptoAPI CSP surface of `ADVAPI32.dll` — real cryptography via host
//! entropy + hashing.
//!
//! `CryptAcquireContextA/W`, `CryptReleaseContext`, `CryptGenRandom`,
//! `CryptCreateHash`, `CryptDestroyHash`, `CryptHashData`,
//! `CryptGetHashParam`, `CryptDeriveKey`, `CryptEncrypt`, `CryptDecrypt` and
//! `CryptDestroyKey` are `advapi32.dll` exports on Windows; Wine's
//! `crypt32.dll` forwards them here. Provider/hash/key handles are fake `u64`s
//! from a private namespace; the hash values themselves are computed for real
//! (SHA-1 / SHA-256 via the `sha1` / `sha2` crates), `CryptGenRandom` draws
//! from `/dev/urandom`, and a derived 3DES key encrypts for real (3DES-CBC via
//! the `des` crate) so Wine's `CryptProtectData`/`CryptUnprotectData` round
//! trips — that pair is what VSCodium's DPAPI use of `advapi32` needs.
//!
//! [`CryptState`] owns the handle tables and lives in a `DllStateMap` slot,
//! heap-allocated on first call.

use crate::win64_args::arg;
use std::fs::File;
use std::io::Read;

use anyhow::{Context, Result};
use des::cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use des::{TdesEde2, TdesEde3};
use foldhash::{HashMap, HashMapExt};
use sha1::{Digest as _, Sha1};
use sha2::{Sha256, Sha384, Sha512};
use wie_cpu::CpuEngine;

use crate::signature::{Digest, PublicKey};
use crate::{HandlerContext, WinApiHandlerResult};

/// `CALG_SHA1` — SHA-1 hash algorithm id.
const CALG_SHA1: u64 = 0x8004;
/// `CALG_SHA_256` — SHA-256 hash algorithm id.
const CALG_SHA_256: u64 = 0x800c;
/// `CALG_MD5`, `CALG_SHA_384`, `CALG_SHA_512` — for the certificates signed over
/// one of them.
const CALG_MD5: u64 = 0x8003;
const CALG_SHA_384: u64 = 0x800d;
const CALG_SHA_512: u64 = 0x800e;
/// `CALG_3DES` — three-key 3DES, 24-byte key.
const CALG_3DES: u64 = 0x6603;
/// `CALG_3DES_112` — two-key 3DES, 16-byte key.
const CALG_3DES_112: u64 = 0x6609;
/// `HP_HASHVAL` — `CryptGetHashParam` parameter returning the hash value.
const HP_HASHVAL: u64 = 0x0002;
/// `HP_ALGID` — `CryptGetHashParam` parameter returning the hash `ALG_ID`.
const HP_ALGID: u64 = 0x0001;
/// `HP_HASHSIZE` — `CryptGetHashParam` parameter returning the digest size.
const HP_HASHSIZE: u64 = 0x0004;
/// `NTE_BAD_ALGID` — the requested algorithm is not supported.
const NTE_BAD_ALGID: u32 = 0x8009_0008;
/// `NTE_BAD_KEY` — the key handle is not valid.
const NTE_BAD_KEY: u32 = 0x8009_0003;
/// `NTE_BAD_HASH` — the hash handle is not valid.
const NTE_BAD_HASH: u32 = 0x8009_0002;
/// `NTE_BAD_DATA` — the data or its padding is malformed.
const NTE_BAD_DATA: u32 = 0x8009_0005;
/// `NTE_BAD_PARAM` — the parameter id is not valid.
const NTE_BAD_PARAM: u32 = 0x8009_0006;
/// `NTE_BAD_TYPE` — the parameter id does not apply to this object.
const NTE_BAD_TYPE: u32 = 0x8009_000a;
/// `ERROR_INVALID_PARAMETER` — a required pointer or argument is invalid.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// `ERROR_INVALID_HANDLE` — the handle is not open in this process.
const ERROR_INVALID_HANDLE: u32 = 6;
/// `ERROR_MORE_DATA` — `CryptEncrypt` was handed a buffer that cannot hold the
/// ciphertext; the required size went to `*pdwDataLen`.
const ERROR_MORE_DATA: u32 = 234;
/// DES/3DES block size, and the CBC IV length: both 8 bytes.
const TDES_BLOCK_SIZE: usize = 8;
/// First fake crypto handle, above the other handle namespaces in WIE.
const FIRST_CRYPTO_HANDLE: u64 = 0x5100_0000;

/// `PROV_RSA_FULL` — the RSA Full provider type (signature + encryption).
const PROV_RSA_FULL: u32 = 1;
/// `PROV_DSS` — the DSS (DSA) signature provider type.
const PROV_DSS: u32 = 3;
/// `PROV_RSA_SCHANNEL` — the provider type SChannel uses.
const PROV_RSA_SCHANNEL: u32 = 12;
/// `PROV_DSS_DH` — DSS signatures plus Diffie-Hellman key exchange.
const PROV_DSS_DH: u32 = 13;
/// `PROV_RSA_AES` — RSA plus AES, the type Chromium's crypto code acquires.
const PROV_RSA_AES: u32 = 24;

/// `PP_ENUMALGS` — enumerate the provider's algorithms on `dwFlags`.
const PP_ENUMALGS: u64 = 1;
/// `PP_NAME` — the CSP's own name (ANSI, as every CSP string parameter is).
const PP_NAME: u64 = 4;
/// `PP_CONTAINER` — the key container name (ANSI).
const PP_CONTAINER: u64 = 6;
/// `PP_PROVTYPE` — the provider type as a `DWORD`.
const PP_PROVTYPE: u64 = 16;
/// `PP_ENUMALGS_EX` — the extended algorithm enumeration on `dwFlags`.
const PP_ENUMALGS_EX: u64 = 22;

/// `CRYPT_FIRST` — `dwFlags` for a `PP_ENUMALGS*` call that restarts the walk.
const CRYPT_FIRST: u64 = 1;

/// `ERROR_NO_MORE_ITEMS` — the terminator of every CSP enumeration.
const ERROR_NO_MORE_ITEMS: u32 = 259;

/// The CSPs `CryptEnumProviders*` reports.
///
/// Windows enumerates the providers installed for each type, which on a stock
/// system is this set; the order is the documented one for a machine with the
/// default CSPs registered, so a caller that takes the first match for a type
/// lands on the same CSP it would on Windows. Anything beyond — smart-card
/// and hardware CSPs, the third-party ones a store installs — is deliberately
/// absent: naming a provider WIE cannot back is worse than the shorter list.
const PROVIDERS: &[(u32, &str)] = &[
    (PROV_RSA_FULL, "Microsoft Base Cryptographic Provider v1.0"),
    (
        PROV_RSA_FULL,
        "Microsoft Enhanced Cryptographic Provider v1.0",
    ),
    (PROV_RSA_FULL, "Microsoft Strong Cryptographic Provider"),
    (
        PROV_RSA_AES,
        "Microsoft Enhanced RSA and AES Cryptographic Provider",
    ),
    (
        PROV_RSA_SCHANNEL,
        "Microsoft RSA SChannel Cryptographic Provider",
    ),
    (PROV_DSS, "Microsoft Base DSS Cryptographic Provider"),
    (
        PROV_DSS_DH,
        "Microsoft Base DSS and Diffie-Hellman Cryptographic Provider",
    ),
    (
        PROV_DSS_DH,
        "Microsoft Enhanced DSS and Diffie-Hellman Cryptographic Provider",
    ),
];

/// The distinct provider types behind [`PROVIDERS`], with the names
/// `CryptEnumProviderTypes*` prints for them.
const PROVIDER_TYPES: &[(u32, &str)] = &[
    (PROV_RSA_FULL, "RSA Full (Signature and Encryption)"),
    (PROV_RSA_AES, "RSA AES (Signature, Encryption and Schannel)"),
    (PROV_RSA_SCHANNEL, "RSA SChannel (Schannel)"),
    (PROV_DSS, "DSS (Signature)"),
    (PROV_DSS_DH, "DSS Diffie-Hellman (Key Exchange)"),
];

/// One algorithm the provider enumerates: the id, its key length in bits and
/// the name the CSP prints for it.
///
/// The list is exactly what this CSP can do — SHA-1, SHA-256, 3DES and 2-key
/// 3DES — because a caller enumerating algorithms uses the answer to decide
/// what to ask the provider for (and a caller told about RSA here would then
/// ask for an RSA key pair WIE cannot create).
#[derive(Debug, Clone, Copy)]
struct ProviderAlgorithm {
    /// `ALG_ID` the provider supports.
    algid: u64,
    /// Key length in bits (`dwBitLen` / `dwDefaultLen`).
    bits: u32,
    /// Name the CSP prints in `szName`.
    name: &'static str,
}

/// Field width of `szName` in both `PROV_ENUMALGS` and `PROV_ENUMALGS_EX`.
const PROV_ALG_NAME: usize = 20;

/// Largest name the `szName` field can hold, the NUL included.
const PROV_ALG_NAME_CAPACITY: usize = PROV_ALG_NAME - 1;

impl ProviderAlgorithm {
    /// `PROV_ENUMALGS` (wincrypt.h): `aiAlgid` at 0, `dwBitLen` at 4,
    /// `dwNameLen` at 8, `szName[20]` at 12 — 32 bytes.
    fn to_enumalgs(self) -> Vec<u8> {
        let mut buf = vec![0_u8; 32];
        self.write_header(&mut buf);
        if let Some(slot) = buf.get_mut(4..8) {
            slot.copy_from_slice(&self.bits.to_le_bytes());
        }
        self.write_name_len_at(&mut buf, 8);
        self.write_name_at(&mut buf, 12);
        buf
    }

    /// `PROV_ENUMALGS_EX` (wincrypt.h): `aiAlgid` at 0, `dwDefaultLen` at 4,
    /// `dwMinLen` at 8, `dwMaxLen` at 12, `dwProtocols` at 16, `dwNameLen` at
    /// 20, `szName[20]` at 24 — 44 bytes.
    ///
    /// `dwProtocols` is 0 for every entry: it names the *key exchange* family
    /// an algorithm belongs to, and none of WIE's hashed/cipher algorithms is
    /// one.
    fn to_enumalgs_ex(self) -> Vec<u8> {
        let mut buf = vec![0_u8; 44];
        self.write_header(&mut buf);
        for offset in [4_usize, 8, 12] {
            buf[offset..offset.saturating_add(4)].copy_from_slice(&self.bits.to_le_bytes());
        }
        self.write_name_len_at(&mut buf, 20);
        self.write_name_at(&mut buf, 24);
        buf
    }

    /// `aiAlgid`, the field both structures start with.
    fn write_header(self, buf: &mut [u8]) {
        let algid = u32::try_from(self.algid).unwrap_or_default();
        if let Some(slot) = buf.get_mut(0..4) {
            slot.copy_from_slice(&algid.to_le_bytes());
        }
    }

    /// `dwNameLen` — the bytes of `szName` that are valid, the NUL included.
    fn write_name_len_at(self, buf: &mut [u8], offset: usize) {
        let len = u32::try_from(self.name.len().saturating_add(1)).unwrap_or_default();
        if let Some(slot) = buf.get_mut(offset..offset.saturating_add(4)) {
            slot.copy_from_slice(&len.to_le_bytes());
        }
    }

    /// `szName` — a NUL-terminated name in a fixed 20-byte field.
    fn write_name_at(self, buf: &mut [u8], offset: usize) {
        let end = offset.saturating_add(PROV_ALG_NAME);
        let Some(field) = buf.get_mut(offset..end) else {
            return;
        };
        let bytes = self.name.as_bytes();
        let copied = bytes.len().min(PROV_ALG_NAME_CAPACITY);
        if let (Some(dest), Some(src)) = (field.get_mut(..copied), bytes.get(..copied)) {
            dest.copy_from_slice(src);
        }
    }
}

/// The provider's algorithms, in the order `PP_ENUMALGS`/`PP_ENUMALGS_EX`
/// enumerate them.
const PROV_ALGORITHMS: &[ProviderAlgorithm] = &[
    ProviderAlgorithm {
        algid: CALG_SHA1,
        bits: 160,
        name: "SHA1",
    },
    ProviderAlgorithm {
        algid: CALG_SHA_256,
        bits: 256,
        name: "SHA256",
    },
    ProviderAlgorithm {
        algid: CALG_3DES,
        bits: 168,
        name: "3DES",
    },
    ProviderAlgorithm {
        algid: CALG_3DES_112,
        bits: 112,
        name: "3DES-112",
    },
];

/// The CSP `CryptAcquireContext` gets when the caller names none: the first
/// provider of the requested type in [`PROVIDERS`], which is the default CSP
/// Windows would pick.
fn default_provider_for(prov_type: u32) -> Option<&'static str> {
    PROVIDERS
        .iter()
        .find(|(entry_type, _)| *entry_type == prov_type)
        .map(|(_, name)| *name)
}

/// A guest-visible hash object: algorithm + all data fed via `CryptHashData`.
#[derive(Debug)]
struct HashCtx {
    algorithm: Digest,
    data: Vec<u8>,
}

/// A guest-visible key object: the `ALG_ID` it was derived for, the key bytes,
/// and the CBC chaining block that carries across non-final `CryptEncrypt`
/// calls. The IV is zero on a fresh key, as the Microsoft providers do.
#[derive(Debug)]
struct KeyCtx {
    algid: u64,
    material: Vec<u8>,
    chain: [u8; TDES_BLOCK_SIZE],
}

/// A guest-visible `HCRYPTPROV`: the CSP `CryptAcquireContext` was asked for.
///
/// Kept rather than discarded because `CryptGetProvParam` has to answer
/// `PP_NAME` / `PP_PROVTYPE` / `PP_CONTAINER` with what the caller acquired —
/// a caller that probes the provider it holds (`CryptAcquireContext(NULL
/// container)`) sees the default container name it passed or the empty one it
/// did not.
#[derive(Debug)]
struct ProviderCtx {
    /// CSP name the caller requested, or the type's default CSP.
    name: String,
    /// `PROV_*` provider type.
    prov_type: u32,
    /// Key container name (`None` when the caller asked for the default).
    container: Option<String>,
    /// `PP_ENUMALGS` cursor: the index the next enumeration call returns.
    ///
    /// Per provider *and* per parameter, as Windows keeps it: a `CRYPT_FIRST`
    /// call restarts the walk, every other call continues it, and the index past
    /// the last entry is what makes the enumeration answer
    /// `ERROR_NO_MORE_ITEMS`. Without the cursor the flag has nowhere to go and
    /// the list can never end, which is an unbounded loop in the caller.
    enumalgs_next: usize,
    /// `PP_ENUMALGS_EX` cursor, separate from [`Self::enumalgs_next`].
    enumalgs_ex_next: usize,
    /// Outstanding references: one from `CryptAcquireContext`, one more per
    /// `CryptContextAddRef`. Windows releases the provider on the last
    /// `CryptReleaseContext`, and a caller that takes an extra reference before
    /// handing the handle to another component relies on that count, so a
    /// release that emptied the entry instead would drop a live provider.
    refs: u32,
}

/// Crypt provider / hash / key handle state, owned by this module.
#[derive(Debug)]
pub struct CryptState {
    /// Fake `HCRYPTPROV` handles handed out by `CryptAcquireContext`.
    providers: HashMap<u64, ProviderCtx>,
    /// Fake `HCRYPTHASH` handles → hash context.
    hashes: HashMap<u64, HashCtx>,
    /// Fake `HCRYPTKEY` handles → derived key material.
    keys: HashMap<u64, KeyCtx>,
    /// Fake `HCRYPTKEY` handles → imported public keys.
    public_keys: HashMap<u64, PublicKey>,
    /// Next handle value in the private crypto namespace.
    next_handle: u64,
}

impl Default for CryptState {
    fn default() -> Self {
        Self {
            providers: HashMap::new(),
            hashes: HashMap::new(),
            keys: HashMap::new(),
            public_keys: HashMap::new(),
            next_handle: FIRST_CRYPTO_HANDLE,
        }
    }
}

impl CryptState {
    /// Allocate a fresh fake provider handle for an acquired CSP.
    fn alloc_provider(&mut self, provider: ProviderCtx) -> u64 {
        self.next_handle += 1;
        let handle = self.next_handle;
        self.providers.insert(handle, provider);
        handle
    }

    /// Allocate a fresh fake hash handle for `algorithm`.
    fn alloc_hash(&mut self, algorithm: Digest) -> u64 {
        self.next_handle += 1;
        let handle = self.next_handle;
        self.hashes.insert(
            handle,
            HashCtx {
                algorithm,
                data: Vec::new(),
            },
        );
        handle
    }

    /// Allocate a fresh fake key handle backed by `material`, derived for
    /// `algid`.
    fn alloc_key(&mut self, algid: u64, material: Vec<u8>) -> u64 {
        self.next_handle += 1;
        let handle = self.next_handle;
        self.keys.insert(
            handle,
            KeyCtx {
                algid,
                material,
                chain: [0; TDES_BLOCK_SIZE],
            },
        );
        handle
    }
}

/// `BOOL CryptAcquireContextA(HCRYPTPROV *phProv, LPCSTR szContainer, LPCSTR
/// szProvider, DWORD dwProvType, DWORD dwFlags)` — ANSI form.
pub(crate) fn handle_crypt_acquire_context_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    acquire_context(ctx, false)
}

/// `BOOL CryptAcquireContextW(HCRYPTPROV *phProv, LPCWSTR szContainer, LPCWSTR
/// szProvider, DWORD dwProvType, DWORD dwFlags)` — wide form.
pub(crate) fn handle_crypt_acquire_context_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    acquire_context(ctx, true)
}

/// Shared `CryptAcquireContextA/W` body: record WHICH provider and container
/// the caller asked for and hand back a fresh fake handle.
///
/// The name and container are kept, not ignored: `CryptGetProvParam`'s
/// `PP_NAME` / `PP_CONTAINER` / `PP_PROVTYPE` answer with what the caller
/// acquired, and a caller that acquires a named CSP then reads back a different
/// name has no way to tell that from a broken provider. Creating a real key
/// container is not something this provider does — there is no key pair behind
/// the handle — so a named container is remembered as a string only.
fn acquire_context(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let ph_prov = engine.read_rcx()?;
    let container_va = engine.read_rdx()?;
    let provider_va = engine.read_r8()?;
    let prov_type_raw = engine.read_r9()?;
    let _flags = arg(engine, 4)?;

    let container = read_name(engine, container_va, wide)?;
    let requested = read_name(engine, provider_va, wide)?;
    let prov_type = u32::try_from(prov_type_raw & u64::from(u32::MAX))
        .context("CryptAcquireContext dwProvType")?;
    let name = requested
        .filter(|name| !name.is_empty())
        .or_else(|| default_provider_for(prov_type).map(str::to_owned))
        .unwrap_or_default();
    let handle = ctx.state.crypto().alloc_provider(ProviderCtx {
        name,
        prov_type,
        container: container.filter(|container| !container.is_empty()),
        enumalgs_next: 0,
        enumalgs_ex_next: 0,
        refs: 1,
    });
    engine.mem_write(ph_prov, &handle.to_le_bytes())?;
    ctx.finish(1)
}

/// A NUL-terminated provider/container argument, `None` for a NULL pointer.
fn read_name(
    engine: &mut dyn wie_cpu::CpuEngine,
    name_va: u64,
    wide: bool,
) -> Result<Option<String>> {
    if name_va == 0 {
        return Ok(None);
    }
    crate::guest_string::read_arg_string(engine, name_va, wide).map(Some)
}

/// `BOOL CryptReleaseContext(HCRYPTPROV hProv, DWORD dwFlags)`
///
/// Drops one reference; the provider itself goes away with the last one. A
/// handle WIE never issued is an invalid handle, as on Windows.
pub(crate) fn handle_crypt_release_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_prov = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let released = {
        let crypto = ctx.state.crypto();
        match crypto.providers.get_mut(&h_prov) {
            Some(provider) => {
                provider.refs = provider.refs.saturating_sub(1);
                let last = provider.refs == 0;
                if last {
                    crypto.providers.remove(&h_prov);
                }
                true
            }
            None => false,
        }
    };
    if !released {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    ctx.finish(1)
}

/// `BOOL CryptContextAddRef(HCRYPTPROV hProv, DWORD *pdwReserved, DWORD
/// dwFlags)`
///
/// One more reference on a provider WIE issued. `pdwReserved` must be NULL and
/// `dwFlags` zero, which is what the API documents; a caller that passes
/// anything else gets `ERROR_INVALID_PARAMETER` rather than a silent success,
/// because the flags have no meaning WIE could honour.
///
/// Chromium's network service reaches this through the certificate code and,
/// before it existed, took an `unsupported WinAPI call` stop that ended the
/// guest worker thread mid-task.
pub(crate) fn handle_crypt_context_add_ref(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_prov = engine.read_rcx()?;
    let reserved = engine.read_rdx()?;
    let flags = engine.read_r8()?;
    if reserved != 0 || flags != 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let added = match ctx.state.crypto().providers.get_mut(&h_prov) {
        Some(provider) => {
            provider.refs = provider.refs.saturating_add(1);
            true
        }
        None => false,
    };
    if !added {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `BOOL CryptGenRandom(HCRYPTPROV hProv, DWORD dwLen, BYTE *pbBuffer)`
///
/// Fills `pbBuffer` with `dwLen` bytes of real entropy from `/dev/urandom`.
pub(crate) fn handle_crypt_gen_random(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _h_prov = engine.read_rcx()?;
    let dw_len_raw = engine.read_rdx()?;
    let pb_buffer = engine.read_r8()?;
    let dw_len = u32::try_from(dw_len_raw & u64::from(u32::MAX)).context("CryptGenRandom dwLen")?;
    let len = usize::try_from(dw_len)?;
    if len > 0 {
        let mut entropy = vec![0_u8; len];
        fill_entropy(&mut entropy)?;
        engine.mem_write(pb_buffer, &entropy)?;
    }
    ctx.finish(1)
}

/// `BOOL CryptCreateHash(HCRYPTPROV hProv, ALG_ID Algid, HCRYPTKEY hKey,
/// DWORD dwFlags, HCRYPTHASH *phHash)`
///
/// Maps `Algid` to a real hash algorithm; unknown ids fail with `NTE_BAD_ALGID`.
pub(crate) fn handle_crypt_create_hash(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _h_prov = engine.read_rcx()?;
    let algid = engine.read_rdx()?;
    let _h_key = engine.read_r8()?;
    let _flags = engine.read_r9()?;
    let ph_hash = arg(engine, 4)?;

    let algorithm = match algid {
        CALG_MD5 => Digest::Md5,
        CALG_SHA1 => Digest::Sha1,
        CALG_SHA_256 => Digest::Sha256,
        CALG_SHA_384 => Digest::Sha384,
        CALG_SHA_512 => Digest::Sha512,
        _ => {
            ctx.state.process.last_error = NTE_BAD_ALGID;
            return ctx.finish(0);
        }
    };

    let handle = ctx.state.crypto().alloc_hash(algorithm);
    engine.mem_write(ph_hash, &handle.to_le_bytes())?;
    ctx.finish(1)
}

/// `BOOL CryptDestroyHash(HCRYPTHASH hHash)`
pub(crate) fn handle_crypt_destroy_hash(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_hash = engine.read_rcx()?;
    ctx.state.crypto().hashes.remove(&h_hash);
    ctx.finish(1)
}

/// `BOOL CryptHashData(HCRYPTHASH hHash, const BYTE *pbData, DWORD dwDataLen,
/// DWORD dwFlags)`
///
/// Appends the guest bytes to the hash context's accumulated data.
pub(crate) fn handle_crypt_hash_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_hash = engine.read_rcx()?;
    let pb_data = engine.read_rdx()?;
    let dw_len_raw = engine.read_r8()?;
    let _flags = engine.read_r9()?;
    let dw_len =
        u32::try_from(dw_len_raw & u64::from(u32::MAX)).context("CryptHashData dwDataLen")?;
    let len = usize::try_from(dw_len)?;

    if len > 0 {
        let mut chunk = vec![0_u8; len];
        engine.mem_read(pb_data, &mut chunk)?;
        let found = {
            let state = ctx.state.crypto();
            if let Some(hash_ctx) = state.hashes.get_mut(&h_hash) {
                hash_ctx.data.extend_from_slice(&chunk);
                true
            } else {
                false
            }
        };
        if !found {
            ctx.state.process.last_error = NTE_BAD_HASH;
            return ctx.finish(0);
        }
    }
    ctx.finish(1)
}

/// `BOOL CryptGetHashParam(HCRYPTHASH hHash, DWORD dwParam, BYTE *pbData,
/// DWORD *pdwDataLen, DWORD dwFlags)`
///
/// `HP_HASHVAL` computes the digest on demand, copies
/// `min(digest_len, *pdwDataLen)` bytes into `pbData` (skipped when `pbData`
/// is `NULL` — the length probe), and reports the full digest length in
/// `*pdwDataLen`.
pub(crate) fn handle_crypt_get_hash_param(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_hash = engine.read_rcx()?;
    let dw_param = engine.read_rdx()?;
    let pb_data = engine.read_r8()?;
    let pdw_data_len = engine.read_r9()?;
    let _flags = arg(engine, 4)?;

    if !matches!(dw_param, HP_ALGID | HP_HASHVAL | HP_HASHSIZE) {
        tracing::warn!(dw_param, "CryptGetHashParam: unsupported parameter");
        ctx.state.process.last_error = NTE_BAD_PARAM;
        return ctx.finish(0);
    }

    // Caller-supplied buffer size, read before touching the hash table.
    let mut len_bytes = [0_u8; 4];
    engine.mem_read(pdw_data_len, &mut len_bytes)?;
    let caller_len = u32::from_le_bytes(len_bytes);

    let digest: Option<Vec<u8>> = ctx
        .state
        .crypto()
        .hashes
        .get(&h_hash)
        .map(compute_digest)
        .transpose()?;
    let Some(digest) = digest else {
        ctx.state.process.last_error = NTE_BAD_HASH;
        return ctx.finish(0);
    };
    let algorithm = ctx
        .state
        .crypto()
        .hashes
        .get(&h_hash)
        .map(|hash_ctx| hash_ctx.algorithm);

    // Wine crypt32's CryptProtectData probes HP_ALGID / HP_HASHSIZE besides
    // the value itself; both are DWORDs.
    let value = match dw_param {
        HP_ALGID => {
            let algid = match algorithm {
                Some(Digest::Md5) => CALG_MD5,
                Some(Digest::Sha256) => CALG_SHA_256,
                Some(Digest::Sha384) => CALG_SHA_384,
                Some(Digest::Sha512) => CALG_SHA_512,
                Some(Digest::Sha1) | None => CALG_SHA1,
            };
            u32::try_from(algid)
                .context("ALG_ID exceeds a DWORD")?
                .to_le_bytes()
                .to_vec()
        }
        HP_HASHSIZE => u32::try_from(digest.len())
            .context("digest length exceeds a DWORD")?
            .to_le_bytes()
            .to_vec(),
        _ => digest,
    };

    let value_len = value.len();
    if pb_data != 0 {
        let copy_len = value_len.min(usize::try_from(caller_len)?);
        if let Some(to_copy) = value.get(..copy_len) {
            engine.mem_write(pb_data, to_copy)?;
        }
    }
    let full_len = u32::try_from(value_len).context("value length exceeds a DWORD")?;
    engine.mem_write(pdw_data_len, &full_len.to_le_bytes())?;
    ctx.finish(1)
}

/// `BOOL CryptGetProvParam(HCRYPTPROV hProv, DWORD dwParam, BYTE *pbData,
/// DWORD *pdwDataLen, DWORD dwFlags)`
///
/// Answers the parameters a caller can actually observe from a provider it
/// acquired — `PP_NAME`, `PP_CONTAINER`, `PP_PROVTYPE` and the two algorithm
/// enumerations — under the CSP size-query contract (`pbData == NULL` asks for
/// the size; a short buffer reports the required size and `ERROR_MORE_DATA`;
/// `PP_ENUMALGS*` walks the list on `dwFlags` and ends in
/// `ERROR_NO_MORE_ITEMS`).
///
/// What it does *not* answer is every other `PP_*` (key exchange algorithms,
/// the signature/session key sizes of a CSP whose key pair WIE cannot create):
/// those stay `NTE_BAD_TYPE` with a warning, because a plausible-looking zero
/// there is a lie a caller acts on.
pub(crate) fn handle_crypt_get_prov_param(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_prov = engine.read_rcx()?;
    let dw_param = engine.read_rdx()?;
    let pb_data = engine.read_r8()?;
    let pdw_data_len = engine.read_r9()?;
    let flags = arg(engine, 4)?;

    if pdw_data_len == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let provider = ctx.state.crypto().providers.get(&h_prov).map(|provider| {
        (
            provider.name.clone(),
            provider.prov_type,
            provider.container.clone(),
            provider.enumalgs_next,
            provider.enumalgs_ex_next,
        )
    });
    let Some((name, prov_type, container, enumalgs_next, enumalgs_ex_next)) = provider else {
        // No `NTE_*` code names a bad provider handle in this crate's set, and
        // a caller holding a live handle never reaches this: report the Win32
        // invalid-handle error rather than inventing one.
        tracing::warn!(
            h_prov,
            dw_param,
            "CryptGetProvParam: unknown provider handle"
        );
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };

    // The enumeration entry a `PP_ENUMALGS*` call reads, and the cursor to
    // commit once the value is actually delivered — see the cursor note on
    // [`ProviderCtx::enumalgs_next`].
    let mut advance_to: Option<(bool, usize)> = None;
    let value = match dw_param {
        PP_NAME => ansi_c_string(&name),
        PP_CONTAINER => ansi_c_string(container.as_deref().unwrap_or_default()),
        PP_PROVTYPE => prov_type.to_le_bytes().to_vec(),
        PP_ENUMALGS | PP_ENUMALGS_EX => {
            let extended = dw_param == PP_ENUMALGS_EX;
            // `dwFlags` is a cursor COMMAND, not an index: `CRYPT_FIRST`
            // restarts the walk, anything else continues it. Reading the flag as
            // the index (what this handler did) can never exhaust the list —
            // `CryptGetProvParam(PP_ENUMALGS, CRYPT_NEXT)` returns the same entry
            // forever, which is an unbounded guest loop with no WinAPI stop gap
            // to interrupt it. Wine's `crypt32!is_supported_algid` is written
            // exactly that way, and it is what spun the VSCodium parent.
            let cursor = if flags & CRYPT_FIRST != 0 {
                0
            } else if extended {
                enumalgs_ex_next
            } else {
                enumalgs_next
            };
            let Some(entry) = PROV_ALGORITHMS.get(cursor) else {
                ctx.state.process.last_error = ERROR_NO_MORE_ITEMS;
                return ctx.finish(0);
            };
            advance_to = Some((extended, cursor.saturating_add(1)));
            if extended {
                entry.to_enumalgs_ex()
            } else {
                entry.to_enumalgs()
            }
        }
        _ => {
            tracing::warn!(
                h_prov,
                dw_param,
                "CryptGetProvParam: parameter is not modelled, reporting NTE_BAD_TYPE"
            );
            ctx.state.process.last_error = NTE_BAD_TYPE;
            return ctx.finish(0);
        }
    };

    // The CSP contract: a NULL buffer is the length probe, a buffer too small
    // for the value reports the size it needs, a sufficient one gets the value.
    let mut len_bytes = [0_u8; 4];
    engine.mem_read(pdw_data_len, &mut len_bytes)?;
    let caller_len = u32::from_le_bytes(len_bytes);
    let required =
        u32::try_from(value.len()).context("provider parameter length exceeds a DWORD")?;
    engine.mem_write(pdw_data_len, &required.to_le_bytes())?;
    if pb_data == 0 {
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    if caller_len < required {
        ctx.state.process.last_error = ERROR_MORE_DATA;
        return ctx.finish(0);
    }
    engine
        .mem_write(pb_data, &value)
        .context("failed to write the provider parameter value")?;
    // Only a DELIVERED entry advances the walk: a size probe (`pbData == NULL`)
    // and a short buffer both leave the cursor where it was, so the caller's
    // retry reads the same entry instead of skipping one.
    if let Some((extended, next)) = advance_to
        && let Some(provider) = ctx.state.crypto().providers.get_mut(&h_prov)
    {
        if extended {
            provider.enumalgs_ex_next = next;
        } else {
            provider.enumalgs_next = next;
        }
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `BOOL CryptEnumProvidersA/W(DWORD dwIndex, DWORD *pdwReserved, DWORD
/// dwFlags, DWORD *pdwProvType, LPSTR/LPWSTR szProvName, DWORD *pcbProvName)`
///
/// Walks [`PROVIDERS`] by `dwIndex`. The contract is the CSP one: `pdwReserved`
/// must be NULL and `dwFlags` zero, `szProvName == NULL` is the size probe
/// (`*pcbProvName` is *bytes*, the NUL included), a short buffer reports the
/// size it needed with `ERROR_MORE_DATA`, and an index past the end is
/// `ERROR_NO_MORE_ITEMS` — the terminator every `CryptEnum*` loop is written
/// against.
pub(crate) fn handle_crypt_enum_providers(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let index = engine.read_rcx()? & u64::from(u32::MAX);
    let pdw_reserved = engine.read_rdx()?;
    let flags = engine.read_r8()?;
    let pdw_prov_type = engine.read_r9()?;
    let sz_prov_name = arg(engine, 4)?;
    let pcb_prov_name = arg(engine, 5)?;

    if pdw_reserved != 0 || flags != 0 || pdw_prov_type == 0 || pcb_prov_name == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let Some(&(prov_type, name)) = PROVIDERS.get(usize::try_from(index).unwrap_or(usize::MAX))
    else {
        ctx.state.process.last_error = ERROR_NO_MORE_ITEMS;
        return ctx.finish(0);
    };
    engine.mem_write(pdw_prov_type, &prov_type.to_le_bytes())?;
    ctx.state.process.last_error = 0;
    answer_enumerated_name(ctx, sz_prov_name, pcb_prov_name, name, wide)
}

/// `BOOL CryptEnumProviderTypesA/W(DWORD dwIndex, DWORD *pdwReserved, DWORD
/// dwFlags, DWORD *pdwProvType, LPSTR/LPWSTR szTypeName, DWORD *pcbTypeName)`
///
/// The same enumeration over the *distinct* provider types [`PROVIDERS`]
/// covers, which is what a caller probes with before it asks which CSPs serve
/// them.
pub(crate) fn handle_crypt_enum_provider_types(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let index = engine.read_rcx()? & u64::from(u32::MAX);
    let pdw_reserved = engine.read_rdx()?;
    let flags = engine.read_r8()?;
    let pdw_prov_type = engine.read_r9()?;
    let sz_type_name = arg(engine, 4)?;
    let pcb_type_name = arg(engine, 5)?;

    if pdw_reserved != 0 || flags != 0 || pdw_prov_type == 0 || pcb_type_name == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let Some(&(prov_type, name)) = PROVIDER_TYPES.get(usize::try_from(index).unwrap_or(usize::MAX))
    else {
        ctx.state.process.last_error = ERROR_NO_MORE_ITEMS;
        return ctx.finish(0);
    };
    engine.mem_write(pdw_prov_type, &prov_type.to_le_bytes())?;
    ctx.state.process.last_error = 0;
    answer_enumerated_name(ctx, sz_type_name, pcb_type_name, name, wide)
}

/// The tail every `CryptEnumProviders*`/`CryptEnumProviderTypes*` shares: the
/// size probe, the short-buffer report and the copy.
fn answer_enumerated_name(
    ctx: &mut HandlerContext<'_>,
    name_va: u64,
    pcb_name: u64,
    name: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // `pcbProvName` is a byte count on both A and W, the terminator included.
    let units = name.encode_utf16().count();
    let required = u32::try_from(if wide {
        units.saturating_add(1).saturating_mul(2)
    } else {
        name.len().saturating_add(1)
    })
    .context("provider name length exceeds a DWORD")?;
    if name_va == 0 {
        engine.mem_write(pcb_name, &required.to_le_bytes())?;
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    let caller_len = {
        let mut bytes = [0_u8; 4];
        engine.mem_read(pcb_name, &mut bytes)?;
        u32::from_le_bytes(bytes)
    };
    engine.mem_write(pcb_name, &required.to_le_bytes())?;
    if caller_len < required {
        ctx.state.process.last_error = ERROR_MORE_DATA;
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    if wide {
        crate::guest_string::write_utf16_c_string(
            engine,
            name_va,
            usize::try_from(required / 2).context("provider name exceeds usize")?,
            name,
        )?;
    } else {
        crate::guest_string::write_ansi_c_string(
            engine,
            name_va,
            usize::try_from(required).context("provider name exceeds usize")?,
            name,
        )?;
    }
    ctx.finish(1)
}

/// `name` as the ANSI C string CryptoAPI parameter strings are: provider and
/// container names are `CHAR` buffers even through the W entry points.
fn ansi_c_string(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len().saturating_add(1));
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(0);
    bytes
}

/// `BOOL CryptSetHashParam(HCRYPTHASH hHash, DWORD dwParam, const BYTE *pbData,
/// DWORD dwFlags)`
///
/// `HP_HASHVAL` is the only parameter Windows allows here, and it would replace
/// a digest this provider computes rather than stores — so it is refused with
/// `NTE_BAD_TYPE` instead of silently ignoring the caller's bytes.
pub(crate) fn handle_crypt_set_hash_param(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_hash = engine.read_rcx()?;
    let dw_param = engine.read_rdx()?;
    let _pb_data = engine.read_r8()?;
    let _flags = engine.read_r9()?;
    tracing::warn!(
        h_hash,
        dw_param,
        "CryptSetHashParam: setting a hash parameter is not modelled, reporting NTE_BAD_TYPE"
    );
    ctx.state.process.last_error = NTE_BAD_TYPE;
    ctx.finish(0)
}

/// `BOOL CryptSignHashW(HCRYPTHASH hHash, DWORD dwKeySpec, LPCWSTR
/// szDescription, DWORD dwFlags, BYTE *pbSignature, DWORD *pdwSigLen)`
///
/// WIE's provider derives symmetric keys only, so there is no private key to
/// sign with: `NTE_BAD_KEY` is what a caller gets, and its fallback path (no
/// signature available) is the one that works without a signing key.
pub(crate) fn handle_crypt_sign_hash_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_hash = engine.read_rcx()?;
    let dw_key_spec = engine.read_rdx()?;
    let _description = engine.read_r8()?;
    let _flags = engine.read_r9()?;
    let _pb_signature = arg(engine, 4)?;
    let _pdw_sig_len = arg(engine, 5)?;
    tracing::warn!(
        h_hash,
        dw_key_spec,
        "CryptSignHashW: no signing key in this provider, reporting NTE_BAD_KEY"
    );
    ctx.state.process.last_error = NTE_BAD_KEY;
    ctx.finish(0)
}

/// `BOOL CryptDeriveKey(HCRYPTPROV hProv, ALG_ID Algid, HCRYPTHASH hBaseData,
/// DWORD dwFlags, HCRYPTKEY *phKey)`
///
/// Derives a session key handle from the digest of `hBaseData` and writes the
/// fake `HCRYPTKEY` handle to `*phKey`. Fails with `ERROR_INVALID_PARAMETER`
/// when `phKey` is `NULL`, or `NTE_BAD_HASH` when `hBaseData` is not an active
/// hash handle. The `ALG_ID` is kept on the key so `CryptEncrypt` knows both the
/// key width and the cipher.
pub(crate) fn handle_crypt_derive_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _h_prov = engine.read_rcx()?;
    let algid = engine.read_rdx()?;
    let h_base_data = engine.read_r8()?;
    let _flags = engine.read_r9()?;
    let ph_key = arg(engine, 4)?;

    if ph_key == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let digest: Option<Vec<u8>> = ctx
        .state
        .crypto()
        .hashes
        .get(&h_base_data)
        .map(compute_digest)
        .transpose()?;
    let Some(digest) = digest else {
        ctx.state.process.last_error = NTE_BAD_HASH;
        return ctx.finish(0);
    };

    let material = derive_key_material(algid, &digest);
    let handle = ctx.state.crypto().alloc_key(algid, material);
    engine.mem_write(ph_key, &handle.to_le_bytes())?;
    ctx.finish(1)
}

/// The RSA key in a `PUBLICKEYBLOB`: `BLOBHEADER` (type, version, algorithm),
/// `RSAPUBKEY` (magic, bits, exponent), then the modulus, little-endian.
fn public_key_blob(blob: &[u8]) -> Option<PublicKey> {
    const PUBLICKEYBLOB: u8 = 6;
    let dword = |at: usize| {
        let bytes = blob.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    if blob.first() != Some(&PUBLICKEYBLOB) || blob.get(8..12) != Some(b"RSA1") {
        return None;
    }
    let size = usize::try_from(dword(12)?.div_ceil(8)).ok()?;
    let mut modulus = blob.get(20..size.checked_add(20)?)?.to_vec();
    modulus.reverse();
    PublicKey::rsa(&modulus, &dword(16)?.to_be_bytes())
}

/// `BOOL CryptImportKey(HCRYPTPROV hProv, const BYTE *pbData, DWORD dwDataLen,
/// HCRYPTKEY hPubKey, DWORD dwFlags, HCRYPTKEY *phKey)`
///
/// shortcut: RSA public keys only, what `crypt32` checks a certificate with; add
/// the other blobs when a program keeps its keys in one.
pub(crate) fn handle_crypt_import_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const MAX_BLOB: u64 = 4096;
    let engine = &mut *ctx.engine;
    let data = engine.read_rdx()?;
    let length = engine.read_r8()? & u64::from(u32::MAX);
    let ph_key = arg(engine, 5)?;
    let mut blob = vec![0; usize::try_from(length.min(MAX_BLOB))?];
    engine.mem_read(data, &mut blob)?;
    let Some(key) = public_key_blob(&blob) else {
        tracing::warn!(
            kind = blob.first(),
            "CryptImportKey: key blob not supported"
        );
        ctx.state.process.last_error = NTE_BAD_TYPE;
        return ctx.finish(0);
    };
    let crypto = ctx.state.crypto();
    crypto.next_handle += 1;
    let handle = crypto.next_handle;
    crypto.public_keys.insert(handle, key);
    ctx.engine.mem_write(ph_key, &handle.to_le_bytes())?;
    ctx.finish(1)
}

/// `BOOL CryptVerifySignatureA/W(HCRYPTHASH hHash, const BYTE *pbSignature,
/// DWORD dwSigLen, HCRYPTKEY hPubKey, LPCTSTR szDescription, DWORD dwFlags)`
pub(crate) fn handle_crypt_verify_signature(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const NTE_BAD_SIGNATURE: u32 = 0x8009_0006;
    const MAX_SIGNATURE: u64 = 4096;
    let engine = &mut *ctx.engine;
    let h_hash = engine.read_rcx()?;
    let data = engine.read_rdx()?;
    let length = engine.read_r8()? & u64::from(u32::MAX);
    let h_key = engine.read_r9()?;
    let mut signature = vec![0; usize::try_from(length.min(MAX_SIGNATURE))?];
    engine.mem_read(data, &mut signature)?;
    // The CryptoAPI keeps its numbers little-endian.
    signature.reverse();
    let crypto = ctx.state.crypto();
    let error = match (crypto.hashes.get(&h_hash), crypto.public_keys.get(&h_key)) {
        (None, _) => NTE_BAD_HASH,
        (_, None) => NTE_BAD_KEY,
        (Some(hash), Some(key)) => {
            let digest = compute_digest(hash)?;
            if key.verify(Some(hash.algorithm), &digest, &signature) {
                return ctx.finish(1);
            }
            NTE_BAD_SIGNATURE
        }
    };
    ctx.state.process.last_error = error;
    ctx.finish(0)
}

/// `BOOL CryptDestroyKey(HCRYPTKEY hKey)`
pub(crate) fn handle_crypt_destroy_key(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_key = engine.read_rcx()?;
    let crypto = ctx.state.crypto();
    if crypto.keys.remove(&h_key).is_none() && crypto.public_keys.remove(&h_key).is_none() {
        ctx.state.process.last_error = NTE_BAD_KEY;
        return ctx.finish(0);
    }
    ctx.finish(1)
}

/// `BOOL CryptEncrypt(HCRYPTKEY hKey, HCRYPTHASH hHash, BOOL Final, DWORD
/// dwFlags, BYTE *pbData, DWORD *pdwDataLen, DWORD dwBufLen)`
///
/// 3DES in CBC mode over a zero IV, padding in the last block when `Final` is
/// set and keeping the chaining state on the key between non-final calls.
/// `hHash`, when given, receives the plaintext — Windows hashes what the caller
/// hands in, not the ciphertext, and Wine's `crypt32` relies on that for its
/// integrity block.
pub(crate) fn handle_crypt_encrypt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_key = engine.read_rcx()?;
    let h_hash = engine.read_rdx()?;
    let final_block = engine.read_r8()? != 0;
    let _flags = engine.read_r9()?;
    let pb_data = arg(engine, 4)?;
    let pdw_data_len = arg(engine, 5)?;
    let dw_buf_len = arg(engine, 6)?;

    let plain_len = usize::try_from(read_guest_u32(&mut *engine, pdw_data_len)?)?;

    let key = key_snapshot(ctx.state.crypto(), h_key);
    let Some((algid, material, chain)) = key else {
        ctx.state.process.last_error = NTE_BAD_KEY;
        return ctx.finish(0);
    };
    if tdes_key_len(algid).is_none() {
        ctx.state.process.last_error = NTE_BAD_ALGID;
        return ctx.finish(0);
    }

    // `Final` always appends a whole padding block; an intermediate call must
    // hand over whole blocks, since the length it reports is what lands.
    let output_len = if final_block {
        (plain_len / TDES_BLOCK_SIZE + 1) * TDES_BLOCK_SIZE
    } else if plain_len.is_multiple_of(TDES_BLOCK_SIZE) {
        plain_len
    } else {
        ctx.state.process.last_error = NTE_BAD_DATA;
        return ctx.finish(0);
    };

    // The size probe (`pbData == NULL`) and a short buffer report the required
    // length instead of encrypting; nothing is hashed either way.
    if pb_data == 0 || usize::try_from(dw_buf_len & u64::from(u32::MAX))? < output_len {
        write_guest_u32(&mut *engine, pdw_data_len, output_len)?;
        ctx.state.process.last_error = ERROR_MORE_DATA;
        return ctx.finish(0);
    }

    let mut buffer = vec![0_u8; plain_len];
    engine.mem_read(pb_data, &mut buffer)?;

    if h_hash != 0 && !hash_append(ctx.state.crypto(), h_hash, &buffer) {
        ctx.state.process.last_error = NTE_BAD_HASH;
        return ctx.finish(0);
    }

    let mut chain = chain;
    if let Err(err) = cbc_encrypt(algid, &material, &mut chain, &mut buffer, final_block) {
        ctx.state.process.last_error = err.nte();
        return ctx.finish(0);
    }

    if let Some(key_ctx) = ctx.state.crypto().keys.get_mut(&h_key) {
        key_ctx.chain = if final_block {
            [0; TDES_BLOCK_SIZE]
        } else {
            chain
        };
    }
    engine.mem_write(pb_data, &buffer)?;
    write_guest_u32(&mut *engine, pdw_data_len, buffer.len())?;
    ctx.finish(1)
}

/// `BOOL CryptDecrypt(HCRYPTKEY hKey, HCRYPTHASH hHash, BOOL Final, DWORD
/// dwFlags, BYTE *pbData, DWORD *pdwDataLen)`
///
/// Decrypts in place, validates and strips the PKCS#5 padding on `Final`, and
/// feeds the recovered plaintext to `hHash` when one is given.
pub(crate) fn handle_crypt_decrypt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let h_key = engine.read_rcx()?;
    let h_hash = engine.read_rdx()?;
    let final_block = engine.read_r8()? != 0;
    let _flags = engine.read_r9()?;
    let pb_data = arg(engine, 4)?;
    let pdw_data_len = arg(engine, 5)?;

    let cipher_len = usize::try_from(read_guest_u32(&mut *engine, pdw_data_len)?)?;

    let key = key_snapshot(ctx.state.crypto(), h_key);
    let Some((algid, material, chain)) = key else {
        ctx.state.process.last_error = NTE_BAD_KEY;
        return ctx.finish(0);
    };
    if tdes_key_len(algid).is_none() {
        ctx.state.process.last_error = NTE_BAD_ALGID;
        return ctx.finish(0);
    }
    if !cipher_len.is_multiple_of(TDES_BLOCK_SIZE) {
        ctx.state.process.last_error = NTE_BAD_DATA;
        return ctx.finish(0);
    }

    let mut buffer = vec![0_u8; cipher_len];
    if cipher_len > 0 {
        if pb_data == 0 {
            ctx.state.process.last_error = NTE_BAD_DATA;
            return ctx.finish(0);
        }
        engine.mem_read(pb_data, &mut buffer)?;
    }

    let mut chain = chain;
    if let Err(err) = cbc_decrypt(algid, &material, &mut chain, &mut buffer, final_block) {
        ctx.state.process.last_error = err.nte();
        return ctx.finish(0);
    }

    if h_hash != 0 && !buffer.is_empty() && !hash_append(ctx.state.crypto(), h_hash, &buffer) {
        ctx.state.process.last_error = NTE_BAD_HASH;
        return ctx.finish(0);
    }

    if let Some(key_ctx) = ctx.state.crypto().keys.get_mut(&h_key) {
        key_ctx.chain = if final_block {
            [0; TDES_BLOCK_SIZE]
        } else {
            chain
        };
    }
    if !buffer.is_empty() {
        engine.mem_write(pb_data, &buffer)?;
    }
    write_guest_u32(&mut *engine, pdw_data_len, buffer.len())?;
    ctx.finish(1)
}

/// Copy out a key's algorithm, material and chaining block, or `None` for an
/// unknown handle. The copy keeps the handle table free to be borrowed mutably
/// while the guest buffers are read and written.
fn key_snapshot(
    state: &mut CryptState,
    handle: u64,
) -> Option<(u64, Vec<u8>, [u8; TDES_BLOCK_SIZE])> {
    state
        .keys
        .get(&handle)
        .map(|key_ctx| (key_ctx.algid, key_ctx.material.clone(), key_ctx.chain))
}

/// Append `data` to the hash `handle` the way `CryptHashData` does. Returns
/// false when the handle is unknown.
fn hash_append(state: &mut CryptState, handle: u64, data: &[u8]) -> bool {
    state
        .hashes
        .get_mut(&handle)
        .map(|hash_ctx| hash_ctx.data.extend_from_slice(data))
        .is_some()
}

/// Read a guest `DWORD`.
fn read_guest_u32(engine: &mut dyn CpuEngine, va: u64) -> Result<u32> {
    let mut bytes = [0_u8; 4];
    engine.mem_read(va, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

/// Write a length back through a guest `DWORD *`.
fn write_guest_u32(engine: &mut dyn CpuEngine, va: u64, value: usize) -> Result<()> {
    let value = u32::try_from(value).context("crypt length exceeds a DWORD")?;
    engine.mem_write(va, &value.to_le_bytes())?;
    Ok(())
}

/// Key width `algid` implies, or `None` when the CSP has no cipher for it — the
/// two 3DES keying options are the only ones the guest may encrypt with here.
fn tdes_key_len(algid: u64) -> Option<usize> {
    match algid {
        CALG_3DES => Some(24),
        CALG_3DES_112 => Some(16),
        _ => None,
    }
}

/// A cipher failure, reported to the guest as its `NTE_*` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CipherError {
    BadAlgid,
    BadData,
}

impl CipherError {
    fn nte(self) -> u32 {
        match self {
            Self::BadAlgid => NTE_BAD_ALGID,
            Self::BadData => NTE_BAD_DATA,
        }
    }
}

/// Both 3DES keying options behind one 8-byte block interface, so the CBC loop
/// is written once.
enum Tdes {
    Ede3(TdesEde3),
    Ede2(TdesEde2),
}

impl Tdes {
    /// Build the cipher named by `algid` from an already-sized key.
    fn new(algid: u64, material: &[u8]) -> std::result::Result<Self, CipherError> {
        match algid {
            CALG_3DES => TdesEde3::new_from_slice(material)
                .map(Self::Ede3)
                .map_err(|_| CipherError::BadData),
            CALG_3DES_112 => TdesEde2::new_from_slice(material)
                .map(Self::Ede2)
                .map_err(|_| CipherError::BadData),
            _ => Err(CipherError::BadAlgid),
        }
    }

    fn encrypt_block(&self, block: &mut [u8; TDES_BLOCK_SIZE]) {
        match self {
            Self::Ede3(cipher) => {
                let mut buffer = Block::<TdesEde3>::from(*block);
                cipher.encrypt_block(&mut buffer);
                block.copy_from_slice(&buffer);
            }
            Self::Ede2(cipher) => {
                let mut buffer = Block::<TdesEde2>::from(*block);
                cipher.encrypt_block(&mut buffer);
                block.copy_from_slice(&buffer);
            }
        }
    }

    fn decrypt_block(&self, block: &mut [u8; TDES_BLOCK_SIZE]) {
        match self {
            Self::Ede3(cipher) => {
                let mut buffer = Block::<TdesEde3>::from(*block);
                cipher.decrypt_block(&mut buffer);
                block.copy_from_slice(&buffer);
            }
            Self::Ede2(cipher) => {
                let mut buffer = Block::<TdesEde2>::from(*block);
                cipher.decrypt_block(&mut buffer);
                block.copy_from_slice(&buffer);
            }
        }
    }
}

/// CBC-encrypt `data` in place, XORing each block with `chain` (the previous
/// ciphertext block, zero for the first) and leaving the last ciphertext block
/// in `chain`. `final_block` appends PKCS#5 padding, always a full block so an
/// exact multiple of the block size still gets one.
fn cbc_encrypt(
    algid: u64,
    material: &[u8],
    chain: &mut [u8; TDES_BLOCK_SIZE],
    data: &mut Vec<u8>,
    final_block: bool,
) -> std::result::Result<(), CipherError> {
    let cipher = Tdes::new(algid, material)?;
    if final_block {
        let pad = TDES_BLOCK_SIZE - data.len() % TDES_BLOCK_SIZE;
        let pad = u8::try_from(pad).map_err(|_| CipherError::BadData)?;
        let new_len = data.len() + usize::from(pad);
        data.resize(new_len, pad);
    }

    let (blocks, rest) = data.as_chunks_mut::<TDES_BLOCK_SIZE>();
    if !rest.is_empty() {
        return Err(CipherError::BadData);
    }
    for block in blocks {
        let mut buffer = [0_u8; TDES_BLOCK_SIZE];
        for ((out, plain), previous) in buffer.iter_mut().zip(block.iter()).zip(chain.iter()) {
            *out = plain ^ previous;
        }
        cipher.encrypt_block(&mut buffer);
        block.copy_from_slice(&buffer);
        *chain = buffer;
    }
    Ok(())
}

/// CBC-decrypt `data` in place, the inverse of [`cbc_encrypt`]. `final_block`
/// validates and strips the PKCS#5 padding; anything but `1..=8` bytes of
/// padding each equal to the padding length is `NTE_BAD_DATA`.
fn cbc_decrypt(
    algid: u64,
    material: &[u8],
    chain: &mut [u8; TDES_BLOCK_SIZE],
    data: &mut Vec<u8>,
    final_block: bool,
) -> std::result::Result<(), CipherError> {
    let cipher = Tdes::new(algid, material)?;
    let (blocks, rest) = data.as_chunks_mut::<TDES_BLOCK_SIZE>();
    if !rest.is_empty() {
        return Err(CipherError::BadData);
    }
    for block in blocks {
        let mut cipher_block = [0_u8; TDES_BLOCK_SIZE];
        cipher_block.copy_from_slice(block);
        let mut buffer = cipher_block;
        cipher.decrypt_block(&mut buffer);
        for (plain, previous) in buffer.iter_mut().zip(chain.iter()) {
            *plain ^= previous;
        }
        block.copy_from_slice(&buffer);
        *chain = cipher_block;
    }

    if final_block && !data.is_empty() {
        let pad = data.last().copied().ok_or(CipherError::BadData)?;
        let pad_len = usize::from(pad);
        if pad_len == 0 || pad_len > TDES_BLOCK_SIZE || pad_len > data.len() {
            return Err(CipherError::BadData);
        }
        let split = data.len() - pad_len;
        let tail = data.get(split..).ok_or(CipherError::BadData)?;
        if !tail.iter().all(|byte| *byte == pad) {
            return Err(CipherError::BadData);
        }
        data.truncate(split);
    }
    Ok(())
}

/// Key material for `CryptDeriveKey`: the Microsoft 3DES derivation, the raw
/// digest for every other algorithm.
///
/// A base digest at least as wide as the key is truncated; a narrower one (a
/// 20-byte SHA-1 digest for a 24-byte `CALG_3DES` key) is expanded by hashing it
/// XORed into the 0x36/0x5C hash pads, which is what the Microsoft providers do
/// before they truncate.
fn derive_key_material(algid: u64, digest: &[u8]) -> Vec<u8> {
    let Some(key_len) = tdes_key_len(algid) else {
        return digest.to_vec();
    };
    let mut material = match digest.get(..key_len) {
        Some(prefix) => prefix.to_vec(),
        None => {
            let mut expanded = hash_pad(digest, 0x36);
            expanded.extend_from_slice(&hash_pad(digest, 0x5c));
            expanded
        }
    };
    material.truncate(key_len);
    apply_odd_parity(&mut material);
    material
}

/// `SHA1` over 64 bytes of `pad` with `digest` XORed into the front.
fn hash_pad(digest: &[u8], pad: u8) -> Vec<u8> {
    let mut block = vec![pad; 64];
    for (slot, byte) in block.iter_mut().zip(digest.iter()) {
        *slot ^= byte;
    }
    Sha1::digest(&block).to_vec()
}

/// Set the DES parity bit so every key byte has odd parity, as the Microsoft
/// CSPs hand keys out; the cipher itself ignores the bit.
fn apply_odd_parity(key: &mut [u8]) {
    for byte in key.iter_mut() {
        if byte.count_ones() % 2 == 0 {
            *byte ^= 1;
        }
    }
}

/// Compute the real digest of a hash context's accumulated data.
fn compute_digest(hash_ctx: &HashCtx) -> Result<Vec<u8>> {
    let digest = match hash_ctx.algorithm {
        Digest::Md5 => crate::auth_packages::md5(&hash_ctx.data).to_vec(),
        Digest::Sha1 => Sha1::digest(&hash_ctx.data).to_vec(),
        Digest::Sha256 => Sha256::digest(&hash_ctx.data).to_vec(),
        Digest::Sha384 => Sha384::digest(&hash_ctx.data).to_vec(),
        Digest::Sha512 => Sha512::digest(&hash_ctx.data).to_vec(),
    };
    Ok(digest)
}

/// Fill `buf` with bytes from the host CSPRNG (`/dev/urandom`).
fn fill_entropy(buf: &mut [u8]) -> Result<()> {
    let mut urandom = File::open("/dev/urandom").context("open /dev/urandom")?;
    urandom.read_exact(buf).context("read /dev/urandom")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key the CBC vectors below were produced with
    /// (`openssl enc -des-ede3-cbc -K 0123…0123 -iv 0000000000000000`).
    const VECTOR_KEY: [u8; 24] = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
        0x01, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23,
    ];

    fn from_hex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .chunks(2)
            .filter_map(|pair| {
                let digits = std::str::from_utf8(pair).ok()?;
                u8::from_str_radix(digits, 16).ok()
            })
            .collect()
    }

    fn chain() -> [u8; TDES_BLOCK_SIZE] {
        [0; TDES_BLOCK_SIZE]
    }

    #[test]
    fn test_derive_key_material_gives_3des_widths() {
        let digest = Sha1::digest(b"base hash").to_vec();

        let key = derive_key_material(CALG_3DES, &digest);
        assert_eq!(key.len(), 24, "CALG_3DES keys are 24 bytes");
        assert!(
            key.iter().all(|byte| byte.count_ones() % 2 == 1),
            "every byte carries odd DES parity"
        );

        let key = derive_key_material(CALG_3DES_112, &digest);
        assert_eq!(key.len(), 16, "CALG_3DES_112 keys are 16 bytes");

        // A digest at least as wide as the key is truncated, not expanded.
        let key = derive_key_material(CALG_3DES, &[0xab_u8; 32]);
        assert_eq!(key, vec![0xab_u8; 24], "0xab already has odd parity");

        // 0xaa does not, so its parity bit is set.
        let key = derive_key_material(CALG_3DES, &[0xaa_u8; 32]);
        assert_eq!(key, vec![0xab_u8; 24]);

        // Any other algorithm keeps the raw digest.
        assert_eq!(derive_key_material(0x6610, &digest), digest);
    }

    #[test]
    fn test_derive_key_material_expands_a_short_digest() {
        // Eight bytes cannot fill a 3DES key, so both hash pads are used and
        // truncated; the expansion is deterministic and wide enough.
        let short = from_hex("0001020304050607");
        let key = derive_key_material(CALG_3DES, &short);
        assert_eq!(key.len(), 24);
        assert_ne!(&key[..8], &short[..], "a short digest is never copied raw");
        assert_eq!(key, derive_key_material(CALG_3DES, &short));

        let mut expected = {
            let mut expanded = hash_pad(&short, 0x36);
            expanded.extend_from_slice(&hash_pad(&short, 0x5c));
            expanded.truncate(24);
            expanded
        };
        apply_odd_parity(&mut expected);
        assert_eq!(key, expected, "both hash pads, truncated and parity-set");
    }

    #[test]
    fn test_cbc_round_trips_every_padding_case() {
        for len in [0_usize, 7, 8, 9, 100] {
            let plaintext: Vec<u8> = (0..len).map(|index| index as u8).collect();
            let mut buffer = plaintext.clone();
            let mut iv = chain();
            cbc_encrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut buffer, true).expect("encrypt");
            assert_eq!(
                buffer.len(),
                (len / 8 + 1) * 8,
                "one padding block for {len}"
            );
            assert_ne!(buffer, plaintext, "{len} bytes must actually encrypt");

            let mut iv = chain();
            cbc_decrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut buffer, true).expect("decrypt");
            assert_eq!(buffer, plaintext, "{len} bytes round trip");
        }
    }

    #[test]
    fn test_cbc_matches_openssl_vector() {
        // 20 bytes of plaintext with key VECTOR_KEY and a zero IV, from
        // `openssl enc -des-ede3-cbc`.
        let mut buffer = b"WIE crypto api 3DES!".to_vec();
        let mut iv = chain();
        cbc_encrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut buffer, true).expect("encrypt");
        assert_eq!(
            buffer,
            from_hex("7eef8e4e14abf1bee371c00da587e6381604b768a1af54ee")
        );

        let mut iv = chain();
        cbc_decrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut buffer, true).expect("decrypt");
        assert_eq!(buffer, b"WIE crypto api 3DES!");
    }

    #[test]
    fn test_cbc_rejects_bad_padding() {
        let mut buffer = b"WIE crypto api 3DES!".to_vec();
        let mut iv = chain();
        cbc_encrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut buffer, true).expect("encrypt");

        // The last ciphertext byte lands in the padding bytes of the final
        // plaintext block, so flipping it breaks one of them.
        if let Some(last) = buffer.last_mut() {
            *last ^= 0xff;
        }
        let mut iv = chain();
        assert_eq!(
            cbc_decrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut buffer, true),
            Err(CipherError::BadData)
        );
    }

    #[test]
    fn test_cbc_chains_across_non_final_calls() {
        // Two intermediate blocks followed by a final empty call must produce
        // the same ciphertext as one final call over all 16 bytes.
        let plaintext: Vec<u8> = (0..16_u8).collect();
        let mut iv = chain();
        let mut first = plaintext[..8].to_vec();
        cbc_encrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut first, false).expect("first block");
        let mut second = plaintext[8..].to_vec();
        cbc_encrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut second, false).expect("second block");
        let mut tail = Vec::new();
        cbc_encrypt(CALG_3DES, &VECTOR_KEY, &mut iv, &mut tail, true).expect("padding block");

        let mut one_shot = plaintext;
        let mut one_shot_iv = chain();
        cbc_encrypt(
            CALG_3DES,
            &VECTOR_KEY,
            &mut one_shot_iv,
            &mut one_shot,
            true,
        )
        .expect("one-shot");

        let mut chained = first;
        chained.extend_from_slice(&second);
        chained.extend_from_slice(&tail);
        assert_eq!(chained, one_shot);
    }

    #[test]
    fn test_cbc_refuses_non_tdes_algorithms() {
        let mut buffer = b"data".to_vec();
        let mut iv = chain();
        assert_eq!(
            cbc_encrypt(0x6610, &VECTOR_KEY, &mut iv, &mut buffer, true),
            Err(CipherError::BadAlgid)
        );
        let mut iv = chain();
        assert_eq!(
            cbc_decrypt(0x6610, &VECTOR_KEY, &mut iv, &mut buffer, true),
            Err(CipherError::BadAlgid)
        );
    }
}
