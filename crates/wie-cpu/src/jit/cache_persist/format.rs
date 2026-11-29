//! The on-disk ledger format: file header/body, the v3 → v4 record migration,
//! and the load/write primitives the cache calls.
//!
//! Split out of `cache_persist.rs` (file-size policy, ADR-002). Nothing here
//! knows what a record means; it only has to read back what was written, and to
//! treat a file it cannot parse as absent rather than as fatal.

use super::LedgerRec;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::time::Instant;

/// File magic: `"WIEJITC"` + format byte + flag byte.
pub(super) const MAGIC: [u8; 8] = *b"WIEJITC\x01";
/// Current on-disk format version.
///
/// v4 adds a per-record **entry count** (`entries`), the evidence that a block
/// was actually *run* rather than merely compiled (see
/// [`LedgerProbe::wants_eager`]). v3 files are *migrated*, not deleted: every
/// record decodes with `entries = 0`, which makes `wants_eager` false for all of
/// them — "no entry evidence" is exactly the conservative answer, and it costs a
/// migrated block nothing but the cold warm-up it already paid before this
/// change. The v3 file is left on disk and rewritten as v4 by the next flush (a
/// process that records nothing new leaves it as-is; migration is idempotent).
///
/// v3 added a per-record `compiled_at_opt` (an [`OptTier`] code). The per-FILE
/// `opt_level` of v2 is not sufficient: hot-block tiering compiles one guest VA
/// at both levels inside a single process, so a file keyed on the base level
/// can hold a record that only ever succeeded at the tier level, and a base
/// run would happily serve it. v2 files are deleted rather than left readable
/// under a record layout that no longer matches.
///
/// v2 added `opt_level` to [`FileBody`] and folded it into the file key. v1
/// files were keyed by PE hash alone, so a `WIE_JIT_OPT=none` run and a
/// `WIE_JIT_OPT=speed` run shared one ledger file and each consumed the other's
/// entries.
pub(super) const FORMAT_VERSION: u32 = 4;
// ---------------------------------------------------------------------------
// Disk layout
// ---------------------------------------------------------------------------

#[derive(bincode::Encode, bincode::Decode)]
pub(super) struct FileBody {
    pub(super) wie_version: String,
    pub(super) format_version: u32,
    /// [`jit_cache_key`] of this file: the ledger identity, not the bare PE hash.
    pub(super) key: u64,
    /// The Cranelift `opt_level` the entries were compiled at. Redundant with
    /// `key` by construction; stored so a key collision (or a hand-edited
    /// file) is *detected* rather than silently served.
    pub(super) opt_level: String,
    pub(super) entries: Vec<DiskEntry>,
}

#[derive(bincode::Encode, bincode::Decode)]
pub(super) struct DiskEntry {
    pub(super) va: u64,
    pub(super) guest_end: u64,
    pub(super) bytes_hash: u64,
    pub(super) insn_count: u32,
    pub(super) inv_gen: u64,
    pub(super) never: bool,
    /// [`OptTier::code`]; `None` on decode is a rejected record, never a guess.
    pub(super) compiled_at_opt: u8,
    /// Entry evidence; see [`LedgerRec::entries`]. Appended last so a v3 record
    /// is this struct minus its last field — which is precisely the layout
    /// [`DiskEntryV3`] mirrors, and why the migration can be a prefix decode
    /// instead of a second parser.
    pub(super) entries: u32,
}

/// The `entries`-less v3 record layout, kept only to migrate files this build's
/// predecessor wrote.
///
/// It must stay *byte-for-byte* what v3 wrote: a field added, removed or
/// reordered here would decode a v3 payload into a plausible-looking v4 record
/// and silently reintroduce the eager-compile storm (`entries` read out of
/// bytes that meant something else entirely). The migration test
/// (`v3_file_is_migrated_with_no_entry_evidence`) exists for exactly that
/// failure mode, and `FORMAT_VERSION` is what makes the two layouts
/// distinguishable in the first place.
#[derive(bincode::Encode, bincode::Decode)]
pub(super) struct DiskEntryV3 {
    pub(super) va: u64,
    pub(super) guest_end: u64,
    pub(super) bytes_hash: u64,
    pub(super) insn_count: u32,
    pub(super) inv_gen: u64,
    pub(super) never: bool,
    pub(super) compiled_at_opt: u8,
}

impl From<DiskEntryV3> for DiskEntry {
    fn from(e: DiskEntryV3) -> Self {
        Self {
            va: e.va,
            guest_end: e.guest_end,
            bytes_hash: e.bytes_hash,
            insn_count: e.insn_count,
            inv_gen: e.inv_gen,
            never: e.never,
            compiled_at_opt: e.compiled_at_opt,
            // Absent count ⇒ no entry evidence ⇒ never taken down the eager
            // path. This single line is the migration's whole policy.
            entries: 0,
        }
    }
}

/// Leading fields of every ledger file, version-independent.
///
/// Decoded on its own before the rest of the payload is interpreted: bincode
/// decodes field by field, so this struct consumes exactly the bytes of these
/// two fields and leaves the remainder untouched. That is what makes
/// [`load_body`] able to pick a record layout from `format_version` instead of
/// assuming the current one — the v2→v3→v4 history has three layouts behind one
/// magic, and only the version says which.
#[derive(bincode::Decode)]
pub(super) struct FileHeader {
    /// Decoded only to *skip* it — the version gate below is the field that
    /// matters, and `load_file` re-checks this one against the full body.
    pub(super) _wie_version: String,
    pub(super) format_version: u32,
}

