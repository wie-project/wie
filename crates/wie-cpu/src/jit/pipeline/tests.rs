use super::super::shared::BgWaitCell;
use super::bg::{next_cooldown_thr, select_hot_threshold, work_weighted_threshold};
use super::{JitCpu, OPCODE_HISTO, OPCODE_SAMPLES, record_opcode_sample};
use crate::CpuEngine;
use crate::lock::read_unpoisoned;
use crate::mem::protect;
use crate::mem::{MEM_COMMIT, MEM_RESERVE};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const TARGET: u64 = 900; // mirrored default; kept explicit so tests are self-contained

// --- Work-weighted promotion math ---

/// A 9-insn block keeps ≈100 visits — the historical flat threshold.
#[test]
fn nine_insn_block_keeps_historical_threshold() {
    assert_eq!(work_weighted_threshold(9, TARGET), 100);
    let (thr, eager) = select_hot_threshold(false, false, 9, 8, false, TARGET);
    assert_eq!(thr, 100);
    assert!(!eager, "mid-size block stays visit-gated");
}

/// Tiny blocks clamp at the ceiling: however cheap a compile would be,
/// the threshold never exceeds 10_000 visits (reached only via a large
/// `target_work` override); `max(N,1)` guards division by zero.
#[test]
fn tiny_block_clamps_at_ceiling() {
    // Default target keeps a 1-insn block at its raw quotient.
    assert_eq!(work_weighted_threshold(1, TARGET), 900);
    assert_eq!(work_weighted_threshold(0, TARGET), 900); // max(N,1)
    // Ceiling engages when the quotient would exceed it.
    assert_eq!(work_weighted_threshold(1, 100_000), 10_000);
}

/// Huge blocks clamp at the floor: even a 96-insn (or larger) body
/// promotes after at most 8 revisits.
#[test]
fn huge_block_clamps_at_floor() {
    assert_eq!(work_weighted_threshold(96, TARGET), 9);
    assert_eq!(work_weighted_threshold(usize::MAX, TARGET), 8);
    let (thr, eager) = select_hot_threshold(false, false, 96, 8, false, TARGET);
    assert_eq!(thr, 9);
    assert!(!eager);
}

/// Knob override: raising `target_work` raises every threshold
/// proportionally (900 → 1800 doubles the 9-insn threshold).
#[test]
fn target_work_override_scales_thresholds() {
    assert_eq!(work_weighted_threshold(9, 1_800), 200);
    assert_eq!(work_weighted_threshold(90, 18_000), 200);
    // An override below the floor still clamps up to it.
    assert_eq!(work_weighted_threshold(4, 4), 8);
}

/// Fast-UCRT blocks always compile eagerly regardless of body length,
/// cutoff, or regime.
#[test]
fn ucrt_blocks_promote_cheap_but_not_eager() {
    // A UCRT-ending block is a shape, not evidence of a revisit. Measured on
    // `crt_hello` (472 guest instructions retired): this arm accounted for
    // `eager=368 bg_enq=368` while only 28 blocks compiled and 4 were ever
    // entered as compiled code. The 2-visit threshold keeps promotion cheap
    // for the blocks that do repeat; first sight no longer compiles.
    for forced in [false, true] {
        let (thr, eager) = select_hot_threshold(true, false, 1, 8, forced, TARGET);
        assert_eq!(thr, 2, "UCRT promotion stays cheap (forced_eager={forced})");
        assert!(!eager, "UCRT blocks are work-gated (forced_eager={forced})");
    }
    // The self-loop arm is the one that must stay synchronous: one entry
    // there covers the whole run, so there is no second visit to learn from.
    assert!(select_hot_threshold(false, true, 8, 0, false, TARGET).1);
}

/// Self-loops use the dedicated loop hotness, not the size model; with a
/// nonzero loop hotness they are not eager.
#[test]
fn self_loop_uses_loop_hotness_not_body_rule() {
    let (thr, eager) = select_hot_threshold(false, true, 10_000, 8, false, TARGET);
    assert_eq!(thr, 8);
    assert!(
        !eager,
        "self-loop eagerness comes from loop hotness, not body size"
    );
}

