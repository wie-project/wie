//! The per-block compile entry point and the chain lookup it lowers against.
//!
//! Split out of `lower.rs` (file-size policy, ADR-002). `compile_block` is the
//! one function `jit::pipeline` and the background worker both call; it builds
//! the CLIF body, emits the terminator and finalizes.

use super::super::block::{BlockTerm, DecodedInsn, analyze_block_stack_pin};
use super::super::config::JitConfig;
use super::super::engine::IsaEngine;
use super::super::fast_api::FastApiKind;
use super::super::tier::OptTier;
use super::analysis::{
    analyze_def_xmm, analyze_live_gprs, analyze_live_xmm, block_has_fp, block_has_mem,
    block_has_string, block_needs_flags, flags_live_in, load_xmm_pair,
};
use super::emit::{
    MemEnv, SuperStack, TripCounter, emit_block_wide_stack_guard, emit_body_and_term,
    term_chain_targets,
};
use super::err::LowerError;
use super::flags;
use super::insn::PendingFlags;
use super::mem::{attach_homes, block_homes, hoist_pin_slot, hoist_refill};
use super::site_homes::SiteHomes;
use super::{
    CompiledBlock, GUEST_DATA_REGION_USER_ID, JitCtx, OFF_RFLAGS, PIN_SLOTS, dump_asm_if_requested,
    dump_ir_if_requested, dump_map_if_requested,
};
use ahash::HashMap;
use ahash::HashMapExt;
use cranelift::codegen::ir::{BlockArg, FuncRef, SigRef, UserFuncName};
use cranelift::prelude::*;
use cranelift_codegen::ir::{AliasRegionData, MemFlagsData};
use cranelift_module::{FuncId, Module};
use iced_x86::Mnemonic;
use std::borrow::Cow;
use std::sync::OnceLock;

/// Process-wide empty chain table, so blocks with no chainable successor avoid
/// building a `HashMap` (RandomState init) on every compile.
fn empty_chain_refs() -> &'static HashMap<u64, FuncRef> {
    static EMPTY: OnceLock<HashMap<u64, FuncRef>> = OnceLock::new();
    EMPTY.get_or_init(HashMap::new)
}

/// A chain lookup used by [`compile_block`]: guest VA → the `FuncId` this
/// run compiled it to, in the module being lowered into.
///
/// This is a **point lookup, not a snapshot**. Lowering asks for at most four
/// specific VAs (the terminator's chain targets, a `call`'s return address and
/// the fallthrough address), so a whole-table map is the wrong shape: it costs
/// O(chain-table) to build and allocates a `HashMap` per block — inside the
/// engine lock, i.e. inside the one region every compiling thread serialises
/// on. The compile path therefore passes a closure over
/// [`JitShared::chain_func_for`](super::shared::JitShared::chain_func_for),
/// and the tier-partition test pins that same lookup, so the invariant is
/// asserted on the path production uses.
pub(in crate::jit) trait ChainLookup {
    /// The `FuncId` for `va`, or `None` when this run has no chainable block
    /// there (never compiled, invalidated since, or a different tier's).
    fn chain_func(&self, va: u64) -> Option<FuncId>;
}

impl<F: Fn(u64) -> Option<FuncId>> ChainLookup for F {
    fn chain_func(&self, va: u64) -> Option<FuncId> {
        self(va)
    }
}

