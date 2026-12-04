//! The ledger's key derivation: FNV-1a over guest bytes, the per-PE file key,
//! and the PE-image hash (word-at-a-time FNV mixing over the whole image).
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

/// PE identity hash for the persistent JIT cache: every byte of the image
/// file, absorbed eight at a time. Any byte-level change to the EXE produces a
/// different key.
///
/// Not byte-at-a-time FNV-1a (which [`fnv1a`] stays, for the small in-file
/// keys): that is a serial `xor`/`mul` chain of ~1 ns per byte, measured at
/// 10.5 ms for a 5.9 MB image — more than a whole emulator startup — and this
/// runs once per session on the JIT backend. Folding a word per round drops the
/// chain to one multiply per eight bytes while still depending on every byte,
/// and the rotate keeps structured data (PE images are mostly padding) from
/// producing clustered keys.
///
/// This changes the hash of every image, so records written by the previous
/// derivation become unreachable rather than wrong: they sit under keys nothing
/// derives any more and age out through the cache's size policy.
///
/// This is the *image* half of the cache key only; pair it with the Cranelift
/// `opt_level` via [`jit_cache_key`] before trusting a persisted ledger.
#[must_use]
pub fn jit_cache_pe_hash(pe_file_bytes: &[u8]) -> u64 {
    const ROUND_ROTATE: u32 = 11;
    let mut h = FNV_OFFSET;
    let (words, tail) = pe_file_bytes.as_chunks::<8>();
    for word in words {
        h ^= u64::from_le_bytes(*word);
        h = h.wrapping_mul(FNV_PRIME).rotate_left(ROUND_ROTATE);
    }
    for &b in tail {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    // Length mix: a trailing zero word must not alias a shorter image.
    h ^= u64::try_from(pe_file_bytes.len()).unwrap_or(0);
    h.wrapping_mul(FNV_PRIME)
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
    // `fnv1a` continues the same chain from `FNV_OFFSET`; XOR-ing it in keeps
    // one multiply chain per component instead of a second inlined copy.
    h ^ fnv1a(opt_level.as_bytes())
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