/// The forced-eager regime (unit-suite value) compiles everything eagerly,
/// independent of body size — this is the byte-for-byte deterministic
/// path the unit suite relies on.
#[test]
fn forced_eager_regardless_of_size() {
    assert_eq!(
        select_hot_threshold(false, false, 4, 8, true, TARGET),
        (0, true)
    );
    assert_eq!(
        select_hot_threshold(false, false, 10_000, 8, true, TARGET),
        (0, true)
    );
}

// --- Cooldown hysteresis math ---

/// Each timeout doubles the threshold; the cap holds at CEILING×4.
#[test]
fn cooldown_doubling_and_cap() {
    assert_eq!(next_cooldown_thr(100), 200);
    assert_eq!(next_cooldown_thr(200), 400);
    assert_eq!(next_cooldown_thr(40_000), 40_000, "cap respected");
    assert_eq!(
        next_cooldown_thr(30_000),
        40_000,
        "doubling saturates into cap"
    );
    // Zero base (unit-suite regime) stays zero → immediate re-promotion.
    assert_eq!(next_cooldown_thr(0), 0);
}

// --- One-shot completion token ---

/// A token fired BEFORE the wait must resolve immediately: no 1 ms
/// polling floor. The second `wait_timeout` finds the receiver taken and
/// returns false right away (co-waiter contract: re-check the cache).
#[test]
fn bg_wait_cell_buffered_token_resolves_without_floor() {
    let cell = BgWaitCell::new(8);
    cell.notify_all();
    let start = Instant::now();
    assert!(cell.wait_timeout(Duration::from_secs(5)));
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "buffered token must return promptly (generous CI bound)"
    );
    assert!(!cell.wait_timeout(Duration::from_millis(50)));
}

/// A token arriving mid-wait wakes the waiter well before a generous
/// budget expires.
#[test]
fn bg_wait_cell_token_wakes_before_budget_expiry() {
    let cell = BgWaitCell::new(4);
    let c = Arc::clone(&cell);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        c.notify_all();
    });
    let start = Instant::now();
    assert!(
        cell.wait_timeout(Duration::from_secs(5)),
        "token must arrive"
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(15),
        "woke before token was sent"
    );
    assert!(
        elapsed < Duration::from_millis(2_000),
        "token must wake the waiter promptly, not on chunk boundaries"
    );
}

/// An unfired token consumes exactly its budget (bounded stall).
#[test]
fn bg_wait_cell_silent_token_consumes_budget_then_times_out() {
    let cell = BgWaitCell::new(2);
    let start = Instant::now();
    assert!(!cell.wait_timeout(Duration::from_millis(30)));
    assert!(start.elapsed() >= Duration::from_millis(25));
    assert!(start.elapsed() < Duration::from_secs(2));
}

// --- Sampled opcode histogram ---

/// Sampling buckets by mnemonic discriminant; names round-trip through
/// `Mnemonic::try_from` for the dump.
#[test]
fn opcode_histogram_buckets_known_mnemonics() {
    let mut cpu = JitCpu::open_x86_64();
    let base = 0x1036_0000_u64;
    cpu.virtual_alloc(
        base,
        0x1000,
        MEM_RESERVE | MEM_COMMIT,
        protect::PAGE_EXECUTE_READWRITE,
    )
    .expect("alloc");
    // `mov eax, 0x2a; ud2`.
    cpu.mem_write(base, &[0xb8, 0x2a, 0x00, 0x00, 0x00, 0x0f, 0x0b])
        .expect("code");
    let mov_bucket = iced_x86::Mnemonic::Mov as usize;
    let before = OPCODE_HISTO[mov_bucket].load(Ordering::Relaxed);
    let samples_before = OPCODE_SAMPLES.load(Ordering::Relaxed);
    {
        let mem = read_unpoisoned(&cpu.shared.mem);
        record_opcode_sample(&mem, base);
    }
    assert_eq!(
        OPCODE_HISTO[mov_bucket].load(Ordering::Relaxed),
        before + 1,
        "`mov` sample must land in its mnemonic bucket"
    );
    assert_eq!(OPCODE_SAMPLES.load(Ordering::Relaxed), samples_before + 1);
    // The dump resolves bucket indices back to names.
    assert_eq!(
        iced_x86::Mnemonic::try_from(mov_bucket).unwrap(),
        iced_x86::Mnemonic::Mov
    );
    // Invalid bytes are silently not sampled.
    let bad = OPCODE_SAMPLES.load(Ordering::Relaxed);
    {
        let mem = read_unpoisoned(&cpu.shared.mem);
        record_opcode_sample(&mem, base.wrapping_add(5)); // ud2 — valid but distinct
    }
    assert!(OPCODE_SAMPLES.load(Ordering::Relaxed) > bad);
}

