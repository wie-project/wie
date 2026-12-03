//! Region emission: **one** Cranelift function per loop region.
//!
//! [`compile_region`] consumes the description [`form_loop_region`] produces
//! (blocks in reverse postorder, entry live-ins, exits, back edges) and emits
//! one native function for the whole loop:
//!
//! ```text
//!  entry:                            ; the function entry — never a jump target
//!    trip = region_insn_count        ; loop-carried retired-instruction count
//!    gpr[0..16] = load JitCtx.gpr    ; the ONLY load of the guest file
//!    rflags     = load JitCtx.rflags
//!    pins/refill = hoist …           ; block-invariant for the frame
//!    jump header(gpr, rflags)
//!
//!  header / blk_1 / …:               ; one CLIF block per region block
//!    body via lower_insn             ; guest GPRs are SSA values here
//!    flush_pending -> rflags         ; the carrier is architectural per block
//!    jump blk_j(gpr, rflags)         ; region-internal edge: no JitCtx traffic
//!    brif cond, side_t, side_n       ; the back edge is a native jump
//!
//!  exit_N:                           ; one per distinct exit target
//!    writeback the whole guest file  ; the only re-synchronisation point
//!    emit_chain_or_exit(rip = N)     ; the same edge the block path emits
//!
//!  store_exit:                       ; fault path, and chain-table miss
//!    writeback the whole guest file
//!    insn_acc += trip
//!    return
//! ```
//!
//! The win is structural and it is the whole point of the module: `live_in()` is
//! loaded **once per region entry** and the file is stored **once per region
//! exit**, instead of once per block hop. DOOM Retro's hottest loop is two blocks
//! that hop once per iteration; block 1's load-in/store-back disappears entirely.
//!
//! # The guest register file is stale for the whole region
//!
//! This is the invariant every line below is written against. Inside the region,
//! `JitCtx::gpr` holds whatever it held when the region was entered: nothing in
//! the body may read it, and every read is served from an SSA value. Three
//! consequences, each of which is why a piece of this file looks the way it does:
//!
//! 1. **Every GPR is loaded at entry — all 16, not `live_in()`.** `live_in()` says
//!    which values are *used*; loading the other nine costs nine loads once per
//!    region entry and buys two things a narrower load cannot:
//!    [`ensure_gprs_loaded`](super::analysis::ensure_gprs_loaded) can never fire
//!    mid-region (it only loads a register it has not seen defined — a stale read
//!    with no fault, the failure mode this whole module exists to avoid), and
//!    every slot is a *defined, architectural* value at every exit, which is what
//!    makes the conservative writeback below not merely safe but exactly "the
//!    guest's register file".
//! 2. **Every region block takes the whole file as block parameters** (`[i64;
//!    16]` plus the RFLAGS carrier), threaded the way the self-loop path threads
//!    its header. That is what makes a read at any point in the region a read of
//!    the rounded-up architectural value, on every path, resting on no dataflow
//!    claim beyond "these are block parameters".
//! 3. **XMM needs none of this**, because the SSE lowerers are write-through:
//!    `store_xmm_packed` writes `JitCtx::xmm` on every def, so a mid-region
//!    [`ensure_xmm_loaded`] reads the *current* value. XMM stays on the block
//!    path's contract unchanged, and a region containing SSE is correct without a
//!    new line of code — only slower than it needs to be.
//!
//! # What an exit stores, and why that is sufficient
//!
//! The per-block contract — "all dirty regs written at exit" — does not transfer
//! into a region, and the reason is worth stating precisely because it is the
//! sharp edge here. At a block exit the *successor reloads* whatever it needs, so
//! storing the written registers is enough. At a region exit there is no reload:
//! `JitCtx` is the only copy the next compilation unit (or the interpreter) can
//! see, so **every** slot the region may have changed has to be there.
//!
//! Deciding that tightly means, for each exit point `p` and register `r`, "is
//! `JitCtx[r]` stale at `p`?" — a backward must-analysis (does a write reach `p`)
//! crossed with "is the SSA value at `p` the architectural one" (which needs `r ∈
//! live_in` or a write on *every* path to `p`; otherwise `p` holds an entry
//! placeholder that must not be written back over a correct slot). The first half
//! is available — `region.rs` already runs that dataflow for live-ins — but the
//! second half is a claim about which `JitCtx` slots a *future* compilation unit
//! will read, and getting it wrong corrupts a register silently.
//!
//! So the exit stores the whole file: all 16 GPRs plus the RFLAGS word. That is
//! the conservative live-out, it is trivially sufficient (with (1) above, every
//! value stored is the architectural value of that register at that point), and
//! it is exactly what the self-loop path already chooses (`compile_block`:
//! `live_eff.fill(true)`) for exactly this reason. It costs 17 stores **per
//! region exit**, against 32 loads + 32 stores per *iteration* for the two hops
//! it replaces.
//!
//! The narrower set is the obvious follow-up once a measurement says exit stores
//! matter; it needs a live-out analysis in `region.rs` and the write-back-eligible
//! predicate above — not a guess here.
//!
//! # What is reused, and what is not
//!
//! Instruction lowering is [`lower_insn`], unchanged, and memory is the block
//! path's [`MemEnv`] with the same hoisted pins and refill probe. The exit edge is
//! [`emit_chain_or_exit`] — literally the block path's transfer, so the depth cap,
//! invalidation guard, edge IC, chain-table probe and hop accounting are shared
//! rather than re-derived.
//!
//! [`lower_term`](super::lower_term) is deliberately **not** used, because there
//! is nothing left for it to do here: a region terminator's whole effect is "be
//! somewhere else", and inside a region that is a native `jump` to a CLIF block
//! rather than a guest RIP for the dispatcher. Its three arms are `jmp` (returns a
//! target constant nobody in a region reads), `jcc` (returns a verifier error by
//! design — the work lives in `lower_jcc_chain`, which emits *chain edges*, the
//! one thing a region must not do), and `call`/`call r/m`/`ret` (refused at
//! formation). The condition evaluation itself is shared: [`flag_cond_fs`] /
//! [`flag_cond`], the same pair `lower_jcc_chain` calls.
//!
//! # What is refused rather than worked around
//!
//! Everything formation refuses is refused *before* this module runs
//! ([`RegionRefusal`]): calls, returns, string ops, unguardable addresses,
//! irreducible cycles, over-bound regions. Nothing here re-checks those, because
//! a second, weaker check is the thing that eventually disagrees.
//!
//! Two decisions this module does make for itself:
//!
//! * **A bad region *description* is an error, not a fallback.** If a block's
//!   successor is neither inside the region nor one of its recorded exits, or a
//!   recorded exit belongs to no block edge, formation and emission disagree
//!   about the same loop: that is [`LowerError::verifier`], and the caller
//!   compiles the per-block path instead of emitting a transfer nobody described.
//! * **The caller names the tier, and it names the one the block path would have
//!   picked.** `pipeline/mod.rs` asks `JitShared::decide_tier` for the RIP, whose rule
//!   is "a self-loop earns `speed`", so a region over a *one-block* loop folds a
//!   `speed` block into a `speed` region and a multi-block loop's region compiles
//!   at the base tier. That matters because the `speed` tier has a measurement
//!   behind it (`long_loop` repays it 1.37x) and a `Base` region replacing such a
//!   block would be trading measured code for unmeasured code. This module still
//!   never decides a tier for itself — it does not know which of its blocks is a
//!   loop header and which is a body.
//!
//! # Status
//!
//! Wired: `pipeline::try_compile` forms a region for a hot RIP *before* decoding a
//! single block, behind `WIE_JIT_REGION=1` (default off — see
//! [`JitConfig::region_enabled`] for why). The per-block path remains the fallback
//! for every RIP that is not a loop header and for every refusing region.

use super::super::block::BlockTerm;
use super::super::config::JitConfig;
use super::super::engine::IsaEngine;
use super::super::tier::OptTier;
use super::analysis::ensure_xmm_loaded;
use super::emit::{MemEnv, TripCounter, emit_chain_or_exit, exit_args, writeback_gprs};
use super::err::{LowerError, noted};
use super::flags::{FlagState, decompose_packed, iconst_u64, pack_once};
use super::insn::{
    ALL_ARITH_FLAGS, PendingFlags, dead_flags_enabled, flags_dead_after_table_live,
    flags_live_before, flush_pending_deferred, lower_insn, set_flags_dead_after,
    terminator_flag_reads,
};
use super::mem::{attach_homes, block_homes, hoist_pin_slot, hoist_refill};
use super::region::{
    GuestInsn, LoopRegion, RegionLimits, RegionRefusal, form_loop_region, form_self_loop_region,
};
use super::{
    ChainLookup, CompiledBlock, GUEST_DATA_REGION_USER_ID, JitCtx, OFF_INV_GEN_BAKED,
    OFF_INV_GEN_PTR, OFF_RFLAGS, OFF_RIP, dump_ir_if_requested, dump_map_if_requested, flag_cond,
    flag_cond_fs,
};
use crate::exec::HookWindow;
use crate::mem::GuestMemory;
use ahash::HashMap;
use ahash::HashMapExt;
use cranelift::codegen::ir::{AliasRegionData, BlockArg, UserFuncName};
use cranelift::prelude::*;
use cranelift_codegen::ir::MemFlagsData;
use cranelift_module::Module;
use std::borrow::Cow;

/// Guest GPRs carried as SSA block parameters on every region block and exit
/// block: `gpr[0..16]`, in [`exit_args`]' order, so [`writeback_gprs`] — written
/// for the block path's exit block — serves the region's exits unchanged.
const GPR_PARAMS: usize = 16;

/// Index of PF in [`Carry::fields`] (`[zf, sf, cf, of, pf, af]`). It carries a
/// parity *source* (an I64 whose low byte's parity is PF), not a bit.
const PF_FIELD: usize = 4;

