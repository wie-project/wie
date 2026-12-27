//! Handles `BCRYPT.dll` and `BCRYPTPRIMITIVES.dll` — Windows Cryptography API:
//! Next Generation (CNG) (string dispatch).
//!
//! Wine 11.0's `bcrypt.dll` delegates actual crypto operations to `bcrypt.so`
//! via unixlibs, which WIE intentionally does not expose. Implementing CNG
//! directly on the host in pure Rust (`sha1`, `sha2`, `/dev/urandom`, zero
//! `unsafe`) gives both direct callers (Rust `getrandom`/`rand`, Go, Python,
//! OpenSSL, .NET) and Wine's `crypt32.dll` / `ncrypt.dll` real hashing, HMAC,
//! PBKDF2, and CSPRNG.

use std::fs::File;
use std::io::Read;

use anyhow::Result;
use foldhash::{HashMap, HashMapExt};
use sha1::{Digest as _, Sha1};
use sha2::{Sha256, Sha384, Sha512};

use crate::guest_memory::{read_u64, write_u32, write_u64};
use crate::kernel32::{low_u32, read_wide_string_from_cpu};
use crate::signature::{Digest, PublicKey};
use crate::state::{Answer, FreeHandler};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const STATUS_SUCCESS: u64 = 0;
const STATUS_INVALID_HANDLE: u64 = 0xC000_0008;
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
const STATUS_BUFFER_TOO_SMALL: u64 = 0xC000_0023;
const STATUS_NOT_SUPPORTED: u64 = 0xC000_00BB;
const STATUS_NOT_FOUND: u64 = 0xC000_0225;

const BCRYPT_ALG_HANDLE_HMAC_FLAG: u32 = 0x0000_0008;

/// Pseudo-handles defined by `bcrypt.h` (Windows 10+).
const BCRYPT_SHA1_ALG_HANDLE: u64 = 0x0000_0031;
const BCRYPT_SHA256_ALG_HANDLE: u64 = 0x0000_0041;
const BCRYPT_SHA384_ALG_HANDLE: u64 = 0x0000_0051;
const BCRYPT_SHA512_ALG_HANDLE: u64 = 0x0000_0061;
const BCRYPT_HMAC_SHA1_ALG_HANDLE: u64 = 0x0000_00A1;
const BCRYPT_HMAC_SHA256_ALG_HANDLE: u64 = 0x0000_00B1;
const BCRYPT_HMAC_SHA384_ALG_HANDLE: u64 = 0x0000_00C1;
const BCRYPT_HMAC_SHA512_ALG_HANDLE: u64 = 0x0000_00D1;
const BCRYPT_RNG_ALG_HANDLE: u64 = 0x0000_0081;
const BCRYPT_RSA_ALG_HANDLE: u64 = 0x0000_00E1;
const BCRYPT_ECDSA_ALG_HANDLE: u64 = 0x0000_00F1;
const BCRYPT_ECDSA_P256_ALG_HANDLE: u64 = 0x0000_02E1;
const BCRYPT_ECDSA_P384_ALG_HANDLE: u64 = 0x0000_02F1;

const FIRST_BCRYPT_HANDLE: u64 = 0x5400_0001;
/// More than the blob of any key, or a signature.
const MAX_KEY_BLOB: u32 = 1 << 16;
const MAX_CRYPTO_BUF: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlgKind {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
    Rng,
    /// shortcut: keys check signatures and do nothing else; add the rest when a
    /// program signs or encrypts. .NET opens it to learn that RSA exists.
    Rsa,
    Ecdsa,
}

