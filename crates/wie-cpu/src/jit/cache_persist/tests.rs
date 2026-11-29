use super::dir::default_cache_dir;
use super::format::{DiskEntryV3, FileBodyV3, MAGIC};
use super::keys::fnv1a;
use super::*;

/// Fresh scratch dir per test (no tempfile dep).
fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wie-jit-cache-test-{}-{}-{:?}",
        tag,
        std::process::id(),
        std::thread::current().id()
    ));
    let _cleaned: std::io::Result<()> = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn test_memory(bytes_at: &[(&u64, &[u8])], region: u64, size: u64) -> GuestMemory {
    let mut mem = GuestMemory::new();
    let size_us = usize::try_from(size).expect("size");
    mem.map(region, size_us, crate::RwxPerms::ALL)
        .expect("map guest region");
    for (addr, bytes) in bytes_at {
        mem.write(**addr, bytes).expect("write guest bytes");
    }
    mem
}

const PE_A: u64 = 0xA11C_E000_0000_0001;
const REGION: u64 = 0x0040_0000;
const VA1: u64 = REGION + 0x100;

/// Hand-written on-disk record, for the paths this build never writes.
fn disk_rec(tier: OptTier, va: u64, end: u64) -> DiskEntry {
    DiskEntry {
        va,
        guest_end: end,
        bytes_hash: 42,
        insn_count: 3,
        inv_gen: 9,
        never: false,
        compiled_at_opt: tier.code(),
        entries: 0,
    }
}

#[test]
fn round_trip_ready_and_never() {
    let dir = scratch_dir("round-trip");
    let code = [0x90_u8; 64];
    let bad = [0xCC_u8; 32];
    {
        // Writer process-equivalent: attach to PE A, record one Ready and
        // one Never block against identical bytes.
        let mem = test_memory(&[(&VA1, &code), (&(VA1 + 0x200), &bad)], REGION, 0x1000);
        let cache = PersistentJitCache::with_base_dir(dir.clone());
        cache.attach(PE_A);
        let hash = hash_guest_range(&mem, VA1, VA1 + 64).expect("hash");
        assert_eq!(fnv1a(&code), hash);
        cache.record_ready(&mem, VA1, VA1 + 64, 9, 5);
        cache.record_never(&mem, VA1 + 0x200);
        assert!(cache.test_entries_len() >= 2);
        // Flush happens on drop; keep `cache` scoped.
    }
    // Warm boot: reload from disk into a fresh handle.
    let warm = PersistentJitCache::with_base_dir(dir.clone());
    warm.attach(PE_A);
    // Byte-validated probe with freshly built memory holding same bytes.
    let mem2 = test_memory(&[(&VA1, &code), (&(VA1 + 0x200), &bad)], REGION, 0x1000);
    let probe = warm.probe(&mem2, VA1).expect("known-good hit");
    assert_eq!(probe.insn_count, 9);
    assert!(
        warm.never_vas().contains(&(VA1 + 0x200)),
        "negative entry survived round trip"
    );
    // Probe misses when current bytes differ from recorded ones.
    let other = [0xEB_u8; 64];
    let mem3 = test_memory(&[(&VA1, &other)], REGION, 0x1000);
    assert_eq!(warm.probe(&mem3, VA1), None);
}

#[test]
fn invalidation_drops_covered_entries_and_rewrites_file() {
    let dir = scratch_dir("invalidate");
    let code = [0x90_u8; 64];
    let v_outside = REGION + 0x400;
    {
        let mem = test_memory(&[(&VA1, &code), (&v_outside, &code)], REGION, 0x1000);
        let cache = PersistentJitCache::with_base_dir(dir.clone());
        cache.attach(PE_A);
        cache.record_ready(&mem, VA1, VA1 + 64, 4, 7);
        cache.record_ready(&mem, v_outside, v_outside + 64, 8, 7);
        assert_eq!(cache.test_entries_len(), 2);
        // Range covering VA1's whole extent drops exactly that record.
        cache.invalidate_range(VA1, 64);
        assert_eq!(cache.test_entries_len(), 1, "only uncovered rec remains");
    }
    // Reload proves the on-disk file was rewritten without the tombstone.
    let warm = PersistentJitCache::with_base_dir(dir.clone());
    warm.attach(PE_A);
    assert_eq!(
        warm.test_entries_len(),
        1,
        "tombstoned entry gone from disk"
    );
}

