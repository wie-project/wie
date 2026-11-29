//! The ledger's key derivation: FNV-1a over guest bytes, the per-PE file key,
//! and the PE-image hash.
//!
//! Split out of `cache_persist.rs` (file-size policy, ADR-002). Deterministic
//! on purpose: every consumption of a persisted record re-derives one of these
//! and compares, so an unstable hash would silently defeat the whole ledger.

use crate::mem::GuestMemory;

// FNV-1a 64-bit parameters (deterministic, stable across runs — unlike
// `RandomState`/`DefaultHasher`, whose algorithms are not stability-guaranteed).
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[must_use]
pub(in crate::jit) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// PE identity hash for the persistent JIT cache: plain FNV-1a over the image
/// file bytes. Any byte-level change to the EXE produces a different file.
///
/// This is the *image* half of the cache key only; pair it with the Cranelift
/// `opt_level` via [`jit_cache_key`] before trusting a persisted ledger.
#[must_use]
pub fn jit_cache_pe_hash(pe_file_bytes: &[u8]) -> u64 {
    fnv1a(pe_file_bytes)
}

/// Ledger identity for one `(PE image, Cranelift opt level)` pair — the whole
/// on-disk key, and also the in-memory table key.
///
/// Opt level is part of the identity, not an incidental field, because both
/// facts the ledger records are properties of the *compiler settings* that
/// produced them:
///
/// - a `Ready` record means "these exact guest bytes compiled successfully",
///   and Cranelift at `speed` / `speed_and_size` accepts and optimizes blocks
///   that `none` rejects (and vice versa) — a `none`-run verdict must not be
///   replayed as known-good for a `speed` run;
/// - a `Never` record means "do not retry compiling these bytes", which is a
///   much stronger claim at one opt level than at another.
///
/// Mixing (not concatenating) keeps the derivation a pure, total function of
/// two integers-ish and makes the on-disk name a single hex word.
#[must_use]
pub(in crate::jit) fn jit_cache_key(pe_hash: u64, opt_level: &str) -> u64 {
    let mut h = pe_hash ^ FNV_OFFSET;
    // Length-prefix so "speed" + trailing junk cannot alias "speedy".
    h ^= u64::try_from(opt_level.len()).unwrap_or(0);
    h = h.wrapping_mul(FNV_PRIME);
    for &b in opt_level.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Hash the exact guest bytes in `[start, end)` from guest memory, page-chunked.
///
/// Returns `None` when any part of the range is unreadable (or the memory
/// generation moves mid-hash): callers treat this as "probe absent".
pub(in crate::jit) fn hash_guest_range(mem: &GuestMemory, start: u64, end: u64) -> Option<u64> {
    if end <= start {
        return None;
    }
    let mut h = FNV_OFFSET;
    let mut pos = start;
    while pos < end {
        let page_end = ((pos >> 12) + 1) << 12;
        let n = page_end.min(end).saturating_sub(pos);
        let n_us = usize::try_from(n).ok()?;
        let mut buf = vec![0_u8; n_us];
        mem.read(pos, &mut buf).ok()?;
        for &b in &buf {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
        pos = pos.saturating_add(n);
    }
    Some(h)
}