impl AlgKind {
    fn digest_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
            Self::Rng | Self::Rsa | Self::Ecdsa => 0,
        }
    }

    fn block_len(self) -> usize {
        match self {
            Self::Sha1 | Self::Sha256 => 64,
            Self::Sha384 | Self::Sha512 => 128,
            Self::Rng | Self::Rsa | Self::Ecdsa => 0,
        }
    }

    fn hash_bytes(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => Sha1::digest(data).to_vec(),
            Self::Sha256 => Sha256::digest(data).to_vec(),
            Self::Sha384 => Sha384::digest(data).to_vec(),
            Self::Sha512 => Sha512::digest(data).to_vec(),
            Self::Rng | Self::Rsa | Self::Ecdsa => Vec::new(),
        }
    }

    fn hmac_bytes(self, key: &[u8], data: &[u8]) -> Vec<u8> {
        let block = self.block_len();
        if block == 0 {
            return Vec::new();
        }
        let mut k = if key.len() > block {
            self.hash_bytes(key)
        } else {
            key.to_vec()
        };
        k.resize(block, 0);

        let mut ipad = Vec::with_capacity(block + data.len());
        let mut opad = Vec::with_capacity(block + self.digest_len());
        for &b in &k {
            ipad.push(b ^ 0x36);
            opad.push(b ^ 0x5c);
        }
        ipad.extend_from_slice(data);
        let inner = self.hash_bytes(&ipad);
        opad.extend_from_slice(&inner);
        self.hash_bytes(&opad)
    }
}

#[derive(Debug, Clone)]
struct AlgEntry {
    kind: AlgKind,
    hmac: bool,
}

#[derive(Debug, Clone)]
struct HashEntry {
    kind: AlgKind,
    hmac_key: Option<Vec<u8>>,
    data: Vec<u8>,
}

/// Handle tables for `bcrypt.dll` / `bcryptprimitives.dll`.
#[derive(Debug)]
pub struct BcryptState {
    algs: HashMap<u64, AlgEntry>,
    hashes: HashMap<u64, HashEntry>,
    keys: HashMap<u64, PublicKey>,
    next_handle: u64,
}

impl Default for BcryptState {
    fn default() -> Self {
        Self {
            algs: HashMap::new(),
            hashes: HashMap::new(),
            keys: HashMap::new(),
            next_handle: FIRST_BCRYPT_HANDLE,
        }
    }
}

impl BcryptState {
    fn alloc_alg(&mut self, kind: AlgKind, hmac: bool) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        self.algs.insert(h, AlgEntry { kind, hmac });
        h
    }

    fn resolve_alg(&self, handle: u64) -> Option<AlgEntry> {
        if let Some(entry) = self.algs.get(&handle) {
            return Some(entry.clone());
        }
        let (kind, hmac) = match handle {
            BCRYPT_SHA1_ALG_HANDLE => (AlgKind::Sha1, false),
            BCRYPT_SHA256_ALG_HANDLE => (AlgKind::Sha256, false),
            BCRYPT_SHA384_ALG_HANDLE => (AlgKind::Sha384, false),
            BCRYPT_SHA512_ALG_HANDLE => (AlgKind::Sha512, false),
            BCRYPT_HMAC_SHA1_ALG_HANDLE => (AlgKind::Sha1, true),
            BCRYPT_HMAC_SHA256_ALG_HANDLE => (AlgKind::Sha256, true),
            BCRYPT_HMAC_SHA384_ALG_HANDLE => (AlgKind::Sha384, true),
            BCRYPT_HMAC_SHA512_ALG_HANDLE => (AlgKind::Sha512, true),
            BCRYPT_RNG_ALG_HANDLE => (AlgKind::Rng, false),
            BCRYPT_RSA_ALG_HANDLE => (AlgKind::Rsa, false),
            BCRYPT_ECDSA_ALG_HANDLE
            | BCRYPT_ECDSA_P256_ALG_HANDLE
            | BCRYPT_ECDSA_P384_ALG_HANDLE => (AlgKind::Ecdsa, false),
            _ => return None,
        };
        Some(AlgEntry { kind, hmac })
    }

    fn alloc_hash(&mut self, entry: HashEntry) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        self.hashes.insert(h, entry);
        h
    }
}