#[test]
fn version_mismatch_resets_file() {
    let dir = scratch_dir("version-reset");
    let opt = JitConfig::get().opt_level();
    let path = dir.join(format!("{:016x}.bin", jit_cache_key(PE_A, opt)));
    // Hand-write a body claiming a different WIE version.
    let stale_body = FileBody {
        wie_version: "0.0.0-old".to_string(),
        format_version: FORMAT_VERSION,
        key: jit_cache_key(PE_A, opt),
        opt_level: opt.to_string(),
        entries: vec![disk_rec(OptTier::Base, VA1, VA1 + 16)],
    };
    write_body(&path, &stale_body).expect("seed stale file");
    assert!(path.exists());

    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    assert_eq!(cache.test_entries_len(), 0, "stale entries rejected");
    assert!(!path.exists(), "version-mismatch file deleted (reset)");
}

// --- opt-level-aware keying (correctness prerequisite for variable
// --- per-compilation opt levels) ----------------------------------------

#[test]
fn cache_key_varies_with_opt_level() {
    // Pure-function half: the derived key must separate every opt level
    // Cranelift accepts, and must be stable for a given one.
    let keys: Vec<u64> = ["none", "speed", "speed_and_size"]
        .iter()
        .map(|o| jit_cache_key(PE_A, o))
        .collect();
    assert_ne!(keys[0], keys[1], "none vs speed must not collide");
    assert_ne!(keys[1], keys[2], "speed vs speed_and_size must not collide");
    assert_ne!(keys[0], keys[2], "none vs speed_and_size must not collide");
    // Stable (no per-call randomness), and independent of the PE hash.
    assert_eq!(jit_cache_key(PE_A, "none"), keys[0]);
    assert_ne!(jit_cache_key(PE_A + 1, "none"), keys[0]);
    // Length prefix: "speed" must not alias a longer string sharing a prefix.
    assert_ne!(jit_cache_key(PE_A, "speedy"), keys[1]);
}

#[test]
fn artifact_from_one_opt_level_is_not_served_to_another() {
    let dir = scratch_dir("opt-split");
    let code = [0x90_u8; 64];
    let bad = [0xCC_u8; 32];
    let mem = test_memory(&[(&VA1, &code), (&(VA1 + 0x200), &bad)], REGION, 0x1000);

    // Writer: a `WIE_JIT_OPT=none` process records one Ready and one Never.
    {
        let none = PersistentJitCache::with_base_dir_opt(dir.clone(), "none");
        none.attach(PE_A);
        none.record_ready(&mem, VA1, VA1 + 64, 9, 5);
        none.record_never(&mem, VA1 + 0x200);
        assert_eq!(none.test_entries_len(), 2);
    }
    // The `none` ledger must have landed on its OWN key-derived path, not
    // on the bare PE hash, and no other file may exist.
    let none_path = dir.join(format!("{:016x}.bin", jit_cache_key(PE_A, "none")));
    assert!(none_path.exists(), "none ledger file present");
    let speed_path = dir.join(format!("{:016x}.bin", jit_cache_key(PE_A, "speed")));
    assert!(!speed_path.exists(), "no speed ledger file yet");
    assert!(!dir.join(format!("{PE_A:016x}.bin")).exists());

    // Reader: a `WIE_JIT_OPT=speed` process must see NOTHING.
    {
        let speed = PersistentJitCache::with_base_dir_opt(dir.clone(), "speed");
        speed.attach(PE_A);
        assert_eq!(
            speed.test_entries_len(),
            0,
            "a none-compiled artifact must not be loaded by a speed run"
        );
        assert_eq!(speed.probe(&mem, VA1), None, "no cross-level probe hit");
        assert!(speed.never_vas().is_empty(), "no cross-level Never seed");
        // ... and it must not have clobbered the `none` ledger on drop.
    }
    assert!(none_path.exists(), "speed run left the none ledger alone");

    // Reader at the SAME opt level still gets the hit (keying did not
    // become so narrow that the cache stopped working).
    {
        let warm = PersistentJitCache::with_base_dir_opt(dir.clone(), "none");
        warm.attach(PE_A);
        assert_eq!(warm.test_entries_len(), 2);
        let probe = warm.probe(&mem, VA1).expect("same-level known-good hit");
        assert_eq!(probe.insn_count, 9);
        assert!(warm.never_vas().contains(&(VA1 + 0x200)));
    }
    // Two opt levels, two files.
    {
        let speed = PersistentJitCache::with_base_dir_opt(dir.clone(), "speed");
        speed.attach(PE_A);
        speed.record_ready(&mem, VA1, VA1 + 64, 11, 5);
    }
    assert!(speed_path.exists(), "speed ledger written to its own key");
    assert!(none_path.exists(), "none ledger still there");
}