/// The block-parameter arity of a state block: the sixteen GPRs, the
/// architectural RFLAGS word, and — only when [`JitConfig::ssa_flags_enabled`] —
/// the six flag fields.
///
/// # Why the word *and* the fields
///
/// The word is not the flags carrier any more, but it is still needed: when SSA
/// flags are on, `FlagState::pack` takes DF, IF and the reserved bit from a word
/// (`FlagState::old`), and nothing inside a region writes those bits, so one
/// carried word is exact for every pack the region can perform. When SSA flags are
/// off the word *is* the carrier, which is why the six field parameters are
/// conditional rather than unconditional: `WIE_JIT_SSA_FLAGS=0` must produce the
/// same function as before this change.
///
/// # Why the six fields, and not a packed word
///
/// Measured, not argued. The region used to hand its successor a *packed word*:
/// `pack_once` at every region-internal edge, then `decompose` at the target's
/// entry. On a one-block loop that is a pack and a decode **per iteration**, and
/// it was the whole of the region's per-iteration deficit against the block path
/// (171 host instructions against 156 on DOOM's scaled blit `0x1800d8fb0`, with
/// the pack built inline at `0x1559405ec`-`0x155940620`). The block path never
/// pays it because its exit pack happens once per *exit*; the region was paying it
/// once per back edge. Carrying the six fields as parameters removes both halves:
/// nothing inside the region builds a word, and no block decodes one. The fields
/// already exist as SSA values at the end of every body
/// (`flush_pending_deferred` assigns them), so the edge costs no instructions —
/// only parameters.
fn state_param_count(fields: Option<u32>) -> usize {
    GPR_PARAMS
        + 1
        + fields.map_or(0, |mask| {
            FIELD_FLAGS.iter().filter(|&&f| mask & f != 0).count()
        })
}

/// The arithmetic flag each of [`Carry::fields`]' six slots stands for, in the
/// same order (`[zf, sf, cf, of, pf, af]`), as iced's `RflagsBits`.
const FIELD_FLAGS: [u32; 6] = [
    iced_x86::RflagsBits::ZF,
    iced_x86::RflagsBits::SF,
    iced_x86::RflagsBits::CF,
    iced_x86::RflagsBits::OF,
    iced_x86::RflagsBits::PF,
    iced_x86::RflagsBits::AF,
];

/// The region's state, as one edge hands it to the next block.
///
/// `fields` is `[zf, sf, cf, of, pf, af]` — [`FlagState`]'s own field order. Five
/// are bits; `pf` is the *value whose parity it is* ([`PF_FIELD`]), so the parity
/// ladder runs only where PF is read. A block takes only the fields live into it
/// ([`region_flag_liveness`]).
#[derive(Clone, Copy)]
struct Carry {
    gpr: [Value; 16],
    /// The architectural word. With SSA flags this is a DF/IF/reserved carrier
    /// (`FlagState::old`), *not* the six tracked bits; without SSA flags it is the
    /// carrier.
    word: Value,
    fields: Option<[Value; 6]>,
    /// The block's flag state *before* its deferred writer was assigned, kept so
    /// an exit edge can build its word from the recipe **on the exit path**. The
    /// block's own copy of the fields (`fields`) is what the hot path computes,
    /// and only the flags something reads survive: `opt_level = none` has no
    /// dead-code pass, but Cranelift's lowering drops a pure instruction whose
    /// result nobody uses, so a flag nobody reads costs nothing.
    lazy: Option<Lazy>,
}

/// A flag state that has not yet been assigned its last writer's flags.
#[derive(Clone, Copy)]
struct Lazy {
    fs: FlagState,
    pending: PendingFlags,
}

/// The GPR slots an exit's writeback stores: all of them.
///
/// A constant because the exit stores the whole file (module docs). It is also
/// what [`emit_chain_or_exit`]'s hop accounting charges per hop, so the number
/// reported in `chain_store_ops` is the number of stores the emitted code does.
const ALL_GPRS: [bool; 16] = [true; 16];

/// Form a loop region for `rip` under the default bounds.
///
/// The one thing `pipeline/mod.rs` needs before it decides whether to compile a
/// region: `Err` means "compile a single block as usual", and the payload names
/// the rule that refused, so a refusal can be reported rather than guessed at.
///
/// Two formations, in this order:
///
/// 1. [`form_loop_region`] — the SCC fold, which is the *general* answer and must
///    get first refusal. A block whose terminator comes back to itself can still
///    sit on a bigger foldable cycle (`B: jne C; C: jmp B` folds as the two-block
///    region `{B, C}`), and formation's rule that a region must not shrink makes
///    the bigger fold the right one whenever it exists. Trying the one-block form
///    first would silently take `{B}` and leave `C` on the block path.
/// 2. [`form_self_loop_region`] — the rescue, for exactly the shapes the SCC fold
///    *cannot* express. A self-loop nested inside a larger loop has, by
///    construction, a cycle in its component that does not pass through the entry,
///    so the SCC fold refuses `Irreducible`. That is the shape of the two hottest
///    blocks in the corpus: DOOM's scaled blit `0x1800d8fb0` (54.1 % of guest
///    time, refused `Irreducible { at: 0x1800d8fca }`) and `long_loop`'s inner
///    loop `0x140001040` (refused `Irreducible { at: 0x140001075 }`).
///
/// `allow_self_loop` gates a one-block region (`WIE_JIT_REGION_SELF_LOOP`,
/// default **off**) — the *shape*, whichever formation produced it. A one-block
/// self-loop carries a per-iteration tax the shape cannot amortise and **loses on
/// the hot block**: DOOM's blit `0x1800d8fb0` is 171 host instructions per
/// iteration as a region against 156 as a block, at 54.1 % of guest time. It is
/// neutral within noise on `long_loop` (median ~323 armed vs ~330 gated, quiet
/// host); the 4.5x at `4991913` and 6.3x before its probe hoist are superseded
/// builds, not this one. So it is opt-in while multi-block regions — which are
/// neutral to 1.45x *faster* — are not. With the gate closed this function is
/// what it was before the one-block form existed.
///
/// Which refusal gets reported when both fail: the self-loop form's, unless it
/// answered [`RegionRefusal::NoBackEdge`] — "this block does not branch to
/// itself" is a precondition failure and says nothing about the loop, so the SCC
/// fold's answer is what the caller wants. Every other self-loop refusal comes
/// from the *same* checks the SCC form runs ([`check_block`], the same bounds) and
/// names the actual defect: a self-loop with a call inside reports
/// [`RegionRefusal::Call`], where the SCC fold would only get as far as
/// `Irreducible` about the enclosing loop.
pub(super) fn form_region(
    mem: &GuestMemory,
    hooks: Option<&HookWindow>,
    rip: u64,
    allow_self_loop: bool,
) -> Result<LoopRegion, RegionRefusal> {
    let limits = RegionLimits::default();
    let region = match form_loop_region(mem, hooks, rip, &limits) {
        Ok(region) => region,
        Err(scc) => match form_self_loop_region(mem, hooks, rip, &limits) {
            Ok(region) => region,
            // Not a self-loop: the precondition, not a defect, and the SCC fold's
            // answer is the diagnosis of the loop as a whole.
            Err(RegionRefusal::NoBackEdge) => return Err(scc),
            // A self-loop refused for a real reason. It reached checks the SCC
            // fold never got to, so its refusal is the specific one.
            Err(reason) => return Err(reason),
        },
    };
    // The one-block shape is gated on the **shape**, not on which formation
    // produced it — `WIE_JIT_REGION_SELF_LOOP` off (the default) refuses it
    // whichever way it was found.
    //
    // That distinction is not pedantic: the SCC fold already accepts a *pure*
    // self-loop (`block_count == 1 && succ[0].contains(0)`), so gating only the
    // new formation would leave the trap half-open. Measured on a bounded DOOM
    // run with the gate closed but keyed on the formation: 116 of 200 regions
    // were still one-block. A one-block region carries a per-iteration flag
    // round trip (~32 CLIF ops: `decompose_packed` at every block entry,
    // `flush_pending` at every block exit) and the register allocator's spill
    // traffic for the 17-wide `STATE_PARAMS`; a loop whose body *is* one block
    // has nothing to amortise that over, and on the block that matters it loses:
    // DOOM's blit `0x1800d8fb0` is 171 host instructions per iteration as a
    // region against 156 as a block. (`long_loop` is neutral within noise —
    // median ~323 ms armed vs ~330 gated on a quiet host; the 4.5x at `4991913`
    // and 6.3x before that commit's probe hoist are superseded builds.)
    // Multi-block regions are untouched — `chain_hops` is 1.45x *faster*.
    if !allow_self_loop && region.blocks().len() == 1 {
        return Err(RegionRefusal::SelfLoopGatedOff { at: region.entry() });
    }
    Ok(region)
}

/// Where a region block's edge goes.
#[derive(Clone, Copy)]
enum Dest {
    /// Stays inside the region: region-local block index.
    Inside(usize),
    /// Leaves the region: the guest RIP the exit lands on.
    Leave(u64),
}

/// One region block, resolved for emission: its body, its terminator and where
/// its terminator's two slots go.
struct BlockPlan<'r> {
    /// Body instructions, terminator **excluded** — the same split
    /// `emit_body_and_term` makes on the block path.
    body: &'r [GuestInsn],
    term: Option<BlockTerm>,
    /// Slot 0 is a `jmp`'s target, a `jcc`'s taken side, or a terminator-less
    /// block's fallthrough; slot 1 is a `jcc`'s not-taken side.
    dests: [Dest; 2],
}

/// The CLIF blocks one region's edges can reach.
struct Layout {
    /// One block per region block, in `region.blocks()` order.
    state: Vec<Block>,
    /// One block per distinct exit target, in first-seen order.
    exits: Vec<(u64, Block)>,
    /// Back edges as region-local `(from, to)` pairs.
    back_edges: Vec<(usize, usize)>,
    /// Guest VA a stale-generation back-edge bailout re-enters at.
    entry: u64,
    /// Flags live on entry to each region block ([`region_flag_liveness`]).
    live_in: Vec<u32>,
}

impl Layout {
    /// The exit block for `va`, or a verifier error when formation recorded no
    /// such exit (see the module docs: a disagreement is an error, not a guess).
    fn exit_block(&self, va: u64) -> Result<Block, LowerError> {
        self.exits
            .iter()
            .find_map(|&(target, blk)| (target == va).then_some(blk))
            .ok_or_else(|| LowerError::verifier("internal: region edge to an unrecorded exit"))
    }

    /// Whether `(from, to)` is one of the region's back edges.
    fn is_back_edge(&self, from: usize, to: usize) -> bool {
        self.back_edges.contains(&(from, to))
    }
}