crate::soft_dispatch::soft_exports! {
    ("bcryptclosealgorithmprovider", handle_bcrypt_close_algorithm_provider),
    ("bcryptcreatehash", handle_bcrypt_create_hash),
    ("bcryptdecrypt", handle_bcrypt_not_supported),
    ("bcryptderivekeypbkdf2", handle_bcrypt_derive_key_pbkdf2),
    ("bcryptdestroyhash", handle_bcrypt_destroy_hash),
    ("bcryptdestroykey", handle_bcrypt_destroy_key),
    ("bcryptduplicatehash", handle_bcrypt_duplicate_hash),
    ("bcryptencrypt", handle_bcrypt_not_supported),
    ("bcryptenumcontextfunctions", handle_bcrypt_enum_context_functions),
    ("bcryptfinishhash", handle_bcrypt_finish_hash),
    ("bcryptfinalizekeypair", handle_bcrypt_not_supported),
    ("bcryptfreebuffer", handle_bcrypt_status_ok),
    ("bcryptgeneratekeypair", handle_bcrypt_not_supported),
    ("bcryptgenrandom", handle_bcrypt_gen_random),
    ("bcryptgetfipsalgorithmmode", handle_bcrypt_get_fips_mode),
    ("bcryptgetproperty", handle_bcrypt_get_property),
    ("bcrypthash", handle_bcrypt_hash),
    ("bcrypthashdata", handle_bcrypt_hash_data),
    ("bcryptimportkeypair", handle_bcrypt_import_key_pair),
    ("bcryptopenalgorithmprovider", handle_bcrypt_open_algorithm_provider),
    ("bcryptsetproperty", handle_bcrypt_status_ok),
    ("bcryptverifysignature", handle_bcrypt_verify_signature),
}

pub(crate) fn fill_random(len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    if len == 0 {
        return Ok(buf);
    }
    static URANDOM: std::sync::OnceLock<File> = std::sync::OnceLock::new();
    let mut urandom = match URANDOM.get() {
        Some(urandom) => urandom,
        None => {
            let opened = File::open("/dev/urandom")?;
            URANDOM.get_or_init(|| opened)
        }
    };
    urandom.read_exact(&mut buf)?;
    Ok(buf)
}

/// `BOOL ProcessPrng(PBYTE pbData, SIZE_T cbData)` (`bcryptprimitives.dll`)
fn process_prng(engine: &mut dyn wie_cpu::CpuEngine) -> Result<Answer> {
    let ptr = engine.read_rcx()?;
    let len = usize::try_from(engine.read_rdx()?).unwrap_or(usize::MAX);
    let fits = ptr != 0 && len <= MAX_CRYPTO_BUF;
    if fits {
        engine.mem_write(ptr, &fill_random(len)?)?;
    }
    Ok(Answer {
        value: u64::from(fits),
        last_error: None,
    })
}

/// The exports that need only guest memory (see [`FreeHandler`]).
pub(crate) fn free_handler(name: &str) -> Option<FreeHandler> {
    name.eq_ignore_ascii_case("ProcessPrng")
        .then_some(process_prng as FreeHandler)
}