#[test]
fn body_opt_level_mismatch_resets_even_when_key_matches() {
    // Defense in depth: the key already encodes the opt level, so a
    // mismatch here means a key collision or a hand-edited file. It must
    // still be refused, not served.
    let dir = scratch_dir("opt-body-mismatch");
    let opt = JitConfig::get().opt_level();
    let key = jit_cache_key(PE_A, opt);
    let path = dir.join(format!("{key:016x}.bin"));
    let lying = FileBody {
        wie_version: env!("CARGO_PKG_VERSION").to_string(),
        format_version: FORMAT_VERSION,
        key,
        opt_level: "speed_and_size".to_string(),
        entries: vec![disk_rec(OptTier::Base, VA1, VA1 + 16)],
    };
    write_body(&path, &lying).expect("seed lying file");

    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    assert_eq!(
        cache.test_entries_len(),
        0,
        "opt-level mismatch in the body must be refused"
    );
    assert!(!path.exists(), "mismatched file deleted (reset)");
}

#[test]
fn disabled_cache_is_inert() {
    let cache = PersistentJitCache::disabled();
    cache.attach(PE_A);
    let mem = test_memory(&[(&VA1, &[0x90; 8])], REGION, 0x1000);
    cache.record_ready(&mem, VA1, VA1 + 8, 1, 0);
    cache.invalidate_range(VA1, 8);
    cache.clear_all(true);
    assert_eq!(cache.test_entries_len(), 0);
    assert_eq!(cache.test_tier_entries_len(), 0);
    assert!(cache.probe(&mem, VA1).is_none());
    assert!(cache.never_vas().is_empty());
}

// --- per-record `compiled_at_opt` (the tier-up prerequisite) ----------
//
// Task 1 keyed the cache on the RUN-level opt level, which is sound while
// one process compiles everything at one level. Per-block tiering breaks
// that: one process compiles the same guest VA at both levels, so the
// record has to name the level that produced it. These tests are the
// RECORD-level half; `artifact_from_one_opt_level_is_not_served_to_another`
// above is the file-level half.