/// A fresh CLIF block taking the region's state as block parameters.
///
/// Created for every region block, every exit block and the shared fault/return
/// block, so the region has exactly one convention between its parts.
fn state_block(bcx: &mut FunctionBuilder<'_>, live_in: u32) -> Block {
    let blk = bcx.create_block();
    for _ in 0..GPR_PARAMS + 1 {
        bcx.append_block_param(blk, types::I64);
    }
    if JitConfig::get().ssa_flags_enabled() {
        // The six fields are `FlagState`'s own type: a Cranelift `i1` is an I8
        // holding 0 or 1, and `select_flag` widens it at the pack. Declaring them
        // I64 would be a signature mismatch on every edge that passes one.
        //
        // **PF is the exception**: it travels as the *value whose parity it is*
        // (`FlagState::pf_src`), an I64, not as the parity bit. A block parameter
        // can carry a recipe as long as the recipe is a value, and the ladder
        // (`pf_cond`, ten host instructions) then runs only where PF is read: an
        // exit pack or a `jp`-family condition. On an internal edge nothing reads
        // it, and `opt_level = none` has no pass that would sink the ladder there.
        //
        // **Only the flags live into this block get a parameter.** A flag the
        // block overwrites before anything reads it is not carried at all, so the
        // predecessor never computes it for this edge and the register allocator
        // never holds it.
        for (field, &flag) in FIELD_FLAGS.iter().enumerate() {
            if live_in & flag == 0 {
                continue;
            }
            let ty = if field == PF_FIELD {
                types::I64
            } else {
                types::I8
            };
            bcx.append_block_param(blk, ty);
        }
    }
    blk
}

/// A fresh CLIF block in the **word** convention — `gpr[0..16]` then the
/// architectural RFLAGS word, which is `exit_args`' arity.
///
/// This is the shape `emit.rs` insists on: `emit_chain_or_exit` ends in
/// `jump_exit`, which passes exactly seventeen arguments to the block a region
/// designates as its store-and-return target. So the exit blocks and that shared
/// target keep the block path's convention unchanged, and the six carried flag
/// fields exist only *inside* the region. The pack therefore happens on the edge
/// into an exit block — once per region exit, which is the block path's count.
fn word_block(bcx: &mut FunctionBuilder<'_>) -> Block {
    let blk = bcx.create_block();
    for _ in 0..GPR_PARAMS + 1 {
        bcx.append_block_param(blk, types::I64);
    }
    blk
}

/// The parameters of a [`word_block`]: the file and the architectural word.
fn word_params(bcx: &FunctionBuilder<'_>, blk: Block) -> ([Value; 16], Value) {
    let params = bcx.block_params(blk);
    let mut gpr = [params[0]; GPR_PARAMS];
    gpr.copy_from_slice(&params[..GPR_PARAMS]);
    (gpr, params[GPR_PARAMS])
}

/// The state block parameters of `blk`, as a [`Carry`].
fn state_params(bcx: &mut FunctionBuilder<'_>, blk: Block, live_in: u32) -> Carry {
    let params = bcx.block_params(blk).to_vec();
    let mut gpr = [params[0]; GPR_PARAMS];
    gpr.copy_from_slice(&params[..GPR_PARAMS]);
    let word = params[GPR_PARAMS];
    let fields = if JitConfig::get().ssa_flags_enabled() {
        // A flag that is not live in has no parameter. Its slot holds a constant
        // that no *flag reader* can observe: liveness proved the block overwrites
        // it before any reads it. One observer remains, a fault on an explicit
        // memory operand between block entry and that overwrite, which packs the
        // state into the exception context. It sees a zero where the interpreter
        // sees the earlier writer's value. The block-local dead-flag rule already
        // tolerates the same thing (it leaves a stale value there), and stack,
        // string and `div` instructions, whose faults are pinned to report the
        // architectural flags, are opaque to the scan.
        let (dead_bit, dead_src) = dead_field_placeholders(bcx);
        let mut next = params[GPR_PARAMS + 1..].iter().copied();
        let mut out = [dead_bit; 6];
        for (field, slot) in out.iter_mut().enumerate() {
            if live_in & FIELD_FLAGS[field] != 0 {
                *slot = next.next().unwrap_or(dead_bit);
            } else if field == PF_FIELD {
                *slot = dead_src;
            }
        }
        Some(out)
    } else {
        None
    };
    Carry {
        gpr,
        word,
        fields,
        lazy: None,
    }
}

/// The values standing in for a flag nobody reads: a zero bit, and a zero parity
/// source (even parity, PF = 1). They are never observed.
fn dead_field_placeholders(bcx: &mut FunctionBuilder<'_>) -> (Value, Value) {
    (
        bcx.ins().iconst(types::I8, 0),
        bcx.ins().iconst(types::I64, 0),
    )
}

/// The block arguments that hand `carry` to a state block.
fn carry_args(carry: &Carry, live_in: u32) -> Vec<BlockArg> {
    let mut args = Vec::with_capacity(state_param_count(carry.fields.map(|_| live_in)));
    args.extend(carry.gpr.iter().map(|&v| BlockArg::Value(v)));
    args.push(BlockArg::Value(carry.word));
    if let Some(f) = carry.fields {
        for (field, &v) in f.iter().enumerate() {
            if live_in & FIELD_FLAGS[field] != 0 {
                args.push(BlockArg::Value(v));
            }
        }
    }
    args
}

impl Carry {
    /// The SSA flag state these parameters represent, or `None` when the word is
    /// the only authority (`WIE_JIT_SSA_FLAGS=0`).
    ///
    /// `packed: None` is the point: these fields are *values*, not a memo of a
    /// word, so a pack has to rebuild — which is exactly what every pack in the
    /// region already did for a block whose entry decode narrowed the mask.
    fn state(self) -> Option<FlagState> {
        self.fields.map(|f| FlagState {
            zf: f[0],
            sf: f[1],
            cf: f[2],
            of: f[3],
            // Placeholder: `pf_src` is `Some`, so every reader goes through
            // `pf_value` and never looks at this slot.
            pf: f[PF_FIELD],
            af: f[5],
            pf_src: Some(f[PF_FIELD]),
            old: self.word,
            packed: None,
        })
    }

    /// Turn a body's leaving state into the parameters its edges pass.
    ///
    /// Costs no instructions for the GPRs and none for five of the six flags: the
    /// values already exist. It costs the PF ladder when the last writer deferred
    /// PF (`FlagState::pf_src`), because a deferred parity recipe cannot be a
    /// block parameter — a pack would have paid the same ladder, so this is a move
    /// rather than an addition, and it is why the arithmetic below does not change.
    fn out(
        bcx: &mut FunctionBuilder<'_>,
        gpr: &[Value; 16],
        rflags: Value,
        state: Option<&FlagState>,
        lazy: Option<Lazy>,
    ) -> Self {
        match state {
            None => Self {
                gpr: *gpr,
                word: rflags,
                fields: None,
                lazy: None,
            },
            Some(fs) => Self {
                gpr: *gpr,
                // `old` is the word these fields were last consistent with, so it
                // carries DF, IF, bit 1 and the reserved bits for every pack
                // downstream — and nothing inside a region changes those except
                // `cld`/`std`/`popfq`, which `FlagState::resync` re-seats.
                word: fs.old,
                fields: Some([fs.zf, fs.sf, fs.cf, fs.of, pf_source(bcx, fs), fs.af]),
                lazy,
            },
        }
    }

    /// This carry as seen by a target that reads only the `live_in` flags: every
    /// other field becomes a constant, so a word packed from it (the stale-
    /// generation bailout, which resumes at the loop header) cannot make the hot
    /// path compute a flag the header never reads.
    fn masked(&self, bcx: &mut FunctionBuilder<'_>, live_in: u32) -> Self {
        let Some(mut fields) = self.fields else {
            return *self;
        };
        let (dead_bit, dead_src) = dead_field_placeholders(bcx);
        for (field, slot) in fields.iter_mut().enumerate() {
            if live_in & FIELD_FLAGS[field] == 0 {
                *slot = if field == PF_FIELD {
                    dead_src
                } else {
                    dead_bit
                };
            }
        }
        Self {
            fields: Some(fields),
            lazy: None,
            ..*self
        }
    }
}

/// The parity source that carries `fs`'s PF across an edge.
///
/// A writer that left PF deferred already has one (`pf_src`), so the edge costs
/// nothing. A state whose PF is a materialised bit (a shift, a decode) gets the
/// byte whose parity encodes it, two instructions instead of the ladder.
fn pf_source(bcx: &mut FunctionBuilder<'_>, fs: &FlagState) -> Value {
    match fs.pf_src {
        Some(src) => src,
        None => pf_source_of_bit(bcx, fs.pf),
    }
}

/// A byte whose parity is `pf`: `0` has even parity (PF = 1), `1` has odd (PF = 0).
fn pf_source_of_bit(bcx: &mut FunctionBuilder<'_>, pf: Value) -> Value {
    let wide = bcx.ins().uextend(types::I64, pf);
    let one = iconst_u64(bcx, 1);
    bcx.ins().bxor(wide, one)
}

/// The architectural word for a carry that has to leave the SSA state: an exit
/// writeback, the shared store-and-return block, or the invalidation bailout on a
/// back edge.
///
/// One pack, on a path that runs once per region *exit* — the same count the block
/// path pays.
fn carry_word(bcx: &mut FunctionBuilder<'_>, carry: &Carry) -> Value {
    match carry.state() {
        None => carry.word,
        Some(fs) => {
            let mut cache = None;
            pack_once(bcx, &mut cache, Some(&fs), carry.word)
        }
    }
}

/// The word an **exit edge** leaves with, built on that edge.
///
/// With a [`Lazy`] snapshot the last writer's flags are assigned *here*, from its
/// operands, instead of being the values the block computed before it branched:
/// the hot path then computes only what its own condition and its successors
/// read, and the exit pays for the rest once, when it is actually taken.
fn exit_word(bcx: &mut FunctionBuilder<'_>, carry: &Carry) -> Value {
    let Some(lazy) = carry.lazy else {
        return carry_word(bcx, carry);
    };
    let mut state = Some(lazy.fs);
    let mut pending = lazy.pending;
    let mut word = carry.word;
    flush_pending_deferred(bcx, &mut word, &mut pending, &mut state);
    let mut cache = None;
    pack_once(bcx, &mut cache, state.as_ref(), carry.word)
}

/// Backward flag liveness over a region: the flags each block needs on entry, and
/// the flags still needed when its body ends.
///
/// A flag is **live** at a point when some path from there reads it before an
/// instruction overwrites it. An edge that leaves the region makes all six live,
/// because the exit packs the architectural word and the code beyond is unknown.
/// Every other edge contributes its target's live-in set, back edges included, so
/// the sets are the least fixed point (the lattice is six bits per block and only
/// grows, so it converges in at most `6 * blocks` rounds).
///
/// The per-instruction rule is [`flag_effect`](super::insn::flag_effect), the same
/// predicate the block-local dead-flag table uses.
struct FlagLiveness {
    /// Flags live on entry to each region block.
    live_in: Vec<u32>,
    /// Flags live after each block's *body* — i.e. at its terminator.
    after_body: Vec<u32>,
}