/// v3 file body: [`FileBody`] with the `entries`-less record layout.
// `Encode` exists only so the migration test can write a v3 file; nothing in
// the shipping path ever encodes this layout.
#[derive(bincode::Encode, bincode::Decode)]
pub(super) struct FileBodyV3 {
    pub(super) wie_version: String,
    pub(super) format_version: u32,
    pub(super) key: u64,
    pub(super) opt_level: String,
    pub(super) entries: Vec<DiskEntryV3>,
}

/// Build one on-disk entry from a live record.
pub(super) fn disk_entry(r: &LedgerRec) -> DiskEntry {
    DiskEntry {
        va: r.va,
        guest_end: r.guest_end,
        bytes_hash: r.bytes_hash,
        insn_count: r.insn_count,
        inv_gen: r.inv_gen,
        never: r.never,
        compiled_at_opt: r.compiled_at_opt.code(),
        entries: r.entries,
    }
}

/// A decoded ledger file, and whether it had to be migrated on the way in.
pub(super) struct LoadedBody {
    pub(super) body: FileBody,
    /// `true` when the bytes on disk were a v3 file converted in memory. The
    /// file is deliberately **not** deleted or rewritten here: keeping it means a
    /// process that records nothing new leaves the previous run's knowledge
    /// untouched (migration is idempotent), and the next flush rewrites it as v4
    /// anyway.
    pub(super) migrated: bool,
}

/// Read + decode `<key>.bin`, migrating a v3 body in memory.
///
/// `Ok(None)` means "a file this build cannot read" — a different format version.
/// The caller deletes it, which is what every earlier version did and what keeps
/// a stale layout from being re-parsed on every boot.
pub(super) fn load_body(path: &Path) -> Result<Option<LoadedBody>, String> {
    let raw = fs::read(path).map_err(|e| e.to_string())?;
    if raw.len() < MAGIC.len() || raw[..MAGIC.len()] != MAGIC {
        return Err("bad magic".into());
    }
    let payload = &raw[MAGIC.len()..];
    let cfg = bincode::config::standard();
    let (head, _): (FileHeader, usize) =
        bincode::decode_from_slice(payload, cfg).map_err(|e| e.to_string())?;
    match head.format_version {
        FORMAT_VERSION => {
            let (body, consumed): (FileBody, usize) =
                bincode::decode_from_slice(payload, cfg).map_err(|e| e.to_string())?;
            let _ = consumed;
            Ok(Some(LoadedBody {
                body,
                migrated: false,
            }))
        }
        v if v == v3_format_version() => {
            let (body, consumed): (FileBodyV3, usize) =
                bincode::decode_from_slice(payload, cfg).map_err(|e| e.to_string())?;
            let _ = consumed;
            Ok(Some(LoadedBody {
                body: FileBody {
                    wie_version: body.wie_version,
                    // The in-memory form is always the current one: the caller
                    // validates `wie_version`/`key`/`opt_level` against it and
                    // every later write is a v4 write.
                    format_version: FORMAT_VERSION,
                    key: body.key,
                    opt_level: body.opt_level,
                    entries: body.entries.into_iter().map(DiskEntry::from).collect(),
                },
                migrated: true,
            }))
        }
        _ => Ok(None),
    }
}

/// The one older `format_version` this build still reads.
///
/// Named rather than inlined as `3` so the migration is greppable from the
/// `FORMAT_VERSION` doc comment, and so the next bump has one place to decide
/// what happens to v4 files.
pub(super) const fn v3_format_version() -> u32 {
    3
}

pub(super) fn write_body(path: &Path, body: &FileBody) -> Result<(), String> {
    let mut payload = Vec::with_capacity(MAGIC.len() + 1024);
    payload.extend_from_slice(&MAGIC);
    let encoded =
        bincode::encode_to_vec(body, bincode::config::standard()).map_err(|e| e.to_string())?;
    payload.extend_from_slice(&encoded);
    // Atomic replace so a crash mid-write leaves the previous file intact.
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(&payload).map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Persistent cache state
// ---------------------------------------------------------------------------

pub(super) struct FlushState {
    pub(super) pending: Vec<LedgerRec>,
    pub(super) dirty_rewrite: bool,
    /// Anything recorded (or raised) since the last flush started.
    ///
    /// Exists because a flush is *not* free: one 62-byte ledger rewrite costs
    /// 2.5-13 ms on this host (APFS, loaded machine), and the end-of-session hook
    /// plus `Drop` used to rewrite *both* ledger files **twice** — ~10-25 ms of
    /// exit latency on a guest whose whole boot is 12 ms. A flush with nothing
    /// dirty is now a no-op, which is also what makes the end-of-session hook
    /// genuinely idempotent rather than merely cheap.
    pub(super) dirty: bool,
    pub(super) last_flush: Instant,
    pub(super) warned_err: bool,
}

impl FlushState {
    pub(super) fn new() -> Self {
        Self {
            pending: Vec::new(),
            dirty_rewrite: false,
            dirty: false,
            last_flush: Instant::now(),
            warned_err: false,
        }
    }
}