#[test]
fn speed_compiled_record_is_not_served_to_a_none_compile() {
    // A record that only ever succeeded at `speed`, sitting on the `none`
    // ledger's own key (key collision or hand edit): it must be refused at
    // the RECORD, not served.
    let dir = scratch_dir("rec-speed-into-none");
    let code = [0x90_u8; 64];
    let opt = JitConfig::get().opt_level();
    let key = jit_cache_key(PE_A, opt);
    let path = dir.join(format!("{key:016x}.bin"));
    write_body(
        &path,
        &FileBody {
            wie_version: env!("CARGO_PKG_VERSION").to_string(),
            format_version: FORMAT_VERSION,
            key,
            opt_level: opt.to_string(),
            entries: vec![disk_rec(OptTier::Speed, VA1, VA1 + 64)],
        },
    )
    .expect("seed file");

    let cache = PersistentJitCache::with_base_dir_opt(dir.clone(), "none");
    cache.attach(PE_A);
    assert_eq!(
        cache.test_entries_len(),
        0,
        "a speed-compiled record must not be served to a none compile"
    );
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    assert_eq!(
        cache.probe(&mem, VA1),
        None,
        "no probe hit from a speed record"
    );
    assert!(cache.never_vas().is_empty());
}

#[test]
fn none_compiled_record_is_not_served_to_a_speed_compile() {
    let dir = scratch_dir("rec-none-into-speed");
    let code = [0x90_u8; 64];
    let key = jit_cache_key(PE_A, "speed");
    let path = dir.join(format!("{key:016x}.bin"));
    write_body(
        &path,
        &FileBody {
            wie_version: env!("CARGO_PKG_VERSION").to_string(),
            format_version: FORMAT_VERSION,
            key,
            opt_level: "speed".to_string(),
            entries: vec![disk_rec(OptTier::Base, VA1, VA1 + 64)],
        },
    )
    .expect("seed file");

    let cache = PersistentJitCache::with_base_dir_opt(dir.clone(), "speed");
    cache.attach(PE_A);
    assert_eq!(
        cache.test_entries_len(),
        0,
        "a none-compiled record must not be served to a speed compile"
    );
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    assert_eq!(
        cache.probe(&mem, VA1),
        None,
        "no probe hit from a none record"
    );
}

#[test]
fn unknown_record_tier_code_is_rejected() {
    let dir = scratch_dir("rec-unknown-code");
    let opt = JitConfig::get().opt_level();
    let key = jit_cache_key(PE_A, opt);
    let path = dir.join(format!("{key:016x}.bin"));
    let mut bad = disk_rec(OptTier::Base, VA1, VA1 + 64);
    bad.compiled_at_opt = 200; // no such tier
    write_body(
        &path,
        &FileBody {
            wie_version: env!("CARGO_PKG_VERSION").to_string(),
            format_version: FORMAT_VERSION,
            key,
            opt_level: opt.to_string(),
            entries: vec![bad],
        },
    )
    .expect("seed file");

    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    assert_eq!(
        cache.test_entries_len(),
        0,
        "an unknown tier code must be rejected, never guessed"
    );
}

#[test]
fn tiered_record_lands_in_the_tier_ledger_only() {
    // End-to-end routing: a VA compiled at the tier level is filed under
    // the TIER key, so the base run cannot read its own record back, while
    // a later `WIE_JIT_OPT=speed` run loads that same file as its base.
    let dir = scratch_dir("rec-tier-routing");
    let code = [0x90_u8; 64];
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    {
        let none = PersistentJitCache::with_base_dir_opt(dir.clone(), "none");
        none.attach(PE_A);
        none.mark_tiered(VA1);
        none.record_ready(&mem, VA1, VA1 + 64, 7, 2);
        assert_eq!(none.test_entries_len(), 0, "not in the base ledger");
        assert_eq!(none.test_tier_entries_len(), 1, "in the tier ledger");
        assert_eq!(none.probe(&mem, VA1), None, "base run cannot read it back");
    }
    // A second, unrelated VA in the same process stays on the base ledger.
    {
        let none = PersistentJitCache::with_base_dir_opt(dir.clone(), "none");
        none.attach(PE_A);
        let other = VA1 + 0x200;
        none.record_ready(&mem, other, other + 64, 8, 2);
        assert_eq!(none.test_entries_len(), 1);
        assert_eq!(
            none.test_tier_entries_len(),
            0,
            "a fresh handle never LOADS the tier ledger — it may write tier \
             verdicts but must not consume another level's"
        );
    }
    // The `speed` run reads the tier file as its OWN base file.
    {
        let speed = PersistentJitCache::with_base_dir_opt(dir.clone(), "speed");
        speed.attach(PE_A);
        let probe = speed
            .probe(&mem, VA1)
            .expect("tier knowledge reaches speed");
        assert_eq!(probe.insn_count, 7);
        assert_eq!(speed.probe(&mem, VA1 + 0x200), None);
    }
}