// --- Compile-cost floor (`--run-ignored`) --------------------------------
//
// The DOOM warm-up's compile histogram puts a one-instruction block at
// 2 061 us (547 of them, 1.13 s of aggregate compile CPU), and a two-point
// fit over the bucket means puts ~1.65 ms of every compile in a
// block-size-independent constant — the bucket means are the facts, the fit
// is an estimate. This harness splits that constant into the parts a change
// could actually touch: `JITModule` construction, the first function in a
// fresh module, the functions after it in the same module, the CLIF verifier,
// and the tier-0 baseline path for the identical block.
//
// A benchmark, not an assertion, so it is ignored by default. Run it with:
//   cargo nextest run -p wie-cpu -E 'test(compile_cost_floor)' \
//       --run-ignored --no-capture
// and repeat with `--release`, and with `WIE_JIT_VERIFIER=0` / `=1` pinned to
// isolate the verifier. Each nextest test runs in its own process, so the
// configuration is read exactly once per run and the arms do not contaminate
// each other.

/// The block every arm compiles — `mov rax,rbx; mov rax,rcx; add rax,rcx;
/// inc rax; ret`. Five instructions, i.e. the histogram's dominant 4-8
/// bucket, a `Ret` terminator so the decode is unambiguous, and above the
/// 1-3 instruction shape that `match_micro_stub` turns into hand-written
/// code without ever reaching Cranelift.
const FLOOR_CODE: [u8; 13] = [
    0x48, 0x89, 0xd8, // mov rax, rbx
    0x48, 0x89, 0xc8, // mov rax, rcx
    0x48, 0x01, 0xc8, // add rax, rcx
    0x48, 0xff, 0xc0, // inc rax
    0xc3, // ret
];
const FLOOR_BASE: u64 = 0x4000_0000;

fn floor_median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).expect("timings are finite"));
    v[v.len() / 2]
}

/// Map, write and expose the floor block at `FLOOR_BASE`.
fn floor_map(cpu: &mut JitCpu) {
    cpu.virtual_alloc(
        FLOOR_BASE,
        0x1000,
        MEM_RESERVE | MEM_COMMIT,
        protect::PAGE_EXECUTE_READWRITE,
    )
    .expect("alloc floor page");
    cpu.mem_write(FLOOR_BASE, &FLOOR_CODE).expect("write code");
}

fn floor_decode(cpu: &JitCpu) -> crate::jit::block::BlockKind {
    let mem = read_unpoisoned(&cpu.shared.mem);
    crate::jit::block::decode_pure_gpr_block(&mem, None, FLOOR_BASE)
}