/// `NTSTATUS BCryptGenRandom(BCRYPT_ALG_HANDLE hAlgorithm, PUCHAR pbBuffer,
/// ULONG cbBuffer, ULONG dwFlags)`
fn handle_bcrypt_gen_random(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _alg = ctx.engine.read_rcx()?;
    let buf_va = ctx.engine.read_rdx()?;
    let len = usize::try_from(low_u32(ctx.engine.read_r8()?, "BCryptGenRandom len")?).unwrap_or(0);
    let _flags = ctx.engine.read_r9()?;
    if buf_va == 0 || len > MAX_CRYPTO_BUF {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let bytes = fill_random(len)?;
    ctx.engine.mem_write(buf_va, &bytes)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptOpenAlgorithmProvider(BCRYPT_ALG_HANDLE *phAlgorithm,
/// LPCWSTR pszAlgId, LPCWSTR pszImplementation, ULONG dwFlags)`
fn handle_bcrypt_open_algorithm_provider(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    let alg_ptr = ctx.engine.read_rdx()?;
    let _impl = ctx.engine.read_r8()?;
    let flags = low_u32(ctx.engine.read_r9()?, "BCryptOpenAlgorithmProvider flags")?;
    if out_ptr == 0 || alg_ptr == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let alg_name = read_wide_string_from_cpu(&mut *ctx.engine, alg_ptr, 64)?;
    let kind = match alg_name.to_ascii_uppercase().as_str() {
        "SHA1" => AlgKind::Sha1,
        "SHA256" => AlgKind::Sha256,
        "SHA384" => AlgKind::Sha384,
        "SHA512" => AlgKind::Sha512,
        "RSA" => AlgKind::Rsa,
        // The curve comes with the key.
        "ECDSA" | "ECDSA_P256" | "ECDSA_P384" => AlgKind::Ecdsa,
        "RNG" | "FIPS186DSARNG" | "DUALECRNG" => AlgKind::Rng,
        _ => return ctx.finish(STATUS_NOT_FOUND),
    };
    let hmac = (flags & BCRYPT_ALG_HANDLE_HMAC_FLAG) != 0;
    let handle = ctx.state.bcrypt().alloc_alg(kind, hmac);
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptCloseAlgorithmProvider(BCRYPT_ALG_HANDLE hAlgorithm, ULONG dwFlags)`
fn handle_bcrypt_close_algorithm_provider(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let _flags = ctx.engine.read_rdx()?;
    ctx.state.bcrypt().algs.remove(&handle);
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptGetProperty(BCRYPT_HANDLE hObject, LPCWSTR pszProperty,
/// PUCHAR pbOutput, ULONG cbOutput, ULONG *pcbResult, ULONG dwFlags)`
fn handle_bcrypt_get_property(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let prop_ptr = ctx.engine.read_rdx()?;
    let out_va = ctx.engine.read_r8()?;
    let out_len = low_u32(ctx.engine.read_r9()?, "BCryptGetProperty cbOutput")?;
    let res_ptr = arg(&mut *ctx.engine, 4)?;
    if prop_ptr == 0 || res_ptr == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let prop = read_wide_string_from_cpu(&mut *ctx.engine, prop_ptr, 64)?;
    let kind = ctx
        .state
        .bcrypt()
        .resolve_alg(handle)
        .map(|a| a.kind)
        .or_else(|| ctx.state.bcrypt().hashes.get(&handle).map(|h| h.kind));
    let Some(kind) = kind else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    let value: u32 = match prop.as_str() {
        "HashDigestLength" => u32::try_from(kind.digest_len()).unwrap_or(0),
        "ObjectLength" => 128,
        "HashBlockLength" => u32::try_from(kind.block_len()).unwrap_or(64),
        _ => return ctx.finish(STATUS_NOT_SUPPORTED),
    };
    write_u32(&mut *ctx.engine, res_ptr, 4)?;
    if out_va == 0 {
        return ctx.finish(STATUS_SUCCESS);
    }
    if out_len < 4 {
        return ctx.finish(STATUS_BUFFER_TOO_SMALL);
    }
    write_u32(&mut *ctx.engine, out_va, value)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptCreateHash(BCRYPT_ALG_HANDLE hAlgorithm, BCRYPT_HASH_HANDLE *phHash,
/// PUCHAR pbHashObject, ULONG cbHashObject, PUCHAR pbSecret, ULONG cbSecret, ULONG dwFlags)`
fn handle_bcrypt_create_hash(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let alg_handle = ctx.engine.read_rcx()?;
    let out_ptr = ctx.engine.read_rdx()?;
    let _obj_va = ctx.engine.read_r8()?;
    let _obj_len = ctx.engine.read_r9()?;
    let secret_va = arg(&mut *ctx.engine, 4)?;
    let secret_len = usize::try_from(low_u32(
        arg(&mut *ctx.engine, 5)?,
        "BCryptCreateHash cbSecret",
    )?)
    .unwrap_or(0);
    if out_ptr == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let Some(alg) = ctx.state.bcrypt().resolve_alg(alg_handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    if matches!(alg.kind, AlgKind::Rng | AlgKind::Rsa) {
        return ctx.finish(STATUS_NOT_SUPPORTED);
    }
    let hmac_key = if alg.hmac || (secret_va != 0 && secret_len > 0) {
        if secret_len > MAX_CRYPTO_BUF {
            return ctx.finish(STATUS_INVALID_PARAMETER);
        }
        let mut key = vec![0u8; secret_len];
        if secret_len > 0 && secret_va != 0 {
            ctx.engine.mem_read(secret_va, &mut key)?;
        }
        Some(key)
    } else {
        None
    };
    let hash_handle = ctx.state.bcrypt().alloc_hash(HashEntry {
        kind: alg.kind,
        hmac_key,
        data: Vec::new(),
    });
    write_u64(&mut *ctx.engine, out_ptr, hash_handle)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptHashData(BCRYPT_HASH_HANDLE hHash, PUCHAR pbInput, ULONG cbInput, ULONG dwFlags)`
fn handle_bcrypt_hash_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let in_va = ctx.engine.read_rdx()?;
    let in_len =
        usize::try_from(low_u32(ctx.engine.read_r8()?, "BCryptHashData cbInput")?).unwrap_or(0);
    let _flags = ctx.engine.read_r9()?;
    if in_len > MAX_CRYPTO_BUF {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let mut chunk = vec![0u8; in_len];
    if in_len > 0 {
        if in_va == 0 {
            return ctx.finish(STATUS_INVALID_PARAMETER);
        }
        ctx.engine.mem_read(in_va, &mut chunk)?;
    }
    let Some(entry) = ctx.state.bcrypt().hashes.get_mut(&handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    entry.data.extend_from_slice(&chunk);
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptFinishHash(BCRYPT_HASH_HANDLE hHash, PUCHAR pbOutput, ULONG cbOutput, ULONG dwFlags)`
fn handle_bcrypt_finish_hash(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let out_va = ctx.engine.read_rdx()?;
    let out_len =
        usize::try_from(low_u32(ctx.engine.read_r8()?, "BCryptFinishHash cbOutput")?).unwrap_or(0);
    let _flags = ctx.engine.read_r9()?;
    let Some(entry) = ctx.state.bcrypt().hashes.get(&handle).cloned() else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    let digest = match &entry.hmac_key {
        Some(key) => entry.kind.hmac_bytes(key, &entry.data),
        None => entry.kind.hash_bytes(&entry.data),
    };
    if out_va == 0 || out_len < digest.len() {
        return ctx.finish(STATUS_BUFFER_TOO_SMALL);
    }
    ctx.engine.mem_write(out_va, &digest)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptDestroyHash(BCRYPT_HASH_HANDLE hHash)`
fn handle_bcrypt_destroy_hash(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    ctx.state.bcrypt().hashes.remove(&handle);
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptDuplicateHash(BCRYPT_HASH_HANDLE hHash, BCRYPT_HASH_HANDLE *phNewHash, ...)`
fn handle_bcrypt_duplicate_hash(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let out_ptr = ctx.engine.read_rdx()?;
    if out_ptr == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let Some(cloned) = ctx.state.bcrypt().hashes.get(&handle).cloned() else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    let new_handle = ctx.state.bcrypt().alloc_hash(cloned);
    write_u64(&mut *ctx.engine, out_ptr, new_handle)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptHash(BCRYPT_ALG_HANDLE hAlgorithm, PUCHAR pbSecret, ULONG cbSecret,
/// PUCHAR pbInput, ULONG cbInput, PUCHAR pbOutput, ULONG cbOutput)`
fn handle_bcrypt_hash(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let alg_handle = ctx.engine.read_rcx()?;
    let secret_va = ctx.engine.read_rdx()?;
    let secret_len =
        usize::try_from(low_u32(ctx.engine.read_r8()?, "BCryptHash cbSecret")?).unwrap_or(0);
    let input_va = ctx.engine.read_r9()?;
    let input_len =
        usize::try_from(low_u32(arg(&mut *ctx.engine, 4)?, "BCryptHash cbInput")?).unwrap_or(0);
    let out_va = arg(&mut *ctx.engine, 5)?;
    let out_len =
        usize::try_from(low_u32(arg(&mut *ctx.engine, 6)?, "BCryptHash cbOutput")?).unwrap_or(0);
    let Some(alg) = ctx.state.bcrypt().resolve_alg(alg_handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    if input_len > MAX_CRYPTO_BUF || secret_len > MAX_CRYPTO_BUF {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let mut input = vec![0u8; input_len];
    if input_len > 0 && input_va != 0 {
        ctx.engine.mem_read(input_va, &mut input)?;
    }
    let digest = if alg.hmac || (secret_va != 0 && secret_len > 0) {
        let mut key = vec![0u8; secret_len];
        if secret_len > 0 && secret_va != 0 {
            ctx.engine.mem_read(secret_va, &mut key)?;
        }
        alg.kind.hmac_bytes(&key, &input)
    } else {
        alg.kind.hash_bytes(&input)
    };
    if out_va == 0 || out_len < digest.len() {
        return ctx.finish(STATUS_BUFFER_TOO_SMALL);
    }
    ctx.engine.mem_write(out_va, &digest)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptDeriveKeyPBKDF2(BCRYPT_ALG_HANDLE hPrf, PUCHAR pbPassword, ULONG cbPassword,
/// PUCHAR pbSalt, ULONG cbSalt, ULONGLONG cIterations, PUCHAR pbDerivedKey, ULONG cbDerivedKey, ULONG dwFlags)`
fn handle_bcrypt_derive_key_pbkdf2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let alg_handle = ctx.engine.read_rcx()?;
    let pass_va = ctx.engine.read_rdx()?;
    let pass_len =
        usize::try_from(low_u32(ctx.engine.read_r8()?, "PBKDF2 cbPassword")?).unwrap_or(0);
    let salt_va = ctx.engine.read_r9()?;
    let salt_len =
        usize::try_from(low_u32(arg(&mut *ctx.engine, 4)?, "PBKDF2 cbSalt")?).unwrap_or(0);
    let iterations = arg(&mut *ctx.engine, 5)?;
    let out_va = arg(&mut *ctx.engine, 6)?;
    let out_len =
        usize::try_from(low_u32(arg(&mut *ctx.engine, 7)?, "PBKDF2 cbDerivedKey")?).unwrap_or(0);
    let Some(alg) = ctx.state.bcrypt().resolve_alg(alg_handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    if iterations == 0 || out_va == 0 || out_len == 0 || out_len > MAX_CRYPTO_BUF {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let mut password = vec![0u8; pass_len];
    if pass_len > 0 && pass_va != 0 {
        ctx.engine.mem_read(pass_va, &mut password)?;
    }
    let mut salt = vec![0u8; salt_len];
    if salt_len > 0 && salt_va != 0 {
        ctx.engine.mem_read(salt_va, &mut salt)?;
    }
    let dlen = alg.kind.digest_len();
    if dlen == 0 {
        return ctx.finish(STATUS_NOT_SUPPORTED);
    }
    let mut derived = Vec::with_capacity(out_len);
    let mut block_idx: u32 = 1;
    while derived.len() < out_len {
        let mut msg = Vec::with_capacity(salt.len() + 4);
        msg.extend_from_slice(&salt);
        msg.extend_from_slice(&block_idx.to_be_bytes());
        let mut u = alg.kind.hmac_bytes(&password, &msg);
        let mut t = u.clone();
        for _ in 1..iterations {
            u = alg.kind.hmac_bytes(&password, &u);
            for (ti, ui) in t.iter_mut().zip(u.iter()) {
                *ti ^= *ui;
            }
        }
        let take = (out_len - derived.len()).min(t.len());
        derived.extend_from_slice(&t[..take]);
        block_idx = block_idx.saturating_add(1);
    }
    ctx.engine.mem_write(out_va, &derived)?;
    ctx.finish(STATUS_SUCCESS)
}

fn handle_bcrypt_get_fips_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    if out_ptr != 0 {
        ctx.engine.mem_write(out_ptr, &[0u8])?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// `BCryptEnumContextFunctions` lists the cipher suites of a TLS context. The
/// ones of Schannel here are fixed, so no context is configured. Nothing is ever allocated
/// for the caller, which is why `BCryptFreeBuffer` has nothing to free.
fn handle_bcrypt_enum_context_functions(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_NOT_FOUND)
}

fn read_guest(ctx: &mut HandlerContext<'_>, address: u64, length: u32) -> Result<Vec<u8>> {
    let mut bytes = vec![0; usize::try_from(length)?];
    ctx.engine.mem_read(address, &mut bytes)?;
    Ok(bytes)
}

/// The key in a `BCRYPT_ECCKEY_BLOB` (magic, size of a number, `x`, `y`) or a
/// `BCRYPT_RSAKEY_BLOB` (magic, bits, three sizes, exponent, modulus). A private
/// key starts the same way.
fn key_blob(kind: AlgKind, blob: &[u8]) -> Option<PublicKey> {
    let dword = |at: usize| {
        let bytes = blob.get(at..at.checked_add(4)?)?;
        usize::try_from(u32::from_le_bytes(bytes.try_into().ok()?)).ok()
    };
    match kind {
        AlgKind::Ecdsa => {
            let end = dword(4)?.checked_mul(2)?.checked_add(8)?;
            PublicKey::ecdsa(blob.get(8..end)?)
        }
        AlgKind::Rsa => {
            let modulus = dword(8)?.checked_add(24)?;
            let end = modulus.checked_add(dword(12)?)?;
            PublicKey::rsa(blob.get(modulus..end)?, blob.get(24..modulus)?)
        }
        _ => None,
    }
}

/// `NTSTATUS BCryptImportKeyPair(BCRYPT_ALG_HANDLE hAlgorithm, BCRYPT_KEY_HANDLE
/// hImportKey, LPCWSTR pszBlobType, BCRYPT_KEY_HANDLE *phKey, PUCHAR pbInput,
/// ULONG cbInput, ULONG dwFlags)`
fn handle_bcrypt_import_key_pair(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let algorithm = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_r9()?;
    let input = arg(&mut *ctx.engine, 4)?;
    let length = low_u32(arg(&mut *ctx.engine, 5)?, "BCryptImportKeyPair cbInput")?;
    let Some(algorithm) = ctx.state.bcrypt().resolve_alg(algorithm) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    if length > MAX_KEY_BLOB {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let blob = read_guest(ctx, input, length)?;
    let Some(key) = key_blob(algorithm.kind, &blob) else {
        return ctx.finish(STATUS_NOT_SUPPORTED);
    };
    let state = ctx.state.bcrypt();
    let handle = state.next_handle;
    state.next_handle = handle.saturating_add(1);
    state.keys.insert(handle, key);
    write_u64(&mut *ctx.engine, out, handle)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS BCryptVerifySignature(BCRYPT_KEY_HANDLE hKey, VOID *pPaddingInfo,
/// PUCHAR pbHash, ULONG cbHash, PUCHAR pbSignature, ULONG cbSignature, ULONG
/// dwFlags)`
fn handle_bcrypt_verify_signature(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const STATUS_INVALID_SIGNATURE: u64 = 0xC000_A000;
    const BCRYPT_PAD_PKCS1: u64 = 2;
    let handle = ctx.engine.read_rcx()?;
    let padding = ctx.engine.read_rdx()?;
    let hash = ctx.engine.read_r8()?;
    let hash_length = low_u32(ctx.engine.read_r9()?, "BCryptVerifySignature cbHash")?;
    let signature = arg(&mut *ctx.engine, 4)?;
    let length = low_u32(
        arg(&mut *ctx.engine, 5)?,
        "BCryptVerifySignature cbSignature",
    )?;
    let flags = arg(&mut *ctx.engine, 6)?;
    let Some(key) = ctx.state.bcrypt().keys.get(&handle).cloned() else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    if hash_length > 64 || length > MAX_KEY_BLOB {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let digest = if flags & BCRYPT_PAD_PKCS1 != 0 && padding != 0 {
        // BCRYPT_PKCS1_PADDING_INFO is the name of the hash.
        let name = read_u64(&mut *ctx.engine, padding)?;
        match read_wide_string_from_cpu(&mut *ctx.engine, name, 16)?.as_str() {
            "MD5" => Some(Digest::Md5),
            "SHA1" => Some(Digest::Sha1),
            "SHA256" => Some(Digest::Sha256),
            "SHA384" => Some(Digest::Sha384),
            "SHA512" => Some(Digest::Sha512),
            _ => return ctx.finish(STATUS_NOT_SUPPORTED),
        }
    } else {
        None
    };
    if matches!(key, PublicKey::Rsa(_)) && digest.is_none() {
        return ctx.finish(STATUS_NOT_SUPPORTED);
    }
    let hash = read_guest(ctx, hash, hash_length)?;
    let signature = read_guest(ctx, signature, length)?;
    ctx.finish(if key.verify(digest, &hash, &signature) {
        STATUS_SUCCESS
    } else {
        STATUS_INVALID_SIGNATURE
    })
}

/// `NTSTATUS BCryptDestroyKey(BCRYPT_KEY_HANDLE hKey)`
fn handle_bcrypt_destroy_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let known = ctx.state.bcrypt().keys.remove(&handle).is_some();
    ctx.finish(if known {
        STATUS_SUCCESS
    } else {
        STATUS_INVALID_HANDLE
    })
}

fn handle_bcrypt_status_ok(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_SUCCESS)
}

fn handle_bcrypt_not_supported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_NOT_SUPPORTED)
}