#[test]
fn format_version_is_four_and_v2_files_are_deleted() {
    // v2 recorded no per-record level, so those files are not merely
    // unreadable — they would be read as if every record were base-level.
    // v3 is the one old layout this build *does* read, and
    // `v3_file_is_migrated_with_no_entry_evidence` below proves the read is
    // faithful — a misparse there would invent an entry count and silently
    // put the eager-compile storm straight back.
    assert_eq!(FORMAT_VERSION, 4);
    let dir = scratch_dir("v2-reset");
    let opt = JitConfig::get().opt_level();
    let key = jit_cache_key(PE_A, opt);
    let path = dir.join(format!("{key:016x}.bin"));
    write_body(
        &path,
        &FileBody {
            wie_version: env!("CARGO_PKG_VERSION").to_string(),
            format_version: 2,
            key,
            opt_level: opt.to_string(),
            entries: vec![disk_rec(OptTier::Base, VA1, VA1 + 16)],
        },
    )
    .expect("seed v2 file");
    assert!(path.exists());

    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    assert_eq!(cache.test_entries_len(), 0, "v2 records rejected");
    assert!(!path.exists(), "v2 file deleted, not orphaned");
}

/// A v3 file must load its records **and** must not lend any of them entry
/// evidence: the v3 layout has no count field, so the only safe reading is
/// "compiled, possibly never run" ⇒ never eager.
///
/// This is the migration's whole risk: a reader that misparsed the old
/// record into a plausible count would reintroduce the exact bug the count
/// exists to fix, silently and only on machines with a pre-existing warm
/// cache.
#[test]
fn v3_file_is_migrated_with_no_entry_evidence() {
    let dir = scratch_dir("v3-migrate");
    let opt = JitConfig::get().opt_level();
    let key = jit_cache_key(PE_A, opt);
    let path = dir.join(format!("{key:016x}.bin"));
    let code = [0x90_u8; 64];
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    let bytes_hash = hash_guest_range(&mem, VA1, VA1 + 64).expect("hash");
    // Hand-encode the layout v3 wrote: the same header, then a record with
    // no `entries` field at all.
    let body = FileBodyV3 {
        wie_version: env!("CARGO_PKG_VERSION").to_string(),
        format_version: 3,
        key,
        opt_level: opt.to_string(),
        entries: vec![DiskEntryV3 {
            va: VA1,
            guest_end: VA1 + 64,
            bytes_hash,
            insn_count: 9,
            inv_gen: 5,
            never: false,
            compiled_at_opt: OptTier::Base.code(),
        }],
    };
    let encoded = bincode::encode_to_vec(&body, bincode::config::standard()).expect("encode v3");
    let mut payload = Vec::with_capacity(MAGIC.len() + encoded.len());
    payload.extend_from_slice(&MAGIC);
    payload.extend_from_slice(&encoded);
    fs::write(&path, &payload).expect("seed v3 file");

    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    assert_eq!(
        cache.test_entries_len(),
        1,
        "v3 record migrated, not dropped"
    );
    assert!(
        path.exists(),
        "migrated file kept, rewritten at the next flush"
    );
    let probe = cache.probe(&mem, VA1).expect("v3 record still validates");
    assert_eq!(
        probe.insn_count, 9,
        "the rest of the record survives intact"
    );
    assert_eq!(probe.entries, 0, "absent count is not invented");
    assert!(
        !probe.wants_eager(),
        "a migrated record never takes the eager path"
    );

    // And once this run rewrites the file, it is a v4 file that still says
    // "no evidence" rather than a v3 one that has to keep being migrated.
    cache.finish();
    let reloaded = PersistentJitCache::with_base_dir(dir.clone());
    reloaded.attach(PE_A);
    let again = reloaded.probe(&mem, VA1).expect("rewritten file reloads");
    assert_eq!(again.entries, 0);
    assert!(!again.wants_eager());
}