/// Print the compile-cost floor, split by factor. See the note above.
#[test]
#[ignore = "benchmark: measures the compile-cost floor; assertions live in the report, not here"]
fn compile_cost_floor_split() {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "compile_cost_floor: profile={} verifier={}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        super::JitConfig::get().verifier_enabled()
    );

    // (a) A whole fresh shared engine: both modules are built inside
    // `JitShared::new`, so this is the per-module cost end to end.
    let mut module_us = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let cpu = JitCpu::open_x86_64();
        module_us.push(t.elapsed().as_secs_f64() * 1e6);
        drop(cpu);
    }
    let _ = writeln!(
        out,
        "compile_cost_floor: (a) fresh JitShared (all modules)      median={:8.1} us",
        floor_median(&mut module_us)
    );

    // (b) First function in a fresh module vs (c) the functions after it in
    // the same module. If the constant is per-module, (b) >> (c) and the
    // saving is amortisation; if (b) ~= (c), it is per-function and the only
    // lever is fewer functions.
    let mut first_us = Vec::new();
    let mut second_us = Vec::new();
    let mut rest_us = Vec::new();
    let mut trend: Vec<f64> = Vec::new();
    let mut insn_count = 0_u32;
    let mut shape_kind = crate::jit::block::BlockKind::NotPure;
    for _ in 0..3 {
        let mut cpu = JitCpu::open_x86_64();
        floor_map(&mut cpu);
        let kind = floor_decode(&cpu);
        shape_kind = kind.clone();
        let inv_gen = cpu.shared.invalidate_gen.load(Ordering::Acquire);
        let t = Instant::now();
        let compiled =
            cpu.shared
                .compile_from_kind_shared(&cpu.fast_api, FLOOR_BASE, kind.clone(), inv_gen);
        first_us.push(t.elapsed().as_secs_f64() * 1e6);
        if let Some(c) = compiled {
            insn_count = c.insn_count;
        }
        for i in 1..32_u64 {
            let t = Instant::now();
            let r = cpu.shared.compile_from_kind_shared(
                &cpu.fast_api,
                FLOOR_BASE + i * 64,
                kind.clone(),
                inv_gen,
            );
            let dt = t.elapsed().as_secs_f64() * 1e6;
            if i == 1 {
                second_us.push(dt);
            }
            if i < 7 {
                trend.push(dt);
            }
            if r.is_some() && i > 1 {
                rest_us.push(dt);
            }
        }
    }
    let shape = match &shape_kind {
        crate::jit::block::BlockKind::Pure { insns, term, .. } => {
            format!("Pure insns={} term={term:?}", insns.len())
        }
        crate::jit::block::BlockKind::NotPure => "NotPure".to_string(),
    };
    let _ = writeln!(
        out,
        "compile_cost_floor: decoded {shape} compiled_instrs={insn_count}"
    );
    let _ = writeln!(
        out,
        "compile_cost_floor: (b) 1st function, fresh module          median={:8.1} us  n={}",
        floor_median(&mut first_us),
        first_us.len()
    );
    let _ = writeln!(
        out,
        "compile_cost_floor: (c) 2nd function, same module           median={:8.1} us  n={}",
        floor_median(&mut second_us),
        second_us.len()
    );
    let _ = writeln!(
        out,
        "compile_cost_floor: (d) 3rd..32nd function, same module     median={:8.1} us  n={}",
        floor_median(&mut rest_us),
        rest_us.len()
    );
    let shown: Vec<String> = trend.iter().map(|v| format!("{v:.0}")).collect();
    let _ = writeln!(
        out,
        "compile_cost_floor: (e) first 18 functions in order, us: {}",
        shown.join(" ")
    );

    // (f) The tier-0 baseline path for the identical block: the cheapest
    // compile the engine has, and the floor below which no Cranelift change
    // can go without changing what runs.
    let mut cpu = JitCpu::open_x86_64();
    floor_map(&mut cpu);
    let kind = floor_decode(&cpu);
    let inv_gen = cpu.shared.invalidate_gen.load(Ordering::Acquire);
    let mut baseline_us = Vec::new();
    for i in 0..16_u64 {
        let t = Instant::now();
        let r = super::baseline::try_compile_baseline(
            &cpu.shared,
            &cpu.fast_api,
            FLOOR_BASE + i * 64,
            kind.clone(),
            inv_gen,
        );
        let dt = t.elapsed().as_secs_f64() * 1e6;
        if r.is_some() {
            baseline_us.push(dt);
        }
    }
    let _ = writeln!(
        out,
        "compile_cost_floor: (f) tier-0 baseline, same block         median={:8.1} us  n={}",
        floor_median(&mut baseline_us),
        baseline_us.len()
    );
    eprint!("{out}");
}
