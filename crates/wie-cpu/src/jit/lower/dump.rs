//! `WIE_JIT_DUMP_IR` / `WIE_JIT_DUMP_ASM` / `WIE_JIT_MAP` dump writers.
//!
//! Split out of `lower.rs` (file-size policy, ADR-002). All three are env-gated
//! and cost one config read when off; nothing in the compile path depends on
//! what they write.

use super::super::tier::OptTier;

/// How many blocks `WIE_JIT_DUMP_IR` writes before it stops.
const IR_DUMP_BLOCKS: u32 = 2000;

/// Dump one block in this many.
///
/// A stride, not a head: the first two thousand blocks of a real guest are
/// start-up code, and both 7-Zip and DOOM Retro produced *zero* 32-bit masks
/// from them while their steady-state loops are a different population
/// entirely. Sampling across the whole run is what makes the dump represent the
/// program instead of its prologue.
///
/// `WIE_JIT_DUMP_IR_STRIDE=1` overrides it to dump every block — the only way
/// to reach a *specific* block once a guest has thousands of them, since the
/// compiled index of a hot loop is not predictable in advance.
const IR_DUMP_STRIDE: u32 = 50;

/// The effective dump stride: `WIE_JIT_DUMP_IR_STRIDE` or [`IR_DUMP_STRIDE`].
fn ir_dump_stride() -> u32 {
    static STRIDE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *STRIDE.get_or_init(|| {
        std::env::var("WIE_JIT_DUMP_IR_STRIDE")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(IR_DUMP_STRIDE)
    })
}

/// `WIE_JIT_DUMP_IR_RIP=<hex>[-<hex>]` — dump only blocks starting in this
/// guest range, at every compile.
///
/// The stride and the block cap exist so a *sample* of a whole run fits in a
/// file, but a hot loop's compiled index depends on how much startup code the
/// guest compiles first, which is not predictable: DOOM Retro's palette scan
/// was compiled past the 2,000-block cap on every attempt. Naming the guest
/// address is exact and cheap when you already know which block you are chasing
/// (an OS sampler attributes the time; this dumps that block).
fn ir_dump_rip_filter() -> Option<(u64, u64)> {
    static RANGE: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();
    *RANGE.get_or_init(|| {
        let raw = std::env::var("WIE_JIT_DUMP_IR_RIP").ok()?;
        let parse = |s: &str| {
            let s = s.trim();
            let s = s
                .strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s);
            u64::from_str_radix(s, 16).ok()
        };
        match raw.split_once('-') {
            Some((lo, hi)) => Some((parse(lo)?, parse(hi)?)),
            None => {
                let at = parse(&raw)?;
                Some((at, at))
            }
        }
    })
}

/// Append one compiled unit's CLIF to `WIE_JIT_DUMP_IR`, if that knob names a
/// file.
///
/// Best effort by design: a dump that cannot be written must never fail a
/// compile, so every error here is swallowed after being surfaced once through
/// the counter. `opt_level = none` makes the emitter the optimiser, so CLIF is
/// the only place a redundant-mask question can be answered directly.
///
/// `tag` names what was compiled — `block` for the per-block path, `region` for
/// [`region_emit::compile_region`]'s one-function-per-loop shape. It is in the
/// header rather than inferred from the op count because the whole point of a
/// region dump is to be able to tell, at a glance and from the file alone, that
/// `rip=0x…` is now *one* function with a native back edge instead of two chained
/// ones.
pub(in crate::jit) fn dump_ir_if_requested(
    tag: &str,
    start_rip: u64,
    insn_count: usize,
    func: &cranelift_codegen::ir::Function,
) {
    static WRITTEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(path) = crate::jit::config::JitConfig::get().ir_dump_path() else {
        return;
    };
    // A named range bypasses both the stride and the cap: you asked for one
    // block, so sampling it away or dropping it at the cap is never right.
    let unnamed_sample = match ir_dump_rip_filter() {
        Some((lo, hi)) => {
            if start_rip < lo || start_rip > hi {
                return;
            }
            false
        }
        None => true,
    };
    let n = if unnamed_sample {
        let seen = SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !seen.is_multiple_of(ir_dump_stride()) {
            return;
        }
        let n = WRITTEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n >= IR_DUMP_BLOCKS {
            return;
        }
        n
    } else {
        WRITTEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    };
    let header = format!("; {tag} {n} rip={start_rip:#x} insns={insn_count}\n");
    let body = func.display().to_string();
    let mut text = String::with_capacity(header.len() + body.len() + 2);
    text.push_str(&header);
    text.push_str(&body);
    text.push('\n');
    // Append: concurrent compiles write the same file, and each record is a
    // single `write` call, so interleaving cannot corrupt a line.
    let _appended = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes()));
}

/// Append the block's AArch64 listing to the `WIE_JIT_DUMP_IR` file.
///
/// CLIF op counts do not predict machine code, so a lowering change is judged on
/// this listing. Only blocks inside `WIE_JIT_DUMP_IR_RIP` are written.
pub(in crate::jit) fn dump_asm_if_requested(
    start_rip: u64,
    code: Option<&cranelift_codegen::CompiledCode>,
) {
    let Some(path) = crate::jit::config::JitConfig::get().ir_dump_path() else {
        return;
    };
    let wanted = ir_dump_rip_filter().is_some_and(|(lo, hi)| (lo..=hi).contains(&start_rip));
    let Some(asm) = code.filter(|_| wanted).and_then(|c| c.vcode.as_deref()) else {
        return;
    };
    let text = format!("; asm rip={start_rip:#x}\n{asm}\n");
    let _appended = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes()));
}

/// Append one block's host address to `WIE_JIT_MAP`, if that knob names a file.
///
/// Format: `<host_addr> <guest_start> <insns> <tier>`. Sort by `host_addr` and
/// each block owns `[addr, next_addr)` — enough to attribute an `sample(1)`
/// hit to a guest block and therefore to guest code. Best effort like
/// [`dump_ir_if_requested`]: a map that cannot be written must never fail a
/// compile.
pub(in crate::jit) fn dump_map_if_requested(
    host_addr: usize,
    guest_start: u64,
    insns: usize,
    tier: OptTier,
) {
    let Some(path) = crate::jit::config::JitConfig::get().jit_map_path() else {
        return;
    };
    let line = format!("{host_addr:#x} {guest_start:#x} {insns} {tier:?}\n");
    let _appended = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
}