/// Entry evidence belongs to the *bytes*: a re-install of the same bytes
/// keeps it, different bytes start from zero.
#[test]
fn entry_evidence_survives_a_reinstall_of_the_same_bytes_only() {
    let dir = scratch_dir("entry-merge");
    let code = [0x90_u8; 64];
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    cache.record_ready(&mem, VA1, VA1 + 64, 9, 5);
    let fresh = cache.probe(&mem, VA1).expect("probe");
    assert_eq!(fresh.entries, 0, "a fresh install carries no evidence");
    assert!(!fresh.wants_eager());

    cache.count_entry(VA1, 2);
    let earned = cache.probe(&mem, VA1).expect("probe");
    assert_eq!(earned.entries, 2, "publish reached the record");
    assert!(earned.wants_eager());

    // A re-record of the same bytes (resync / invalidation replay) must not
    // reset what the block earned.
    cache.record_ready(&mem, VA1, VA1 + 64, 9, 5);
    assert_eq!(
        cache.probe(&mem, VA1).expect("probe").entries,
        2,
        "same bytes keep the evidence across a re-install"
    );

    // Different bytes are different code, so the evidence must not carry.
    mem.write(VA1, &[0xCC_u8; 8]).expect("patch bytes");
    cache.record_ready(&mem, VA1, VA1 + 64, 9, 5);
    let changed = cache.probe(&mem, VA1).expect("probe");
    assert_eq!(changed.entries, 0, "new bytes: evidence reset");
    assert!(!changed.wants_eager());
}

/// The count has to survive the process boundary — that is the whole point,
/// and `finish()` (not `Drop`) is the hook a guest session actually reaches.
#[test]
fn entry_evidence_is_persisted_and_drives_the_warm_boot() {
    let dir = scratch_dir("entry-disk");
    let code = [0x90_u8; 64];
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    {
        let cache = PersistentJitCache::with_base_dir(dir.clone());
        cache.attach(PE_A);
        cache.record_ready(&mem, VA1, VA1 + 64, 9, 5);
        cache.count_entry(VA1, 2);
        cache.finish();
    }
    let warm = PersistentJitCache::with_base_dir(dir.clone());
    warm.attach(PE_A);
    let probe = warm.probe(&mem, VA1).expect("warm probe");
    assert_eq!(probe.entries, 2);
    assert!(
        probe.wants_eager(),
        "a block that ran twice compiles eagerly"
    );
    assert!(!probe.restored, "ledger-only hit installs nothing itself");
}

/// A handle with nothing recorded must not touch the disk.
///
/// This is an exit-latency property, not tidiness: one ledger rewrite of 62
/// bytes measured 2.5-13 ms on this host, and the end-of-session hook is
/// followed by `Drop` — so a warm run that learns nothing used to pay a
/// double rewrite of both ledger files (~10-25 ms) on a guest whose entire
/// boot is 12 ms.
#[test]
fn a_clean_handle_does_not_rewrite_the_file() {
    let dir = scratch_dir("clean-no-write");
    let opt = JitConfig::get().opt_level();
    let key = jit_cache_key(PE_A, opt);
    let path = dir.join(format!("{key:016x}.bin"));
    // A file this build cannot parse stands in for "the previous contents":
    // if a flush wrote, it would replace these bytes with a real ledger.
    let sentinel = b"not a ledger at all".to_vec();
    fs::write(&path, &sentinel).expect("seed sentinel");

    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A); // loads nothing: the sentinel is unreadable
    assert_eq!(cache.test_entries_len(), 0);
    cache.finish(); // the end-of-session hook, on a handle that learned nothing

    assert_eq!(
        fs::read(&path).expect("read back"),
        sentinel,
        "a clean flush must be a no-op, not a rewrite"
    );
}