fn region_flag_liveness(region: &LoopRegion, plan: &[BlockPlan<'_>]) -> FlagLiveness {
    let n = plan.len();
    if !dead_flags_enabled() {
        // `WIE_JIT_DEAD_FLAGS=0`: every flag live everywhere, which is the shape
        // before liveness existed.
        return FlagLiveness {
            live_in: vec![ALL_ARITH_FLAGS; n],
            after_body: vec![ALL_ARITH_FLAGS; n],
        };
    }
    // Each block's terminator reads, and its body as plain instructions.
    let term_reads: Vec<u32> = (0..n)
        .map(|i| {
            plan[i]
                .term
                .and_then(|_| region.block_insns(i).last())
                .map_or(0, |g| terminator_flag_reads(&g.insn))
        })
        .collect();
    let mut live_in = vec![0_u32; n];
    let mut after_body = vec![0_u32; n];
    loop {
        let mut changed = false;
        for i in (0..n).rev() {
            let out = plan[i]
                .dests
                .iter()
                .take(dest_count(&plan[i]))
                .fold(0, |acc, d| {
                    acc | match *d {
                        Dest::Inside(j) => live_in[j],
                        Dest::Leave(_) => ALL_ARITH_FLAGS,
                    }
                });
            let after = out | term_reads[i];
            let body: Vec<&iced_x86::Instruction> = plan[i].body.iter().map(|g| &g.insn).collect();
            let before = flags_live_before(&body, after);
            if before != live_in[i] || after != after_body[i] {
                live_in[i] = before;
                after_body[i] = after;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    FlagLiveness {
        live_in,
        after_body,
    }
}

/// How many of a block's two destination slots are real: a `jcc` has two, a `jmp`
/// or a terminator-less block one.
fn dest_count(plan: &BlockPlan<'_>) -> usize {
    match plan.term {
        Some(BlockTerm::Jcc { .. }) => 2,
        _ => 1,
    }
}

/// Resolve each region block's terminator and successors against the region.
///
/// Every edge must be accounted for on both sides: an edge to a VA that is
/// neither a region block nor a recorded exit, and a recorded exit that no edge
/// produces, both mean this emitter and [`form_loop_region`] disagree about the
/// loop. Emitting a transfer from a guess is how a region would jump somewhere
/// the guest never goes, so both are verifier errors and the caller falls back.
fn plan_blocks<'r>(
    region: &'r LoopRegion,
    local: &HashMap<u64, usize>,
) -> Result<Vec<BlockPlan<'r>>, LowerError> {
    let mut plan = Vec::with_capacity(region.blocks().len());
    let mut seen_exits: Vec<(usize, u64)> = Vec::new();
    // The flat instruction array and the per-block slices must agree; if they do
    // not, the byte extents below (and every fault IP) would be attributed to the
    // wrong block.
    debug_assert_eq!(region.insns().len(), region.insn_count());
    for (i, block) in region.blocks().iter().enumerate() {
        let insns = region.block_insns(i);
        let term = block.term();
        // `body_len()` is the description's own statement of where the body ends
        // and the terminator begins — the same split `emit_body_and_term` makes on
        // the block path, so the region and the block lower the same bytes.
        let body_len = block.body_len();
        let body = &insns[..body_len];
        debug_assert_eq!(
            insns.len(),
            block.insn_count(),
            "region block {i} slice disagrees with its declared length"
        );
        let (slots, ndests) = block.successors();
        if ndests == 0 {
            // `ret`: refused at formation, and a region block with no successor
            // contradicts the closure property `region.rs` documents.
            return Err(LowerError::verifier(
                "internal: region block with no successor",
            ));
        }
        let mut dests = [Dest::Leave(0); 2];
        for (slot, &va) in slots[..ndests].iter().enumerate() {
            dests[slot] = match local.get(&va) {
                Some(&j) => Dest::Inside(j),
                None => {
                    seen_exits.push((i, va));
                    Dest::Leave(va)
                }
            };
        }
        plan.push(BlockPlan { body, term, dests });
    }
    for exit in region.exits() {
        if !seen_exits.contains(&(exit.from(), exit.target())) {
            return Err(LowerError::verifier(
                "internal: region exit recorded but no block edge produces it",
            ));
        }
        // The slot -> `taken` convention has to match formation's, or a `jcc`'s
        // two exit blocks would be swapped: slot 0 is a branch target (a `jmp`'s
        // target or a `jcc`'s taken side), slot 1 a fallthrough.
        let block = &region.blocks()[exit.from()];
        let (slots, ndests) = block.successors();
        let slot = (0..ndests).find(|&k| slots[k] == exit.target());
        debug_assert_eq!(
            slot.map(|k| k == 0 && block.term().is_some()),
            Some(exit.is_taken()),
            "region exit {:#x} disagrees with its block's slot order",
            exit.target()
        );
    }
    Ok(plan)
}

/// Emit one region block's body: the per-instruction lowering the block path
/// uses, with the guest file already in SSA.
///
/// Returns the SSA flag state (`None` when `WIE_JIT_SSA_FLAGS=0`), so the
/// terminator reads the flags this body produced instead of re-deriving them from
/// the carrier — the same hand-off `emit_body_and_term` makes to
/// `lower_jcc_chain`.
#[allow(clippy::too_many_arguments)]
fn emit_body(
    bcx: &mut FunctionBuilder<'_>,
    plan: &BlockPlan<'_>,
    ctx_ptr: Value,
    flags: MemFlagsData,
    mem: &mut MemEnv,
    carry: &Carry,
    gpr: &mut [Value; 16],
    rflags: &mut Value,
    live_after: u32,
) -> Result<BodyOut, LowerError> {
    // The flag state a block starts with comes from the edge that entered it —
    // six block parameters, not a word to decode.
    //
    // This is where the region's per-iteration flag round trip used to live. It
    // was an unconditional `decompose_packed` at every block entry, and a
    // narrowed-mask variant of it (the same predicate the block path applies with
    // `analysis::entry_decode_mask`) for as long as the mask was a per-block
    // question: both only ever mattered because the *predecessor* had packed a
    // word the block then had to take apart again. The mask narrowing was measured
    // on `0x1800d8fb0` and refuted — the block ends with a `shr`, and
    // `entry_decode_mask` bails to the full six bits for any writer `defines_all_six`
    // does not admit, so the narrowed decode was byte-identical to the wide one.
    // With the fields carried as parameters neither shape exists: the only
    // decode in a region is the one in the prologue, once per region *entry*.
    //
    // `None` (the `WIE_JIT_SSA_FLAGS=0` arm) means the word is the authority, and
    // `carry.word` is that word.
    let mut flag_state = carry.state();
    let mut pending = PendingFlags::None;
    let mut dirty = [false; 16];
    let mut xmm_vals = [bcx.ins().iconst(types::I64, 0); 32];
    let mut xmm_loaded = [false; 16];

    let dead_after = {
        let insns: Vec<&iced_x86::Instruction> = plan.body.iter().map(|g| &g.insn).collect();
        // `live_after` is what the terminator and the successors still read, so a
        // writer whose flags are all overwritten *or* unread past the body end is
        // dead, not only one a later instruction of this body overwrites.
        flags_dead_after_table_live(&insns, live_after)
    };
    for (index, guest) in plan.body.iter().enumerate() {
        set_flags_dead_after(dead_after.get(index).copied().unwrap_or(false));
        // The fault path (`set_fault(ctx, insn_ip, …)`) is driven by the iced
        // instruction's own IP, so the description's RIP must be the same number or
        // a mid-loop page fault would report a guest IP the guest never ran.
        debug_assert_eq!(
            guest.rip,
            guest.insn.ip(),
            "region instruction RIP disagrees with its decoded IP"
        );
        // XMM only: the SSE lowerers are write-through, so this reads the
        // *current* value (module docs, point 3). There is deliberately no
        // `ensure_gprs_loaded` call — every GPR is a block parameter, so such a
        // call would be dead at best and a stale `JitCtx` read if it ever fired.
        ensure_xmm_loaded(
            bcx,
            ctx_ptr,
            flags,
            &guest.insn,
            &mut xmm_vals,
            &mut xmm_loaded,
        );
        lower_insn(
            bcx,
            &guest.insn,
            gpr,
            &mut dirty,
            rflags,
            &mut pending,
            &mut flag_state,
            mem,
            &mut xmm_vals,
        )
        .map_err(|e| noted(&guest.insn, e))?;
    }
    // Assign any deferred ALU flags to the state — but **do not pack**. The
    // carrier is materialised by the edge that actually needs a word
    // (`emit_term`'s `pack_once`), which is the discipline `emit.rs` adopted in
    // `a2c499f` and the region path had kept the old eager shape of.
    //
    // Why the old shape cost per iteration: `flush_pending` here built the word
    // out of the six flag bits at the end of *every* block body, and then the
    // block's own `jcc` terminator — the usual consumer — read those same six
    // bits from the state, not from the word. So a self-looping region packed a
    // word per iteration that the iteration never read, and the next iteration's
    // entry did the inverse decode. Measured on DOOM's scaled blit
    // (`0x1800d8fb0`): 171 host instructions per iteration as a region against 156
    // as a block, with the pack built inline at `0x1559405ec`-`0x155940620`.
    //
    // Deferring is safe for the same reason it is safe on the block path: every
    // place a word is observable (the exit writeback, the invalidation bailout,
    // the back-edge hand-off) goes through `pack_once`, and the fault edge already
    // carries the *state* (`MemEnv::fault_flags` + `fault_pending`) and packs it
    // in the fault block, where a fault actually lands.
    //
    // The unassigned state is kept (`lazy`) next to the assigned one: the hot
    // path's condition and internal edges use the assigned copy, and read only the
    // flags they need; an exit edge assigns its own copy on the exit path.
    let lazy = flag_state.map(|fs| Lazy { fs, pending });
    flush_pending_deferred(bcx, rflags, &mut pending, &mut flag_state);
    Ok(BodyOut { flag_state, lazy })
}

/// What a region block's body leaves behind.
struct BodyOut {
    /// The state with the last writer's flags assigned.
    flag_state: Option<FlagState>,
    /// The state before they were: the recipe an exit edge builds its word from.
    lazy: Option<Lazy>,
}

/// The condition for a region `jcc`, from the SSA flag state the body left behind
/// — the same two-way choice `lower_jcc_chain` makes between
/// [`flag_cond_fs`] and [`flag_cond`].
fn emit_cond(
    bcx: &mut FunctionBuilder<'_>,
    flag_state: Option<&FlagState>,
    mnemonic: iced_x86::Mnemonic,
    rflags: Value,
) -> Result<Value, LowerError> {
    match flag_state {
        Some(fs) => flag_cond_fs(bcx, fs, mnemonic),
        None => flag_cond(bcx, rflags, mnemonic),
    }
}

/// Leave the region through a back edge: charge the trip, observe cross-thread
/// invalidation, then jump to the header with the state as block arguments.
///
/// The guard mirrors `emit::emit_inv_gen_check` as used by
/// `emit::lower_self_loop_term` (that helper is private to `emit.rs`): a
/// generation mismatch flushes the whole file plus `rip = region entry` and
/// returns to the dispatcher, which purges and re-decodes. Without it a region
/// would be the one place emitted code runs unboundedly without observing an
/// invalidation — a self-loop block already pays this on its back edge, and it
/// costs one atomic load, one compare and a branch per iteration.
#[allow(clippy::too_many_arguments)]
fn emit_back_edge(
    bcx: &mut FunctionBuilder<'_>,
    ctx_ptr: Value,
    flags: MemFlagsData,
    carry: &Carry,
    rflags_ptr: Value,
    trip: &TripCounter,
    inv_guard: bool,
    layout: &Layout,
    header: Block,
    live_in: u32,
) {
    // `live_in` is the header's: formation refuses a back edge to any other block
    // (`Irreducible`), and the bailout below resumes at `layout.entry`, the header.
    // The header reads only `live_in`; the bailout resumes there, so it may
    // pack the rest as constants. That is the same tolerance the block-local
    // dead-flag rule takes (a flag nobody will read before it is overwritten is
    // not materialised), and it is what keeps the hot path from computing flags
    // for a cold block.
    let carry = &carry.masked(bcx, live_in);
    // Charge first, so the bailout path accounts for the iteration it just ran.
    trip.bump(bcx);
    if inv_guard {
        let ptr_slot = bcx.ins().iadd_imm_s(ctx_ptr, i64::from(OFF_INV_GEN_PTR));
        let gen_ptr = bcx.ins().load(types::I64, flags, ptr_slot, 0);
        let cur_gen = bcx.ins().atomic_load(types::I64, flags, gen_ptr);
        let baked_slot = bcx.ins().iadd_imm_s(ctx_ptr, i64::from(OFF_INV_GEN_BAKED));
        let baked = bcx.ins().load(types::I64, flags, baked_slot, 0);
        let stale = bcx.ins().icmp(IntCC::NotEqual, cur_gen, baked);
        let stale_blk = bcx.create_block();
        let cont_blk = bcx.create_block();
        bcx.ins().brif(stale, stale_blk, &[], cont_blk, &[]);

        bcx.switch_to_block(stale_blk);
        bcx.seal_block(stale_blk);
        // The region's SSA state is the only copy: bring it up to date, point the
        // dispatcher at the loop header and leave. This is the one place on a back
        // edge that needs a *word*, so it is the one place that builds one — and
        // it is cold (a generation bump, not an iteration).
        let word = carry_word(bcx, carry);
        writeback_gprs(
            bcx, ctx_ptr, flags, &carry.gpr, &ALL_GPRS, None, word, rflags_ptr, true,
        );
        let rip_ptr = bcx.ins().iadd_imm_s(ctx_ptr, i64::from(OFF_RIP));
        let rip = iconst_u64(bcx, layout.entry);
        bcx.ins().store(flags, rip, rip_ptr, 0);
        trip.flush(bcx, ctx_ptr, flags);
        bcx.ins().return_(&[]);

        bcx.switch_to_block(cont_blk);
        bcx.seal_block(cont_blk);
    }
    bcx.ins().jump(header, &carry_args(carry, live_in));
}

/// Emit one region block's terminator as native control flow.
///
/// An edge that stays inside the region is a `jump` (or a `brif` side) to that
/// block's state block — this is the native back edge when the target is the
/// header. An edge that leaves is a jump to that target's exit block, which is
/// where the guest file is re-synchronised and the chain edge is taken. A back
/// edge additionally passes through a landing block when it is one side of a
/// `jcc`, because the trip charge and the invalidation guard have to run on that
/// side only.
#[allow(clippy::too_many_arguments)]
fn emit_term(
    bcx: &mut FunctionBuilder<'_>,
    plan: &BlockPlan<'_>,
    index: usize,
    layout: &Layout,
    ctx_ptr: Value,
    flags: MemFlagsData,
    carry: &Carry,
    rflags: Value,
    rflags_ptr: Value,
    flag_state: Option<&FlagState>,
    trip: &TripCounter,
    inv_guard: bool,
) -> Result<(), LowerError> {
    /// The CLIF block one edge branches to, and — for a back edge — the landing
    /// block that has to run the charge and guard before reaching `header`.
    struct Edge {
        branch_to: Block,
        work: Option<(Block, Block)>,
        /// The target is an **exit** block, which takes the word convention
        /// (`gpr`, `rflags`) rather than the region's state parameters.
        to_exit: bool,
        /// Flags the target reads: its live-in set for a region block, all six for
        /// an exit.
        live_in: u32,
    }

    /// `defer_exit` routes an edge that leaves the region through its own landing
    /// block. A conditional branch needs it: block arguments are evaluated in the
    /// branching block, so the packed word an exit takes would otherwise be built
    /// on the *not-taken* path too, once per iteration, and `opt_level = none`
    /// has no pass that sinks it.
    fn edge(
        bcx: &mut FunctionBuilder<'_>,
        dest: Dest,
        from: usize,
        layout: &Layout,
        defer_exit: bool,
    ) -> Result<Edge, LowerError> {
        let target = match dest {
            Dest::Inside(j) => layout.state[j],
            Dest::Leave(va) => layout.exit_block(va)?,
        };
        Ok(match dest {
            Dest::Inside(j) if layout.is_back_edge(from, j) => {
                // One landing block per back edge. It is both the `brif` target
                // and the block the charge/guard is emitted into, so no block is
                // created that nothing fills.
                let landing = bcx.create_block();
                Edge {
                    branch_to: landing,
                    work: Some((landing, target)),
                    to_exit: false,
                    live_in: layout.live_in[j],
                }
            }
            Dest::Leave(_) if defer_exit => {
                let landing = bcx.create_block();
                Edge {
                    branch_to: landing,
                    work: Some((landing, target)),
                    to_exit: true,
                    live_in: ALL_ARITH_FLAGS,
                }
            }
            Dest::Leave(_) => Edge {
                branch_to: target,
                work: None,
                to_exit: true,
                live_in: ALL_ARITH_FLAGS,
            },
            Dest::Inside(j) => Edge {
                branch_to: target,
                work: None,
                to_exit: false,
                live_in: layout.live_in[j],
            },
        })
    }

    /// The arguments one edge passes: nothing through a landing block (it reads
    /// the values this block leaves, which dominate it), the six carried fields to
    /// a region block, and a packed word to an exit block — the one place in the
    /// region a word is built, once per exit.
    fn args_for(bcx: &mut FunctionBuilder<'_>, carry: &Carry, e: &Edge) -> Vec<BlockArg> {
        if e.work.is_some() {
            Vec::new()
        } else if e.to_exit {
            exit_args(&carry.gpr, carry_word(bcx, carry)).to_vec()
        } else {
            carry_args(carry, e.live_in)
        }
    }

    // `leave` fills a landing block. For a back edge: charge, guard, then jump to
    // the header. For an exit: build the packed word, then jump to the exit block.
    fn work(
        bcx: &mut FunctionBuilder<'_>,
        to_exit: bool,
        live_in: u32,
        landing: Block,
        header: Block,
        ctx_ptr: Value,
        flags: MemFlagsData,
        carry: &Carry,
        rflags_ptr: Value,
        trip: &TripCounter,
        inv_guard: bool,
        layout: &Layout,
    ) {
        bcx.switch_to_block(landing);
        bcx.seal_block(landing);
        if to_exit {
            // The one place a word is built for an exit, and only on the path
            // that actually leaves.
            let args = exit_args(&carry.gpr, exit_word(bcx, carry));
            bcx.ins().jump(header, &args);
            return;
        }
        emit_back_edge(
            bcx, ctx_ptr, flags, carry, rflags_ptr, trip, inv_guard, layout, header, live_in,
        );
    }

    // **No pack on an internal edge.** The body leaves the six flag fields as SSA
    // values, and the edge passes them as block parameters instead of building a
    // word the target would immediately take apart again.
    //
    // The pack lives where a word is actually observable, and only there: an exit
    // block (`carry_word`, once per region exit), the shared store-and-return
    // block, and the cold invalidation bailout on a back edge. That is the block
    // path's shape and its cost; the region used to pay a pack *per iteration* on
    // top of it, which is what made the scaled blit 171 host instructions per
    // iteration as a region against 156 as a block.
    match plan.term {
        // A terminator-less region block falls through to its single successor.
        None | Some(BlockTerm::Jmp { .. }) => {
            let dest = plan.dests[0];
            let e = edge(bcx, dest, index, layout, false)?;
            match e.work {
                Some((landing, header)) => {
                    // The edge carries no values: the landing block reads the
                    // state from *this* block, which dominates it.
                    bcx.ins().jump(landing, &[]);
                    work(
                        bcx, e.to_exit, e.live_in, landing, header, ctx_ptr, flags, carry,
                        rflags_ptr, trip, inv_guard, layout,
                    );
                }
                None => {
                    let args = args_for(bcx, carry, &e);
                    bcx.ins().jump(e.branch_to, &args);
                }
            }
        }
        Some(BlockTerm::Jcc { mnemonic, .. }) => {
            // The branch reads the *state* (`flag_cond_fs`); no word is built for
            // it, and none is built for either side.
            let cond = emit_cond(bcx, flag_state, mnemonic, rflags)?;
            // Both sides carry the identical state: a `jcc` changes no register.
            let taken = edge(bcx, plan.dests[0], index, layout, true)?;
            let not_taken = edge(bcx, plan.dests[1], index, layout, true)?;
            let t_args = args_for(bcx, carry, &taken);
            let n_args = args_for(bcx, carry, &not_taken);
            let (t_branch, n_branch) = (taken.branch_to, not_taken.branch_to);
            bcx.ins().brif(cond, t_branch, &t_args, n_branch, &n_args);
            for e in [taken, not_taken] {
                if let Some((landing, header)) = e.work {
                    work(
                        bcx, e.to_exit, e.live_in, landing, header, ctx_ptr, flags, carry,
                        rflags_ptr, trip, inv_guard, layout,
                    );
                }
            }
        }
        // All three are refused at formation; reaching one means the description
        // does not match what this emitter can express.
        Some(BlockTerm::Call { target, .. }) => {
            return Err(LowerError::verifier(format!(
                "internal: region contains a call at {target:#x}"
            )));
        }
        Some(BlockTerm::CallDyn { .. }) | Some(BlockTerm::Ret) => {
            return Err(LowerError::verifier(
                "internal: region terminator with no static successor",
            ));
        }
    }
    Ok(())
}

/// Form and compile `rip` as a loop region, or say why not.
///
/// This is the whole of what `pipeline::try_compile` calls, so the two private
/// types this module works in ([`LoopRegion`], [`RegionRefusal`]) never leave
/// `lower`. `None` means "compile a single block exactly as before" — either `rip`
/// is not a loop header, or the region was refused at formation, or an
/// instruction in it was refused at lower time.
///
/// # Locks
///
/// The caller holds the guest-memory **read** guard (`&GuestMemory`) and the
/// engine mutex (`&mut IsaEngine`) for the duration. Taking those two in that
/// order is new, and it is safe for a checkable reason rather than a
/// conventional one: no path in this crate holds a `mem` guard — read or write —
/// across another lock acquisition. Every `write_unpoisoned(&self.shared.mem)`
/// site (`cpu_engine.rs`: `mem_map`, `mem_write`, `virtual_alloc`,
/// `virtual_free`, `virtual_protect`) takes its guard as a statement temporary
/// and drops it before `invalidate_code_range`/`invalidate_tlb`; and
/// `compile_from_kind_shared` drops its read guard before locking `engine` only to
/// satisfy the borrow checker, not an ordering rule. So a thread blocked on the
/// engine mutex holds nothing, and a writer blocked on `mem` holds nothing:
/// neither can close a cycle.
// One argument per thing the caller already holds: the engine, the guest memory
// guard, the hook window, the RIP, the chain lookup, the generation bake, the
// tier and the self-loop gate. Bundling them would be a struct built at the one
// call site, and every one of them is already borrowed there — same shape and the
// same allowance as `emit_term` / `lower_term`.
#[allow(clippy::too_many_arguments)]
pub(in crate::jit) fn try_compile_region(
    eng: &mut IsaEngine,
    mem: &GuestMemory,
    hooks: Option<&HookWindow>,
    rip: u64,
    chain: &dyn ChainLookup,
    inv_gen_baked: u64,
    tier: OptTier,
    allow_self_loop: bool,
) -> Option<CompiledBlock> {
    let region = match form_region(mem, hooks, rip, allow_self_loop) {
        Ok(region) => region,
        Err(why) => {
            note_region_event("not a region", rip, &format_args!("{why:?}"));
            return None;
        }
    };
    match compile_region(eng, &region, chain, inv_gen_baked, tier) {
        Ok(compiled) => {
            // A region is a rare, high-value compile: log every one at info so a
            // run's `RUST_LOG` says which loops got the treatment, and so the
            // absence of this line next to a refusal line explains a slow loop.
            let live = region.live_in();
            tracing::info!(
                start = format_args!("{rip:#x}"),
                block_starts = ?region
                    .blocks()
                    .iter()
                    .map(|b| format!("{:#x}", b.start()))
                    .collect::<Vec<_>>(),
                tier = ?tier,
                blocks = region.blocks().len(),
                insns = region.insn_count(),
                live_in = live.reg_count(),
                live_gprs = ?live.gprs().map(|r| format!("{r:?}")).collect::<Vec<_>>(),
                // XMM is write-through in a region (module docs, point 3), so it
                // is reported separately rather than as part of the entry load.
                xmm_live = ?live.xmms().collect::<Vec<_>>(),
                rflags_live = live.rflags(),
                exits = region.exit_targets().len(),
                back_edges = region.back_edges().len(),
                "jit compiled loop region"
            );
            Some(compiled)
        }
        Err(e) => {
            note_region_event("refused", rip, &format_args!("{e}"));
            None
        }
    }
}

/// Report one region refusal.
///
/// `DEBUG` only: regions are on by default and most hot RIPs are not loop
/// headers, so a refusal is the normal outcome and not worth a user's console.
fn note_region_event(what: &'static str, rip: u64, why: &dyn std::fmt::Display) {
    tracing::debug!(
        start = format_args!("{rip:#x}"),
        reason = %why,
        "jit loop region {what} — falling back to the per-block path"
    );
}

/// Emit one Cranelift function for `region` and finalize it.
///
/// `chain` is the same point lookup [`compile_block`](super::compile_block) takes
/// and must return `FuncId`s from `eng`'s own module (see [`ChainLookup`]). The
/// region's *exit* edges use it exactly as a block terminator does; its internal
/// edges do not (they are `jump`s).
///
/// Returns [`LowerError`] — a refusal, never a partial function — when any
/// instruction in the region cannot be lowered or the region description is
/// internally inconsistent. The caller's fallback is the per-block path, which is
/// always available for the same RIP.
pub(super) fn compile_region(
    eng: &mut IsaEngine,
    region: &LoopRegion,
    chain: &dyn ChainLookup,
    inv_gen_baked: u64,
    tier: OptTier,
) -> Result<CompiledBlock, LowerError> {
    let nblocks = region.blocks().len();
    if nblocks == 0 || region.back_edges().is_empty() {
        // Formation guarantees both — a region is, by definition, a cycle through
        // its entry — and without a back edge there is nothing to make native.
        return Err(LowerError::verifier(
            "internal: region without a back edge is not compilable",
        ));
    }

    let mut local: HashMap<u64, usize> = HashMap::with_capacity(nblocks);
    for (i, block) in region.blocks().iter().enumerate() {
        local.insert(block.start(), i);
    }
    let plan = plan_blocks(region, &local)?;

    // Anonymous: reached only via `FuncId`, never by symbol (see `compile_block`,
    // which skips Cranelift's name table for the same reason).
    let func_id = eng
        .module
        .declare_anonymous_function(&eng.block_sig)
        .map_err(|e| LowerError::verifier(e.to_string()))?;
    // The same defensive reset `compile_block` performs: a refusal part-way leaves
    // the shared `ctx`/`func_ctx` dirty, and Cranelift then panics on the *next*
    // compile of any block. Both resets are idempotent and cheap next to one
    // compile, so they do not depend on how a previous attempt ended.
    eng.module.clear_context(&mut eng.ctx);
    eng.func_ctx = FunctionBuilderContext::new();
    // Read before the builder borrows the function: 0.136 moved the
    // frontend config from the builder to an explicit `finalize` argument.
    let frontend_config = cranelift_module::Module::isa(&eng.module).frontend_config();
    super::flags::reset_mask_cache();
    eng.ctx.func.signature = eng.block_sig.clone();
    eng.ctx.func.name = UserFuncName::user(0, func_id.as_u32());

    {
        let mut bcx = FunctionBuilder::new(&mut eng.ctx.func, &mut eng.func_ctx);
        let entry = bcx.create_block();
        bcx.append_block_params_for_function_params(entry);
        bcx.switch_to_block(entry);
        // Cranelift forbids CFG edges into the function entry block, so the loop
        // header is always a separate block — the same reason `compile_block`'s
        // self-loop path re-enters a dedicated header.
        bcx.seal_block(entry);

        let ctx_ptr = bcx.block_params(entry)[0];
        let trip = TripCounter::declare(
            &mut bcx,
            u32::try_from(region.insn_count()).unwrap_or(u32::MAX),
        );
        let flags = MemFlagsData::trusted();
        let guest_data_region = bcx.func.dfg.alias_regions.insert(AliasRegionData {
            user_id: GUEST_DATA_REGION_USER_ID,
            description: Cow::Borrowed("guest_data"),
        });
        let guest_flags = flags.with_alias_region(Some(guest_data_region));

        // Declare every helper the region body could reach, unconditionally.
        // Unused imports cost nothing (Cranelift materializes only referenced
        // ones), and a region body may contain any instruction the block gate
        // admits — so gating these on a scan of the region would be a second,
        // weaker copy of the admission decision, and the failure mode of getting
        // it wrong is a lowering refusal on the *first* guest run.
        //
        // `string` / `host_span` / UCRT refs stay `None` on purpose: formation
        // refuses string ops and calls, so those imports are unreachable here by
        // construction rather than by omission.
        let load_ref = Some(eng.module.declare_func_in_func(eng.load_id, bcx.func));
        let store_ref = Some(eng.module.declare_func_in_func(eng.store_id, bcx.func));
        let f32_ref = Some(eng.module.declare_func_in_func(eng.f32_id, bcx.func));
        let f64_ref = Some(eng.module.declare_func_in_func(eng.f64_id, bcx.func));
        let sse_int_ref = Some(eng.module.declare_func_in_func(eng.sse_int_id, bcx.func));
        let sse_shift_ref = Some(eng.module.declare_func_in_func(eng.sse_shift_id, bcx.func));
        let sse_pshufb_lo_ref = Some(
            eng.module
                .declare_func_in_func(eng.sse_pshufb_lo_id, bcx.func),
        );
        let sse_pshufb_hi_ref = Some(
            eng.module
                .declare_func_in_func(eng.sse_pshufb_hi_id, bcx.func),
        );
        let sse_fp_unop_ref = Some(
            eng.module
                .declare_func_in_func(eng.sse_fp_unop_id, bcx.func),
        );
        let sse_fp_binop_ref = Some(
            eng.module
                .declare_func_in_func(eng.sse_fp_binop_id, bcx.func),
        );
        let sse_cvt_ref = Some(eng.module.declare_func_in_func(eng.sse_cvt_id, bcx.func));
        let div64_ref = Some(eng.module.declare_func_in_func(eng.div64_id, bcx.func));
        let cas128_ref = Some(eng.module.declare_func_in_func(eng.cas128_id, bcx.func));
        let lookup_ref = eng.module.declare_func_in_func(eng.lookup_id, bcx.func);
        let block_sig_ref = bcx.import_signature(eng.block_sig.clone());

        // Every block is created before any is filled, so an edge can name its
        // target wherever the target sits in the region.
        let liveness = region_flag_liveness(region, &plan);
        let mut layout = Layout {
            state: Vec::with_capacity(nblocks),
            exits: Vec::with_capacity(region.exit_targets().len()),
            back_edges: region.back_edges().to_vec(),
            entry: region.entry(),
            live_in: liveness.live_in.clone(),
        };
        for &live_in in &liveness.live_in {
            layout.state.push(state_block(&mut bcx, live_in));
        }
        // One exit block per *distinct target*: two exits landing on the same
        // guest RIP run the same store-and-chain sequence, so they share a block.
        for &va in &region.exit_targets() {
            let blk = word_block(&mut bcx);
            layout.exits.push((va, blk));
        }
        // The shared store-and-return block: the fault target (`MemEnv::exit`) and
        // the chain-table-miss target of every exit. It does **not** touch `rip` —
        // a fault's helper has already written the faulting guest IP, and a chain
        // miss has already had its target stored.
        let store_exit = word_block(&mut bcx);

        // ---- entry: load the whole guest file, once ------------------------
        let rflags_ptr = bcx.ins().iadd_imm_s(ctx_ptr, i64::from(OFF_RFLAGS));
        let mut entry_gpr = [bcx.ins().iconst(types::I64, 0); 16];
        for (i, value) in entry_gpr.iter_mut().enumerate() {
            let off = i64::try_from(i.saturating_mul(8)).unwrap_or(0);
            let p = bcx.ins().iadd_imm_s(ctx_ptr, off);
            *value = bcx.ins().load(types::I64, flags, p, 0);
        }
        let entry_rflags = bcx.ins().load(types::I64, flags, rflags_ptr, 0);

        // Memory descriptors, hoisted **once per region entry** instead of once
        // per hop — the same hoist `compile_block` performs, for the same reason
        // (they are invariant for the whole `run_compiled`).
        //
        // No super (bare-host-mem) path: that optimisation proves one block-wide
        // stack range on entry, and a region's blocks are entered from each other,
        // so "one block-wide guard" has no well-defined range. Regions use the
        // ordinary refill/pin probes for every operand.
        let (stack_pin, data_pins, refill) = if JitConfig::get().mem_inline_enabled() {
            let stack = Some(hoist_pin_slot(&mut bcx, ctx_ptr, flags, 0));
            let refill = Some(hoist_refill(&mut bcx, ctx_ptr, flags));
            let mut data = Vec::new();
            if JitConfig::get().mem_pin_enabled() {
                const IR_DATA_PIN_SLOTS: usize = 2;
                let end = 1_usize
                    .saturating_add(IR_DATA_PIN_SLOTS)
                    .min(super::PIN_SLOTS);
                for slot in 1..end {
                    data.push(hoist_pin_slot(&mut bcx, ctx_ptr, flags, slot));
                }
            }
            (stack, data, refill)
        } else {
            (None, Vec::new(), None)
        };

        // This is the region's entry block, so homes and sites declared here
        // are loop-invariant and loop-carried respectively.
        let guest: Vec<crate::jit::block::DecodedInsn> = region
            .insns()
            .iter()
            .map(|i| crate::jit::block::DecodedInsn { instr: i.insn })
            .collect();
        let refill = attach_homes(&refill, block_homes(&mut bcx, stack_pin, &guest, true));
        let sites = refill
            .is_some()
            .then(|| super::site_homes::SiteHomes::declare(&mut bcx));

        let mut mem_env = MemEnv {
            sites,
            ctx_ptr,
            load_ref,
            store_ref,
            string_ref: None,
            host_span_ref: None,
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
            exit: store_exit,
            ucrt_refs: [None; 7],
            stack_pin,
            data_pins,
            refill,
            super_stack: None,
            fault_flags: None,
            fault_pending: PendingFlags::None,
        };

        // Guard chaining on the same knob the block path uses: with
        // `WIE_JIT_CHAIN=0` no chain edge exists anywhere, so the region's back
        // edge keeps codegen identical to that arm too.
        let inv_guard = JitConfig::get().chain_enabled();

        let header = layout.state[0];
        // The one decode a region performs: the architectural word into the six
        // carried fields, **once per region entry** rather than once per block
        // entry or per back edge. `decompose_packed` is the full six-bit cone and
        // the right shape here — the entry word is authoritative and nothing has
        // been written yet, so it is also a valid `packed` memo.
        let entry_carry = if JitConfig::get().ssa_flags_enabled() {
            let fs = decompose_packed(&mut bcx, entry_rflags);
            Carry {
                gpr: entry_gpr,
                word: entry_rflags,
                fields: Some([
                    fs.zf,
                    fs.sf,
                    fs.cf,
                    fs.of,
                    pf_source_of_bit(&mut bcx, fs.pf),
                    fs.af,
                ]),
                lazy: None,
            }
        } else {
            Carry {
                gpr: entry_gpr,
                word: entry_rflags,
                fields: None,
                lazy: None,
            }
        };
        bcx.ins()
            .jump(header, &carry_args(&entry_carry, layout.live_in[0]));

        // ---- one CLIF block per region block ------------------------------
        for (index, block_plan) in plan.iter().enumerate() {
            bcx.switch_to_block(layout.state[index]);
            let carry = state_params(&mut bcx, layout.state[index], layout.live_in[index]);
            let mut gpr = carry.gpr;
            let mut rflags = carry.word;
            let BodyOut { flag_state, lazy } = emit_body(
                &mut bcx,
                block_plan,
                ctx_ptr,
                flags,
                &mut mem_env,
                &carry,
                &mut gpr,
                &mut rflags,
                liveness.after_body[index],
            )?;
            // The state this block hands on: `flush_pending_deferred` left the
            // six fields as SSA values, so an internal edge costs parameters and
            // no instructions.
            let out = Carry::out(&mut bcx, &gpr, rflags, flag_state.as_ref(), lazy);
            emit_term(
                &mut bcx,
                block_plan,
                index,
                &layout,
                ctx_ptr,
                flags,
                &out,
                rflags,
                rflags_ptr,
                flag_state.as_ref(),
                &trip,
                inv_guard,
            )?;
        }

        // ---- one exit block per distinct target ---------------------------
        //
        // The whole guest file is written back (module docs), then the exit is the
        // *same* edge a block terminator emits: `emit_chain_or_exit` stores `rip`,
        // runs the invalidation and depth guards, and either calls the compiled
        // successor or returns to the dispatcher.
        let exits = std::mem::take(&mut layout.exits);
        for &(va, blk) in &exits {
            bcx.switch_to_block(blk);
            let (gpr, rflags) = word_params(&bcx, blk);
            let href = chain
                .chain_func(va)
                .map(|fid| eng.module.declare_func_in_func(fid, bcx.func));
            let exit_rip = iconst_u64(&mut bcx, va);
            emit_chain_or_exit(
                &mut bcx,
                ctx_ptr,
                flags,
                &gpr,
                &ALL_GPRS,
                None,
                rflags,
                rflags_ptr,
                true,
                store_exit,
                exit_rip,
                href,
                lookup_ref,
                block_sig_ref,
                inv_guard,
                &trip,
            );
        }
        layout.exits = exits;

        // ---- the shared store-and-return block ----------------------------
        bcx.switch_to_block(store_exit);
        trip.flush(&mut bcx, ctx_ptr, flags);
        bcx.seal_block(store_exit);
        let (exit_gpr, exit_rflags) = word_params(&bcx, store_exit);
        for (i, value) in exit_gpr.iter().enumerate() {
            let off = i64::try_from(i.saturating_mul(8)).unwrap_or(0);
            let p = bcx.ins().iadd_imm_s(ctx_ptr, off);
            bcx.ins().store(flags, *value, p, 0);
        }
        bcx.ins().store(flags, exit_rflags, rflags_ptr, 0);
        bcx.ins().return_(&[]);

        // Sealed last: the back edge is emitted while the header still has a
        // predecessor to come, so no block may be sealed before its last edge
        // exists. `seal_all_blocks` is what `compile_block` ends with too.
        bcx.seal_all_blocks();
        bcx.finalize(frontend_config);
    }

    // The shape, taken while the function still exists: `define_function` +
    // `clear_context` below discard it, and with `opt_level = none` these counts
    // *are* the emitted code's op count (the emitter is the optimiser).
    #[cfg(test)]
    tests::record_emit_shape(eng.ctx.func.dfg.num_blocks(), eng.ctx.func.dfg.num_insts());
    #[cfg(test)]
    tests::record_emit_dump(&format!("{}", eng.ctx.func.display()));
    tracing::debug!(
        start = format_args!("{:#x}", region.entry()),
        clif_blocks = eng.ctx.func.dfg.num_blocks(),
        clif_insts = eng.ctx.func.dfg.num_insts(),
        "jit loop region emitted"
    );

    dump_ir_if_requested("region", region.entry(), region.insn_count(), &eng.ctx.func);

    eng.ctx.set_disasm(
        crate::jit::config::JitConfig::get()
            .ir_dump_path()
            .is_some(),
    );
    eng.module
        .define_function(func_id, &mut eng.ctx)
        .map_err(|e| LowerError::verifier(e.to_string()))?;
    super::dump_asm_if_requested(region.entry(), eng.ctx.compiled_code());
    eng.module.clear_context(&mut eng.ctx);
    eng.module
        .finalize_definitions()
        .map_err(|e| LowerError::verifier(e.to_string()))?;

    let code = eng.module.get_finalized_function(func_id);
    dump_map_if_requested(code as usize, region.entry(), region.insn_count(), tier);
    let func = unsafe { std::mem::transmute::<*const u8, unsafe extern "C" fn(*mut JitCtx)>(code) };

    // The guest byte range this function owns: the union of its blocks' extents.
    // A region is one *function* covering several blocks, so the range must be the
    // widest the compiled code can claim — range-selective invalidation on
    // `mem_write` uses it to choose which translations to drop, and a range that
    // stopped at the entry block would leave a loop compiled against patched bytes.
    let guest_end = region
        .blocks()
        .iter()
        .enumerate()
        .filter_map(|(i, _)| region.block_insns(i).last().map(|last| last.insn.next_ip()))
        .max()
        .unwrap_or(region.entry());

    Ok(CompiledBlock {
        func,
        func_id: Some(func_id),
        tier,
        insn_count: u32::try_from(region.insn_count()).unwrap_or(u32::MAX),
        guest_start: region.entry(),
        guest_end,
        inv_gen: inv_gen_baked,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    //! The emitted shape for **DOOM Retro's real hot loop**.
    //!
    //! `region_tests` pins what formation discovers about `0x140066570` (two
    //! blocks, 36 guest instructions, seven GPR live-ins, two exits, back edge
    //! `(1,0)`). This module pins the other half: that the *emitter* turns exactly
    //! that description into one Cranelift function, with the back edge as a
    //! `jump` and one exit block per recorded exit.
    //!
    //! It is the only place the emitter is driven on a real guest's real bytes
    //! rather than on a fixture — a live DOOM run compiles that loop too late to
    //! observe on every host (the guest exits during start-up here), so this test
    //! is how the claim "the shape the next round consumes" gets checked against
    //! the shape it produces.
    //!
    //! With `WIE_JIT_OPT=none` the emitter *is* the optimiser and nothing
    //! downstream removes a redundant op, which is why the assertions below count
    //! CLIF ops rather than trusting the intent.

    use super::*;
    use crate::RwxPerms;
    use crate::mem::GuestMemory;
    use std::cell::Cell;

    thread_local! {
        /// `(clif blocks, clif insts)` of the last region this *thread* emitted.
        ///
        /// Thread-local rather than a static because the wie-cpu suite runs tests in
        /// parallel and more than one of them emits a region; a plain static would
        /// make this assertion read another test's shape. Test-only: nothing on the
        /// production path needs the count (the `tracing::debug!` line carries it).
        static EMIT_SHAPE: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }

    /// Record the shape of the region just emitted (called from `compile_region`).
    pub(super) fn record_emit_shape(blocks: usize, insts: usize) {
        EMIT_SHAPE.with(|slot| slot.set(Some((blocks, insts))));
    }

    thread_local! {
        /// The CLIF text of the last region this thread emitted.
        ///
        /// Same reason as `EMIT_SHAPE`: per-thread, test-only, and the only way a
        /// test can attribute ops to *blocks* rather than to a function total. A
        /// region's total op count mixes three very different costs — the entry
        /// decode (once per region entry), the loop body (per iteration) and the
        /// exit/bailout packs (per exit) — and a change that moves work between
        /// them can raise the total while making the loop faster. That is exactly
        /// what the flag-carrier change does, so the attribution has to exist.
        static EMIT_DUMP: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }

    pub(super) fn record_emit_dump(text: &str) {
        EMIT_DUMP.with(|slot| slot.borrow_mut().clear());
        EMIT_DUMP.with(|slot| slot.borrow_mut().push_str(text));
    }

    /// Per-block CLIF op counts of the last region emitted, in block order.
    ///
    /// Counts instructions only: Cranelift's display also prints the
    /// `v123 -> v456` block-argument bookkeeping lines, which are not ops and
    /// which inflated the first version of this measurement by 17-28 per block.
    fn last_emit_per_block() -> Vec<(String, usize)> {
        let text = EMIT_DUMP.with(|slot| slot.borrow().clone());
        let mut out: Vec<(String, usize)> = Vec::new();
        for line in text.lines() {
            if line.starts_with("block") {
                let name = line.split('(').next().unwrap_or("?").trim_end_matches(':');
                out.push((name.to_string(), 0));
            } else if line.starts_with("    ")
                && !line.contains(" -> ")
                && let Some(last) = out.last_mut()
            {
                last.1 += 1;
            }
        }
        out
    }

    fn last_emit_shape() -> (usize, usize) {
        EMIT_SHAPE
            .with(std::cell::Cell::get)
            .expect("a region was emitted")
    }

    /// Guest base of the window these fixtures map.
    const BASE: u64 = 0x1_4006_6000;
    /// DOOM Retro's hot inner loop (`dec`/`lea` fixed-point column walk).
    const ENTRY: u64 = 0x1_4006_6570;
    /// Its second block.
    const SECOND: u64 = 0x1_4006_65C4;

    /// The PE bytes at guest VAs, for the one section that covers this window.
    ///
    /// A deliberately minimal reader: section headers only, no relocations, no
    /// imports. `wie-cpu` does not depend on `wie-pe` (one fixture is not worth the
    /// edge), and the full reader in `region_tests` would be a duplicate — this
    /// maps the single section containing `ENTRY` and nothing else.
    fn doom_window() -> Option<GuestMemory> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../real_exes/doomretro/doomretro.exe");
        let file = std::fs::read(&path).ok()?;
        let lfanew = u32::from_le_bytes(file.get(0x3C..0x40)?.try_into().ok()?) as usize;
        let coff = lfanew.checked_add(4)?;
        if file.get(lfanew..coff)? != b"PE\0\0" {
            return None;
        }
        let nsec = u16::from_le_bytes(file.get(coff + 2..coff + 4)?.try_into().ok()?);
        let size_opt = u16::from_le_bytes(file.get(coff + 16..coff + 18)?.try_into().ok()?);
        let opt = coff + 20;
        if u16::from_le_bytes(file.get(opt..opt + 2)?.try_into().ok()?) != 0x20B {
            return None;
        }
        let image_base = u64::from_le_bytes(file.get(opt + 24..opt + 32)?.try_into().ok()?);
        let sh = opt + usize::from(size_opt);

        let mut mem = GuestMemory::new();
        let size = 0x4000_usize;
        mem.map(BASE, size, RwxPerms::ALL)
            .expect("map the PE window");
        let mut bytes = vec![0_u8; size];
        for i in 0..usize::from(nsec) {
            let at = sh + i * 40;
            let vsize = u32::from_le_bytes(file.get(at + 8..at + 12)?.try_into().ok()?);
            let vaddr = u32::from_le_bytes(file.get(at + 12..at + 16)?.try_into().ok()?);
            let raw_size = u32::from_le_bytes(file.get(at + 16..at + 20)?.try_into().ok()?);
            let raw_ptr = u32::from_le_bytes(file.get(at + 20..at + 24)?.try_into().ok()?);
            let sec_start = image_base + u64::from(vaddr);
            let sec_span = u64::from(vsize.max(raw_size));
            let lo = sec_start.max(BASE);
            let hi = (sec_start + sec_span).min(BASE + size as u64);
            let Some(len) = hi.checked_sub(lo).and_then(|n| usize::try_from(n).ok()) else {
                continue;
            };
            if len == 0 {
                continue;
            }
            let in_section = usize::try_from(lo - sec_start).unwrap_or(usize::MAX);
            let file_at = usize::try_from(raw_ptr).ok()?.saturating_add(in_section);
            let dst_at = usize::try_from(lo - BASE).unwrap_or(usize::MAX);
            let (Some(dst), Some(src)) = (bytes.get_mut(dst_at..), file.get(file_at..)) else {
                continue;
            };
            let n = len
                .min(
                    usize::try_from(raw_size)
                        .unwrap_or(0)
                        .saturating_sub(in_section),
                )
                .min(src.len())
                .min(dst.len());
            dst[..n].copy_from_slice(&src[..n]);
        }
        mem.write(BASE, &bytes).expect("write the PE window");
        Some(mem)
    }

    /// DOOM Retro's loop, emitted: one function, two state blocks, two exits, one
    /// native back edge, and a block-parameter file rather than `JitCtx` traffic.
    #[test]
    fn doom_hot_loop_emits_one_function_with_a_native_back_edge() {
        let Some(mem) = doom_window() else {
            eprintln!("skip: real_exes/doomretro/doomretro.exe not present");
            return;
        };
        let region = form_region(&mem, None, ENTRY, true).expect("DOOM's hot loop forms a region");

        // The description this emitter is handed (also pinned by `region_tests`).
        assert_eq!(region.entry(), ENTRY);
        let starts: Vec<u64> = region.blocks().iter().map(|b| b.start()).collect();
        assert_eq!(starts, vec![ENTRY, SECOND], "two blocks, entry first");
        assert_eq!(region.insn_count(), 36, "25 + 11 guest instructions");
        assert_eq!(
            region.live_in().reg_count(),
            7,
            "RBX RBP RSI RDI R11 R14 R15"
        );
        assert_eq!(region.live_in().xmms().count(), 0, "no XMM live-in");
        assert!(
            !region.live_in().rflags(),
            "the `test` defines flags inside"
        );
        assert_eq!(region.back_edges(), &[(1, 0)]);
        assert_eq!(
            region.exit_targets(),
            vec![0x1_4006_65F0, 0x1_4006_65E5],
            "the `je`'s taken side and the `jl`'s fallthrough"
        );

        let mut eng = IsaEngine::new(OptTier::Base.opt_level()).expect("cranelift engine");
        let compiled = compile_region(&mut eng, &region, &|_| None, 0, OptTier::Base)
            .expect("DOOM's loop must be emittable, not merely discoverable");

        assert_eq!(compiled.insn_count, 36);
        assert_eq!(compiled.guest_start, ENTRY);
        assert_eq!(
            compiled.guest_end, 0x1_4006_65E5,
            "the region owns both blocks' bytes — up to the end of the `jl` that is \
             the second block's last instruction, which is past every byte of the \
             entry block — not just the entry block's 0x1_4006_65C4"
        );

        // Shape of the emitted function. Counted from the CLIF rather than
        // asserted from intent, because `opt_level = none` means the emitter is
        // the optimiser: 36 guest instructions stay 36 instructions' worth of
        // lowering, and the structural claims are the block count and the edges.
        let (blocks, insts) = last_emit_shape();
        eprintln!(
            "doom region ({ENTRY:#x}): clif blocks={blocks} clif_insts={insts} \
             guest_insns={} live_in={} exits={} back_edges={}",
            region.insn_count(),
            region.live_in().reg_count(),
            region.exit_targets().len(),
            region.back_edges().len()
        );
        // Attribution, not a total: the two region blocks are the per-iteration
        // path, `block0` is the entry decode (once per region entry) and the exit
        // blocks run once per exit. A flag-carrier change that moves a decode out
        // of the loop and into the entry *raises* `clif_insts` while making the
        // loop cheaper, so the total cannot be the assertion.
        let per_block = last_emit_per_block();
        eprintln!(
            "doom region per-block ops: {:?}  (iteration path = first {} region blocks)",
            per_block,
            region.blocks().len()
        );
        // Structural floor: 1 entry + 2 region blocks + 2 exit blocks + 1 shared
        // store/return block = 6, plus one landing block for the `jl` back edge (it
        // is one side of a `jcc`, so its trip charge and the invalidation guard need
        // a block of their own) = 7. One block per region block and one per exit is
        // the shape; there is no splitting per guest instruction.
        assert!(
            blocks >= 7,
            "a 2-block loop with 2 exits and one native back edge is at least 7 \
             CLIF blocks; got {blocks}"
        );
        // Measured: 69 blocks / 1562 CLIF ops for the 36 guest instructions. The
        // block count is dominated by the *memory probe* CFG (each operand emits a
        // hit/miss stage chain, exactly as on the block path), not by the region
        // structure — which is why the ceilings below are generous and the point of
        // the assertions is regression detection, not a performance claim:
        //
        // * a translation that reintroduced one function per block would have to
        //   duplicate the whole 36-instruction lowering, blowing `insts`;
        // * duplicated exits (one per *exit* rather than one per *distinct target*,
        //   or a copy per leaving block) would show up as 17 more stores each.
        //
        // `opt_level = none` means these are real emitted ops, so a regression here
        // is a code-size and dispatch-cost regression, not just a tidy-up.
        assert!(
            blocks <= 80,
            "measured 69 CLIF blocks for DOOM's loop; {blocks} means the region \
             structure grew"
        );
        assert!(
            insts <= 1800,
            "measured 1562 CLIF ops for 36 guest instructions; {insts} means new \
             per-instruction or per-exit work was added"
        );
    }
}