/// Lower one block into `eng`'s module and finalize it.
///
/// `chain` MUST return only `FuncId`s declared by the SAME module `eng`
/// belongs to (see [`IsaEngine`]): every id it returns is handed to
/// `Module::declare_func_in_func`, which indexes this module's own function
/// table. The caller enforces that with a tier-filtered view of
/// `JitShared::chain_ids` — [`ChainLookup`] over
/// [`JitShared::chain_func_for`](super::shared::JitShared::chain_func_for),
/// which is what both the compile path and the code-cache restore path use; a
/// cross-tier successor is instead left to the late-bound chain hop or the
/// dispatcher, which is the supported fallback.
///
/// `tier` is the opt level `eng` was built for; it is recorded in the returned
/// block so the chaining table can tag the `FuncId` with the module it is
/// valid in.
///
/// The wide signature is a load-bearing JIT lowering entry point carrying the whole lowering env.
//
// REGION-COMPILE: landed.
//
// Region compilation attaches *next to* this function, not inside it:
// [`region_emit::compile_region`] takes the description from
// `region::form_loop_region` and emits one CLIF function for the whole region
// (entry block loads the guest file once, each `region.blocks()[i]` becomes a CLIF
// block whose guest GPRs are SSA block parameters, the back edge is a native
// `jump`, and each `region.exits()` entry becomes an exit block that writes the
// file back into `JitCtx`, sets `rip` and takes the ordinary chain edge). Nothing
// in *this* function changed: the per-block path stays the fallback for every
// block that is not a region entry, and it still lowers a region's blocks when a
// region is refused.
//
// The call site is one level up, in `jit::pipeline::try_compile`, right where it
// calls `decode_pure_gpr_block`: it tries [`try_compile_region`] for a hot RIP
// *before* decoding a single block, and falls back to this path on `None`. Behind
// `WIE_JIT_REGION=1` (default off — see `JitConfig::region_enabled`).
#[allow(clippy::too_many_arguments)]
pub(in crate::jit) fn compile_block(
    eng: &mut IsaEngine,
    start_rip: u64,
    insns: &[DecodedInsn],
    end_rip: u64,
    term: Option<BlockTerm>,
    call_fast: Option<FastApiKind>,
    chain: &dyn ChainLookup,
    bytes_len: u32,
    inv_gen_baked: u64,
    tier: OptTier,
) -> Result<CompiledBlock, LowerError> {
    let live = analyze_live_gprs(insns);
    let live_xmm = analyze_live_xmm(insns);
    let def_xmm = analyze_def_xmm(insns);
    // Implicit operands and the RFLAGS requirement both come from the same
    // operation-class table the decoder's admission gate reads
    // ([`opclass`]), so a mnemonic cannot be admitted there and compiled here
    // against an `iconst 0` placeholder for a register it reads implicitly.
    // `analyze_live_gprs` walks that table, and `jit::tests::implicit_operands`
    // pins the result against the interpreter.
    let needs_flags = block_needs_flags(insns, term);
    let has_fast_call = call_fast.is_some();
    let has_mem = block_has_mem(insns)
        || matches!(
            term,
            Some(BlockTerm::Call { .. } | BlockTerm::CallDyn { .. } | BlockTerm::Ret)
        )
        || has_fast_call;
    // A block may only WRITE xmm (pure converts like cvttpd2dq) without ever
    // reading one — defs must count too, or helper refs stay None and the
    // lowering aborts with "cvt helper missing".
    let has_sse = live_xmm.iter().any(|&x| x)
        || def_xmm.iter().any(|&x| x)
        // Scalar converts with a memory source / GPR destination (and the
        // movmsk family) touch no XMM register operand; register scans alone
        // miss them.
        || insns.iter().any(|d| {
            matches!(
                d.instr.mnemonic(),
                Mnemonic::Cvttss2si
                    | Mnemonic::Cvtss2si
                    | Mnemonic::Cvttsd2si
                    | Mnemonic::Cvtsd2si
                    | Mnemonic::Movmskpd
                    | Mnemonic::Movmskps
            )
        });
    let has_string = block_has_string(insns);
    let has_fp = block_has_fp(insns);
    let need_fp_helpers = has_fp && !JitConfig::get().simd_enabled();
    let need_host_span = has_string && JitConfig::get().string_inline_enabled();

    // Self-loop if jcc/jmp targets this block's entry (stay in native code).
    let self_loop = match term {
        Some(BlockTerm::Jmp { target }) if target == start_rip => true,
        Some(BlockTerm::Jcc {
            taken, not_taken, ..
        }) if taken == start_rip || not_taken == start_rip => true,
        _ => false,
    };

    // Cross-thread invalidation guards ride on chained edges (direct href
    // calls, late-bound chain hops, self-loop backedges). With chaining off
    // those edges don't exist — keep `WIE_JIT_CHAIN=0` codegen identical by
    // not emitting the guard sequence at all.
    let inv_guard = JitConfig::get().chain_enabled();

    let body: &[DecodedInsn];
    let term_insn: Option<&DecodedInsn>;
    if term.is_some() {
        let (t, b) = insns
            .split_last()
            .ok_or_else(|| LowerError::verifier("internal: empty block with a terminator"))?;
        body = b;
        term_insn = Some(t);
    } else {
        body = insns;
        term_insn = None;
    }

    // Anonymous declaration: Cranelift's `declare_function` retains the name
    // (two `to_owned()` copies in `ModuleDeclarations::declare_function`), so a
    // reusable buffer cannot help. Anonymous functions skip the name table
    // entirely and still finalize/link by FuncId (blocks are only ever reached
    // via `FuncId`, never by symbol). This saves the `format!("b{id}")` String
    // plus both of Cranelift's copies on every block compile.
    let func_id = eng
        .module
        .declare_anonymous_function(&eng.block_sig)
        .map_err(|e| LowerError::verifier(format!("{e:?}")))?;

    // The shared `ctx.func` / `func_ctx` outlive one compile. The success path
    // finalizes the builder and clears the context at the end, but a lowering
    // that returns `Err` part-way leaves both dirty — and Cranelift then panics
    // on the *next* block compiled on this engine (`ssa.rs: you have declared a
    // non-branch instruction as a predecessor to a block!`, or
    // `frontend.rs: func_ctx.is_empty()`). Refusals are routine on real guests
    // (an operand shape the emitter does not cover, a verifier text); found by
    // driving `real_exes/2048.exe` through a few moves, which refuses one block
    // and then compiles the next. Both resets are idempotent and cheap next to
    // one block compile, and doing them unconditionally means the clean state
    // does not depend on how the previous attempt ended.
    eng.module.clear_context(&mut eng.ctx);
    eng.func_ctx = FunctionBuilderContext::new();
    // Read before the builder borrows the function: 0.136 moved the
    // frontend config from the builder to an explicit `finalize` argument.
    let frontend_config = cranelift_module::Module::isa(&eng.module).frontend_config();
    // Value indices restart at 0 in a fresh function, so the mask memo must not
    // survive the previous block.
    flags::reset_mask_cache();

    eng.ctx.func.signature = eng.block_sig.clone();
    eng.ctx.func.name = UserFuncName::user(0, func_id.as_u32());

    {
        let mut bcx = FunctionBuilder::new(&mut eng.ctx.func, &mut eng.func_ctx);
        let entry = bcx.create_block();
        bcx.append_block_params_for_function_params(entry);
        bcx.switch_to_block(entry);
        // Cranelift forbids CFG edges into the function entry block (remove_constant_phis
        // asserts `edge.block != entry_block`). Self-loops therefore re-enter a dedicated
        // header block, never `entry`.
        bcx.seal_block(entry);

        let ctx_ptr = bcx.block_params(entry)[0];
        // Dynamic retired-instruction accumulator (see `TripCounter`). Seeded
        // with the block's static length; a self-loop bumps it per back edge
        // and the exit block folds it into `JitCtx::insn_acc`.
        let trip = TripCounter::declare(&mut bcx, u32::try_from(insns.len()).unwrap_or(0));
        let flags = MemFlagsData::trusted();
        // Guest data accesses (through pin bias / sticky ptr / super stack /
        // host_span I8X16) go through a distinct alias region so Cranelift's
        // alias analysis can hoist JitCtx sticky/pin metadata loads across them.
        let guest_data_region = bcx.func.dfg.alias_regions.insert(AliasRegionData {
            user_id: GUEST_DATA_REGION_USER_ID,
            description: Cow::Borrowed("guest_data"),
        });
        let guest_flags = flags.with_alias_region(Some(guest_data_region));

        // Exit: gpr[16] + rflags as block params → store and return.
        // XMM is write-through to JitCtx (correct on mid-block mem faults).
        let exit = bcx.create_block();
        for _ in 0..16 {
            bcx.append_block_param(exit, types::I64);
        }
        bcx.append_block_param(exit, types::I64);

        // Host ABI signature for `call_indirect` late-bound chaining.
        let block_sig_ref: SigRef = bcx.import_signature(eng.block_sig.clone());

        let load_ref = if has_mem || has_sse {
            Some(eng.module.declare_func_in_func(eng.load_id, bcx.func))
        } else {
            None
        };
        let store_ref = if has_mem || has_sse {
            Some(eng.module.declare_func_in_func(eng.store_id, bcx.func))
        } else {
            None
        };
        let string_ref = if has_string {
            Some(eng.module.declare_func_in_func(eng.string_id, bcx.func))
        } else {
            None
        };
        let host_span_ref = if need_host_span {
            Some(eng.module.declare_func_in_func(eng.host_span_id, bcx.func))
        } else {
            None
        };
        let f32_ref = if need_fp_helpers {
            Some(eng.module.declare_func_in_func(eng.f32_id, bcx.func))
        } else {
            None
        };
        let f64_ref = if need_fp_helpers {
            Some(eng.module.declare_func_in_func(eng.f64_id, bcx.func))
        } else {
            None
        };
        // Packed-integer / FP / convert helpers: declared whenever the block
        // touches XMM state (unused imports are never materialized by Cranelift).
        let sse_int_ref = if has_sse {
            Some(eng.module.declare_func_in_func(eng.sse_int_id, bcx.func))
        } else {
            None
        };
        let sse_shift_ref = if has_sse {
            Some(eng.module.declare_func_in_func(eng.sse_shift_id, bcx.func))
        } else {
            None
        };
        let sse_pshufb_lo_ref = if has_sse {
            Some(
                eng.module
                    .declare_func_in_func(eng.sse_pshufb_lo_id, bcx.func),
            )
        } else {
            None
        };
        let sse_pshufb_hi_ref = if has_sse {
            Some(
                eng.module
                    .declare_func_in_func(eng.sse_pshufb_hi_id, bcx.func),
            )
        } else {
            None
        };
        let sse_fp_unop_ref = if has_sse {
            Some(
                eng.module
                    .declare_func_in_func(eng.sse_fp_unop_id, bcx.func),
            )
        } else {
            None
        };
        let sse_fp_binop_ref = if has_sse {
            Some(
                eng.module
                    .declare_func_in_func(eng.sse_fp_binop_id, bcx.func),
            )
        } else {
            None
        };
        let sse_cvt_ref = if has_sse {
            Some(eng.module.declare_func_in_func(eng.sse_cvt_id, bcx.func))
        } else {
            None
        };
        // 64-bit DIV/IDIV helper — always available (div writes only GPRs).
        let div64_ref = Some(eng.module.declare_func_in_func(eng.div64_id, bcx.func));
        let cas128_ref = Some(eng.module.declare_func_in_func(eng.cas128_id, bcx.func));
        // Dynamic chain lookup (late-bound successors + ret targets).
        let lookup_ref = eng.module.declare_func_in_func(eng.lookup_id, bcx.func);

        // Declare UCRT imports used by this block.
        let mut ucrt_refs: [Option<FuncRef>; 7] = [None; 7];
        if let Some(kind) = call_fast {
            let id = eng.ucrt.for_kind(kind);
            ucrt_refs[kind as usize] = Some(eng.module.declare_func_in_func(id, bcx.func));
        }
        // Chain successors (already compiled blocks) — direct call when known.
        // Lazy: most blocks have no chainable successor, so skip the HashMap
        // (and its RandomState init) unless a chain target is actually found.
        let mut chain_refs: Option<HashMap<u64, FuncRef>> = None;
        if let Some(t) = term {
            for va in term_chain_targets(t) {
                if va == start_rip {
                    continue; // self-loop uses IR jump
                }
                if let Some(fid) = chain.chain_func(va) {
                    chain_refs
                        .get_or_insert_with(HashMap::new)
                        .insert(va, eng.module.declare_func_in_func(fid, bcx.func));
                }
            }
            // Also pre-declare return_ip for either call form (common after
            // the callee returns).
            let call_return_ip = match t {
                BlockTerm::Call { return_ip, .. } | BlockTerm::CallDyn { return_ip } => {
                    Some(return_ip)
                }
                _ => None,
            };
            if let Some(return_ip) = call_return_ip
                && return_ip != start_rip
                && let Some(fid) = chain.chain_func(return_ip)
            {
                chain_refs
                    .get_or_insert_with(HashMap::new)
                    .insert(return_ip, eng.module.declare_func_in_func(fid, bcx.func));
            }
        }
        // Fallthrough chain.
        if term.is_none()
            && let Some(fid) = chain.chain_func(end_rip)
        {
            chain_refs
                .get_or_insert_with(HashMap::new)
                .insert(end_rip, eng.module.declare_func_in_func(fid, bcx.func));
        }
        // Downstream code only reads the table; keep the no-chain majority free
        // of HashMap construction by pointing at a process-wide empty table.
        let chain_refs: &HashMap<u64, FuncRef> = match &chain_refs {
            Some(m) => m,
            None => empty_chain_refs(),
        };

        // Live GPRs: only load what the block uses — **including self-loops**.
        //
        // A self-loop used to widen this to all 16 (`live_eff.fill(true)`) so the
        // back edge could pass every guest register as an SSA block param. That
        // widened set is what the entry and the exit pay for, and it is dead
        // weight in both places:
        //
        // * the entry loads the register from `JitCtx` and spills it to the
        //   header's home slot for a value the body never reads, and
        // * the shared exit block stored it back to `JitCtx` unchanged.
        //
        // `analyze_live_gprs` is the right set even for a loop-carried value: it
        // marks a register if the block mentions it at all (any operand, any
        // memory base/index, any `opclass::implicit_gprs` row), so every read —
        // including one that consumes the previous iteration's write — is a
        // param. A register that is only *written* needs no incoming value, and
        // `gpr_dirty` already forces its store at every exit (see
        // `gpr_store_predicate`).
        //
        // Measured on the three SDL2 blocks (docs/architecture/prologue-epilogue-census.md):
        // `0x1800d8fb0` reads 5 of 16 GPRs, `0x1800a1c60` 3, `0x1800cef0b` 3, and
        // the 35/16/13 never-read params were 33/39/40 of each block's 54/52/49
        // entry+exit parameter-materialisation instructions.
        let mut live_eff = live;
        if has_fast_call {
            live_eff[0] = true; // RAX result
            live_eff[1] = true; // RCX
            live_eff[2] = true; // RDX
            live_eff[8] = true; // R8
            live_eff[9] = true; // R9
        }

        let mut gpr_vals = [bcx.ins().iconst(types::I64, 0); 16];
        let mut gpr_loaded = [false; 16];
        // Dirty = written this block; only dirty+loaded regs are flushed to JitCtx
        // on chain/exit (reg-mapping: avoid storing read-only live-ins).
        let mut gpr_dirty = [false; 16];
        let rflags_ptr = bcx.ins().iadd_imm_s(ctx_ptr, i64::from(OFF_RFLAGS));
        // Carry flags across self-loop iterations via a block param when the
        // body can *read* them before it writes them. `needs_flags` answers "does
        // this block touch flags at all", which a body whose first flag
        // instruction is a writer (the normal shape: `sub` near the top, its
        // `jcc` at the bottom) answers `true` for while the incoming word is
        // dead. Carrying it anyway is a packed-word rebuild per iteration (14
        // host instructions, measured) for a value nothing reads.
        let flags_in = flags_live_in(insns);
        let pass_flags = needs_flags && (flags_in || !self_loop);

        // Hoist pin descriptors on the **entry** block (once per run_compiled).
        // Slot 0 = stack. Slots 1.. = size-ranked data (heap + VirtualAlloc).
        // Data-pin IR is opt-in via `WIE_JIT_MEM=pin` (see hoist below). The
        // default, sticky, keeps stack + refill only; helpers still
        // `pin_resolve` all 8 slots (VA/heaps) so walks collapse — without the
        // IR cascade tax that measured 22–25 % on `7za h`/`x` (see
        // `JitMemMode`). Set `WIE_JIT_MEM=pin` to probe top-2 data pins too.
        // Gate on `has_mem`: a block with no memory operand and no call/ret has
        // nothing to translate, and `opt_level = none` means nothing downstream
        // removes the pin/generation loads this would emit at its entry.
        let (stack_pin, mut data_pins, refill) = if has_mem && JitConfig::get().mem_inline_enabled()
        {
            let stack = Some(hoist_pin_slot(&mut bcx, ctx_ptr, flags, 0));
            // Inline refill table: the memory fast path for every operand below.
            let refill = Some(hoist_refill(&mut bcx, ctx_ptr, flags));
            // Default sticky: no data-pin IR (helpers cover VA via pin_resolve).
            // `WIE_JIT_MEM=pin`: top-2 size-ranked data pins after refill.
            let mut data = Vec::new();
            if JitConfig::get().mem_pin_enabled() {
                const IR_DATA_PIN_SLOTS: usize = 2;
                let end = 1_usize.saturating_add(IR_DATA_PIN_SLOTS).min(PIN_SLOTS);
                data.reserve(IR_DATA_PIN_SLOTS);
                for slot in 1..end {
                    data.push(hoist_pin_slot(&mut bcx, ctx_ptr, flags, slot));
                }
            }
            (stack, data, refill)
        } else {
            (None, Vec::new(), None)
        };

        // Pre-compile scan: displacement range for block-wide stack pin guard.
        let stack_plan = if JitConfig::get().mem_inline_enabled() {
            analyze_block_stack_pin(body, term_insn)
        } else {
            None
        };
        // Base register must be live for the guard even if not otherwise used.
        if let Some(p) = stack_plan {
            live_eff[p.base_idx] = true;
        }

        // Entry: load GPRs / flags once (shared by super and normal paths).
        let mut entry_gpr = [bcx.ins().iconst(types::I64, 0); 16];
        let mut entry_loaded = [false; 16];
        for i in 0..16 {
            if live_eff[i] {
                let off = i64::try_from(i.saturating_mul(8)).unwrap_or(0);
                let p = bcx.ins().iadd_imm_s(ctx_ptr, off);
                entry_gpr[i] = bcx.ins().load(types::I64, flags, p, 0);
                entry_loaded[i] = true;
            }
        }
        // Loaded whenever the block uses flags at all, not only when the word is
        // loop-carried. `FlagState` keeps the bits it does not track (DF, IF,
        // reserved) from this value, so an exit edge that packs has to start
        // from the real word even when no loop parameter carries one. The load
        // sits in the entry block, ahead of the loop header, so it is one load
        // per entry rather than one per iteration.
        let entry_rflags = if needs_flags {
            bcx.ins().load(types::I64, flags, rflags_ptr, 0)
        } else {
            bcx.ins().iconst(types::I64, 0)
        };

        // Dual path when the block is stack-pin-shaped: super (bare host mem) vs
        // normal (sticky/pin probes). One block-wide guard on entry.
        // Super path applies to self-loops only; `WIE_JIT_SUPER=0` turns it off.
        let dual_super = stack_plan.is_some()
            && stack_pin.is_some()
            && !has_string
            && call_fast.is_none()
            && JitConfig::get().super_enabled(self_loop);

        // Only self-loop blocks create a header needing a later seal; keep the
        // Vec lazy so the common case allocates nothing.
        let mut headers_to_seal: Option<Vec<Block>> = None;
        // Tracks gpr_loaded for the exit store mask (union of paths; full when dual).
        let mut exit_gpr_loaded = entry_loaded;

        if dual_super && let (Some(plan), Some(spin)) = (stack_plan, stack_pin) {
            let base = entry_gpr[plan.base_idx];
            let guard = emit_block_wide_stack_guard(&mut bcx, &spin, base, &plan);
            let bias = bcx.ins().isub(spin.host_base, spin.guest_base);

            let super_blk = bcx.create_block();
            let normal_blk = bcx.create_block();
            bcx.ins().brif(guard, super_blk, &[], normal_blk, &[]);

            for (is_super, start_blk) in [(true, super_blk), (false, normal_blk)] {
                bcx.switch_to_block(start_blk);
                bcx.seal_block(start_blk);

                // In `start_blk` (entered once), never in `loop_header` — the back
                // edge targets that one. Empty on the super path.
                let homes = if is_super {
                    Vec::new()
                } else {
                    block_homes(&mut bcx, stack_pin, insns, self_loop)
                };
                let refill = attach_homes(&refill, homes);
                let sites = (self_loop && !is_super && refill.is_some())
                    .then(|| SiteHomes::declare(&mut bcx));

                let mut path_gpr = entry_gpr;
                let mut path_loaded = entry_loaded;
                let mut path_dirty = [false; 16];
                let mut path_rflags = entry_rflags;

                let loop_header = if self_loop {
                    let h = bcx.create_block();
                    for &is_live in live_eff.iter().take(16) {
                        if is_live {
                            bcx.append_block_param(h, types::I64);
                        }
                    }
                    if pass_flags {
                        bcx.append_block_param(h, types::I64);
                    }
                    let mut args: Vec<BlockArg> = Vec::with_capacity(17);
                    for i in 0..16 {
                        if live_eff[i] {
                            args.push(BlockArg::Value(path_gpr[i]));
                        }
                    }
                    if pass_flags {
                        args.push(BlockArg::Value(path_rflags));
                    }
                    bcx.ins().jump(h, &args);
                    bcx.switch_to_block(h);
                    let params = bcx.block_params(h);
                    let mut pi = 0_usize;
                    for i in 0..16 {
                        if live_eff[i] {
                            path_gpr[i] = params[pi];
                            path_loaded[i] = true;
                            pi = pi.saturating_add(1);
                        }
                    }
                    if pass_flags {
                        path_rflags = params[params.len() - 1];
                    }
                    headers_to_seal.get_or_insert_with(Vec::new).push(h);
                    h
                } else {
                    start_blk
                };

                let mut xmm_vals = [bcx.ins().iconst(types::I64, 0); 32];
                let mut xmm_loaded = [false; 16];
                for (i, &is_live) in live_xmm.iter().enumerate() {
                    if is_live {
                        load_xmm_pair(&mut bcx, ctx_ptr, flags, i, &mut xmm_vals, &mut xmm_loaded);
                    }
                }

                let mut mem_env = MemEnv {
                    sites,
                    ctx_ptr,
                    load_ref,
                    store_ref,
                    string_ref,
                    host_span_ref,
                    f32_ref,
                    f64_ref,
                    sse_int_ref,
                    sse_shift_ref,
                    sse_pshufb_lo_ref,
                    sse_pshufb_hi_ref,
                    sse_fp_unop_ref,
                    sse_fp_binop_ref,
                    sse_cvt_ref,
                    div64_ref,
                    cas128_ref,
                    flags,
                    guest_flags,
                    exit,
                    ucrt_refs,
                    // Super path: no per-access probes. Normal: hoisted pins.
                    // `take` moves the 0–2 pin values instead of cloning them;
                    // the loop iterates super first, so this is the last use.
                    stack_pin: if is_super { None } else { Some(spin) },
                    data_pins: if is_super {
                        Vec::new()
                    } else {
                        std::mem::take(&mut data_pins)
                    },
                    // The super path never probes: it is one entry guard plus
                    // bare host memops, so an inline probe would be dead IR.
                    refill: if is_super { None } else { refill },
                    super_stack: if is_super {
                        Some(SuperStack { bias })
                    } else {
                        None
                    },
                    // Set per instruction by `lower_insn`; nothing to carry in.
                    fault_flags: None,
                    fault_pending: PendingFlags::None,
                };

                emit_body_and_term(
                    &mut bcx,
                    body,
                    term,
                    term_insn,
                    call_fast,
                    start_rip,
                    end_rip,
                    self_loop,
                    loop_header,
                    &live_eff,
                    pass_flags,
                    needs_flags,
                    ctx_ptr,
                    flags,
                    rflags_ptr,
                    exit,
                    chain_refs,
                    lookup_ref,
                    block_sig_ref,
                    inv_guard,
                    &mut path_gpr,
                    &mut path_loaded,
                    &mut path_dirty,
                    &mut path_rflags,
                    &mut xmm_vals,
                    &mut xmm_loaded,
                    &mut mem_env,
                    trip,
                )?;
                for i in 0..16 {
                    exit_gpr_loaded[i] |= path_loaded[i];
                }
            }
        } else {
            // Single path (no block-wide super, or ineligible shape). The homes go
            // in this **entry** block, before the jump below — `loop_header` is what
            // the back edge targets, so a span built there would be per-iteration.
            let refill = attach_homes(&refill, block_homes(&mut bcx, stack_pin, insns, self_loop));
            let sites = (self_loop && refill.is_some()).then(|| SiteHomes::declare(&mut bcx));
            let loop_header = if self_loop {
                let h = bcx.create_block();
                for &is_live in live_eff.iter().take(16) {
                    if is_live {
                        bcx.append_block_param(h, types::I64);
                    }
                }
                if pass_flags {
                    bcx.append_block_param(h, types::I64);
                }
                let mut entry_args: Vec<BlockArg> = Vec::with_capacity(17);
                for i in 0..16 {
                    if live_eff[i] {
                        entry_args.push(BlockArg::Value(entry_gpr[i]));
                        gpr_vals[i] = entry_gpr[i];
                        gpr_loaded[i] = true;
                    }
                }
                if pass_flags {
                    entry_args.push(BlockArg::Value(entry_rflags));
                }
                bcx.ins().jump(h, &entry_args);
                bcx.switch_to_block(h);
                let params = bcx.block_params(h);
                let mut pi = 0_usize;
                for i in 0..16 {
                    if live_eff[i] {
                        gpr_vals[i] = params[pi];
                        gpr_loaded[i] = true;
                        pi = pi.saturating_add(1);
                    }
                }
                headers_to_seal.get_or_insert_with(Vec::new).push(h);
                h
            } else {
                for i in 0..16 {
                    if entry_loaded[i] {
                        gpr_vals[i] = entry_gpr[i];
                        gpr_loaded[i] = true;
                    }
                }
                entry
            };

            let mut xmm_vals = [bcx.ins().iconst(types::I64, 0); 32];
            let mut xmm_loaded = [false; 16];
            for (i, &is_live) in live_xmm.iter().enumerate() {
                if is_live {
                    load_xmm_pair(&mut bcx, ctx_ptr, flags, i, &mut xmm_vals, &mut xmm_loaded);
                }
            }

            let mut rflags_val = if self_loop && pass_flags {
                let params = bcx.block_params(loop_header);
                params[params.len() - 1]
            } else if needs_flags {
                entry_rflags
            } else {
                bcx.ins().iconst(types::I64, 0)
            };

            let mut mem_env = MemEnv {
                sites,
                ctx_ptr,
                load_ref,
                store_ref,
                string_ref,
                host_span_ref,
                f32_ref,
                f64_ref,
                sse_int_ref,
                sse_shift_ref,
                sse_pshufb_lo_ref,
                sse_pshufb_hi_ref,
                sse_fp_unop_ref,
                sse_fp_binop_ref,
                sse_cvt_ref,
                div64_ref,
                cas128_ref,
                flags,
                guest_flags,
                exit,
                ucrt_refs,
                stack_pin,
                data_pins,
                refill,
                super_stack: None,
                fault_flags: None,
                fault_pending: PendingFlags::None,
            };

            emit_body_and_term(
                &mut bcx,
                body,
                term,
                term_insn,
                call_fast,
                start_rip,
                end_rip,
                self_loop,
                loop_header,
                &live_eff,
                pass_flags,
                needs_flags,
                ctx_ptr,
                flags,
                rflags_ptr,
                exit,
                chain_refs,
                lookup_ref,
                block_sig_ref,
                inv_guard,
                &mut gpr_vals,
                &mut gpr_loaded,
                &mut gpr_dirty,
                &mut rflags_val,
                &mut xmm_vals,
                &mut xmm_loaded,
                &mut mem_env,
                trip,
            )?;
            exit_gpr_loaded = gpr_loaded;
        }

        bcx.switch_to_block(exit);
        // Dynamic instruction count for this block (and every block chained
        // behind it, which fold into the same `JitCtx` slot). Must be folded
        // before sealing `exit` so the SSA builder can add the join parameter.
        trip.flush(&mut bcx, ctx_ptr, flags);
        bcx.seal_block(exit);
        let (exit_gpr, exit_rflags) = {
            let exit_params = bcx.block_params(exit);
            let mut g = [exit_params[0]; 16];
            g.copy_from_slice(&exit_params[..16]);
            (g, exit_params[16])
        };
        for i in 0..16 {
            // Fault/exit path: store only GPRs that were actually loaded/defined.
            //
            // `exit_gpr_loaded` is a superset of "defined": a register the body
            // writes is named by the instruction that writes it, so
            // `analyze_live_gprs` marks it live, so the entry loaded it. That is
            // the invariant that makes the loaded mask sufficient here — every
            // writer is also a mention. It is *not* true that every loaded
            // register is written, which is why the mask is the loaded one and
            // not a dirty one.
            //
            // A self-loop is no exception (it used to be `|| self_loop`): its
            // header carries only the live-in params, so the remaining slots are
            // SSA `iconst 0` and storing them would zero live guest registers —
            // the 7za failure this comment used to describe for `dual_super`
            // (`i` → null base → VA 0x1000). Both arms are the same guard now.
            if exit_gpr_loaded[i] {
                let off = i64::try_from(i.saturating_mul(8)).unwrap_or(0);
                let p = bcx.ins().iadd_imm_s(ctx_ptr, off);
                bcx.ins().store(flags, exit_gpr[i], p, 0);
            }
        }
        if needs_flags || self_loop {
            bcx.ins().store(flags, exit_rflags, rflags_ptr, 0);
        }
        bcx.ins().return_(&[]);
        if let Some(headers) = headers_to_seal {
            for h in headers {
                bcx.seal_block(h);
            }
        }
        bcx.seal_all_blocks();
        bcx.finalize(frontend_config);
    }

    dump_ir_if_requested("block", start_rip, insns.len(), &eng.ctx.func);
    eng.ctx
        .set_disasm(JitConfig::get().ir_dump_path().is_some());

    eng.module
        .define_function(func_id, &mut eng.ctx)
        .map_err(|e| LowerError::verifier(e.to_string()))?;
    dump_asm_if_requested(start_rip, eng.ctx.compiled_code());
    eng.module.clear_context(&mut eng.ctx);
    eng.module
        .finalize_definitions()
        .map_err(|e| LowerError::verifier(e.to_string()))?;

    let code = eng.module.get_finalized_function(func_id);
    dump_map_if_requested(code as usize, start_rip, insns.len(), tier);
    let func = unsafe { std::mem::transmute::<*const u8, unsafe extern "C" fn(*mut JitCtx)>(code) };

    let guest_end = start_rip.saturating_add(u64::from(bytes_len));
    Ok(CompiledBlock {
        func,
        func_id: Some(func_id),
        tier,
        insn_count: u32::try_from(insns.len()).unwrap_or(0),
        guest_start: start_rip,
        guest_end,
        inv_gen: inv_gen_baked,
    })
}