/// An entry is not a compile: publishing one must never turn a negative
/// verdict into a positive row.
#[test]
fn entry_evidence_never_resurrects_a_never_verdict() {
    let dir = scratch_dir("entry-never");
    let bad = [0xCC_u8; 32];
    let mem = test_memory(&[(&VA1, &bad)], REGION, 0x1000);
    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    cache.record_never(&mem, VA1);
    cache.count_entry(VA1, 2);
    assert_eq!(
        cache.test_row(VA1).map(|r| r.0),
        Some(true),
        "still a Never after an entry publish"
    );
    assert!(cache.probe(&mem, VA1).is_none());
}

/// The three populations, as the persisted file records them: `0` for
/// compiled-and-never-entered, `1` for entered exactly once, and only `2`+
/// eager. The first publish is what makes "entered once" observable at all.
#[test]
fn one_entry_is_recorded_but_never_eager() {
    let dir = scratch_dir("entry-once");
    let code = [0x90_u8; 64];
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    cache.record_ready(&mem, VA1, VA1 + 64, 9, 5);
    assert_eq!(cache.probe(&mem, VA1).expect("probe").entries, 0);

    cache.count_entry(VA1, 1); // the tally's first-entry publish
    let once = cache.probe(&mem, VA1).expect("probe");
    assert_eq!(once.entries, 1, "entered exactly once is recorded as 1");
    assert!(
        !once.wants_eager(),
        "one entry is not evidence of a loop: it will be entered once again"
    );
    cache.finish();

    let warm = PersistentJitCache::with_base_dir(dir.clone());
    warm.attach(PE_A);
    let p = warm.probe(&mem, VA1).expect("warm probe");
    assert_eq!(p.entries, 1, "and it survives the process boundary");
    assert!(!p.wants_eager());
}

/// Several guest threads running one block: `entries` is the **largest
/// per-thread count, not a total** — and the threshold has to stay honest
/// under that meaning.
///
/// Four threads that each enter a block exactly once publish four `1`s (each
/// thread's tally reports its first entry). If the record summed them it
/// would hold `4`, clear `EAGER_MIN_ENTRIES`, and a warm boot would compile a
/// rendezvous block eagerly — the same mistake as promoting every `Ready`
/// record, just wearing threads. Under `max` it stays `1`: next boot the
/// first thread to arrive compiles it and the rest find it `Ready`, so the
/// cost of refusing is one compile, exactly as for a single-threaded block
/// entered once.
#[test]
fn entries_is_the_largest_per_thread_count_not_a_total() {
    let dir = scratch_dir("entries-threads");
    let code = [0x90_u8; 64];
    let mem = test_memory(&[(&VA1, &code)], REGION, 0x1000);
    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE_A);
    cache.record_ready(&mem, VA1, VA1 + 64, 9, 5);

    // Four threads, one entry each: four publishes of level 1.
    for _ in 0..4 {
        cache.count_entry(VA1, 1);
    }
    let cross = cache.probe(&mem, VA1).expect("probe");
    assert_eq!(cross.entries, 1, "max per thread, not a sum of 4");
    assert!(
        !cross.wants_eager(),
        "a block each thread enters once costs one compile, not N"
    );

    // One thread re-entering is what earns the eager compile.
    cache.count_entry(VA1, 2);
    let earned = cache.probe(&mem, VA1).expect("probe");
    assert_eq!(earned.entries, 2, "one thread's second entry is enough");
    assert!(earned.wants_eager());

    // Order does not matter: a later, lower publish cannot lower the record.
    cache.count_entry(VA1, 1);
    assert_eq!(
        cache.probe(&mem, VA1).expect("probe").entries,
        2,
        "the merge is a monotone max"
    );
}

/// The eager rule itself, with no engine in the way: what a warm boot does
/// with 0, 1, 2+ entries, and with restored code.
#[test]
fn eager_rule_is_entry_evidence_and_never_a_restore() {
    let probe = |entries, restored| LedgerProbe {
        insn_count: 3,
        entries,
        restored,
    };
    assert_eq!(EAGER_MIN_ENTRIES, 2);
    // The two shapes the storm was made of: compiled but never entered, and
    // entered exactly once. Neither can save a dispatch by compiling early.
    assert!(!probe(0, false).wants_eager());
    assert!(!probe(1, false).wants_eager());
    // Re-entered: it will be re-entered again, so it must be compiled before
    // the loop rather than inside it.
    assert!(probe(2, false).wants_eager());
    assert!(probe(64, false).wants_eager());
    // Already replayed: the block is installed, a "compile" here is a
    // duplicate of code that is about to run.
    assert!(!probe(9, true).wants_eager());
}

#[test]
fn fnv1a_is_stable() {
    // FNV-1a reference vector for "foobar".
    assert_eq!(fnv1a(b"foobar"), 0x85944171f73967e8);
}

#[test]
fn test_processes_never_persist_by_default() {
    // We ARE a `cfg(test)` process, so the default must be disabled. This
    // is the property the nextest integration suites depend on: they link
    // wie-cpu WITHOUT `cfg(test)`, so for them the load-bearing half of
    // the condition is the `NEXTEST` probe, and `under_test` below stands
    // in for it.
    assert!(under_test_process());
    assert!(resolve_config(None, true).is_none());
}

#[test]
fn non_test_process_keeps_the_default_dir() {
    // The non-test default must be unchanged by the isolation work.
    assert!(resolve_config(None, false).is_some());
}

#[test]
fn explicit_env_always_wins_over_test_detection() {
    // `under_test` says "off", but an explicit dir is honoured so a
    // developer can debug the ledger from a test.
    let explicit = Some("/tmp/wie-jit-cache-explicit".to_string());
    assert_eq!(
        resolve_config(explicit.clone(), true),
        Some(PathBuf::from("/tmp/wie-jit-cache-explicit"))
    );
    // ... and the disabling spellings still disable, in tests and out.
    for off in ["", "0", "false", "FALSE", "off", "Off"] {
        let v = Some(off.to_string());
        assert!(
            resolve_config(v.clone(), false).is_none(),
            "{off:?} must disable"
        );
        assert!(resolve_config(v, true).is_none(), "{off:?} must disable");
    }
}

#[test]
fn boolean_on_spellings_resolve_to_the_default_dir_not_a_relative_path() {
    // Regression: `WIE_JIT_CACHE=1` used to fall through to
    // `Some(PathBuf::from("1"))`, creating a directory named `1` in the cwd
    // and writing the ledger into it. Every knob in this table spells "on"
    // as `1`/`true`/`on`/`yes`, and `WIE_JIT_CODE_CACHE` already honours
    // exactly those, so this knob must too.
    for on in ["1", "true", "TRUE", "on", "On", "yes", "YES"] {
        let v = Some(on.to_string());
        assert_eq!(
            resolve_config(v.clone(), false),
            Some(default_cache_dir()),
            "{on:?} must mean \"on\", not a directory called {on:?}"
        );
        // ... and in a test process it must not re-enable persistence, the
        // same isolation guarantee `None` gets.
        assert!(
            resolve_config(v, true).is_none(),
            "{on:?} must not defeat test isolation"
        );
    }
}

#[test]
fn a_real_directory_override_is_still_honoured() {
    // The boolean arm must not swallow genuine paths.
    let dir = Some("/tmp/wie-jit-cache-some-dir".to_string());
    assert_eq!(
        resolve_config(dir.clone(), false),
        Some(PathBuf::from("/tmp/wie-jit-cache-some-dir"))
    );
    assert_eq!(
        resolve_config(dir, true),
        Some(PathBuf::from("/tmp/wie-jit-cache-some-dir"))
    );
}
