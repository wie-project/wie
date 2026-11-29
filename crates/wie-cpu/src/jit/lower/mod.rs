//! Lower pure-GPR (+ simple mem / jcc) blocks to Cranelift IR and finalize host code.
//!
//! The TLB/pin/sticky constants, `JitCtx` layout, and the per-block compile
//! entry point (`compile_block`) live here.

use self::err::LowerError;
use super::block::{BlockTerm, DecodedInsn, analyze_block_stack_pin};
use super::config::JitConfig;
use super::engine::IsaEngine;
use super::fast_api::{FastApiKind, LargeFreeList};
use super::gen_tlb::GenTlb;
use super::tier::OptTier;
use crate::mem::GuestMemory;
use crate::regs::Rflags;
use ahash::HashMap;
use ahash::HashMapExt;
use cranelift::codegen::ir::{BlockArg, FuncRef, SigRef, UserFuncName};
use cranelift::prelude::*;
use cranelift_codegen::ir::{AliasRegionData, MemFlagsData};
use cranelift_module::{FuncId, Module};
use iced_x86::{Instruction, Mnemonic, OpKind};
use std::borrow::Cow;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;

/// User-id for the "guest_data" alias region we install on every compiled function.
///
/// Stable so `AliasRegionSet::insert` deduplicates within a function; per-function
/// scope is enough because we do not enable Cranelift inlining.
pub(super) const GUEST_DATA_REGION_USER_ID: u32 = 1;

/// Set-associative TLB: number of sets (power of two). `SETS × WAYS` total entries.
pub(super) const TLB_SETS: usize = 16;
/// Ways per set (4-way; Neon tag compare loads two `I64X2` / `vld1q_u64`).
pub(super) const TLB_WAYS_PER_SET: usize = 4;
/// Empty TLB slot marker (`page_key == TLB_EMPTY`).
pub(super) const TLB_EMPTY: u64 = u64::MAX;

/// TLB / sticky software permission: bit0 = read, bit1 = write.
pub(super) const TLB_PROT_R: u64 = 1;
pub(super) const TLB_PROT_W: u64 = 2;

/// Stored TLB value: host page base + software R/W prot bits.
///
/// Bundled so [`GenTlb`] stays value-agnostic; `prot` mirrors the old
/// per-way `TlbBucketAux::prot`, and `host == null` marks a cold way. Not
/// touched by emitted IR — the multi-way TLB is host-helper-side only.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct TlbValue {
    pub(super) host: *mut u8,
    pub(super) prot: u8,
}

/// Chain-table slot: guest VA → host fn ptr (0 = empty). AoS pair so that
/// linear probing loads both fields in one cache-line miss.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct ChainSlot {
    pub va: u64,
    pub fn_ptr: u64,
}

impl ChainSlot {
    #[inline]
    pub(super) const fn empty() -> Self {
        Self { va: 0, fn_ptr: 0 }
    }
}

/// One **direct-mapped** refill slot: the inline mem probe's whole fast path.
///
/// Replaces the emitted two-way sticky cascade ([`STICKY_WAYS`]), which hit
/// 0.016 % of accesses on DOOM Retro: a guest whose working set is wider than
/// two pages replaced both ways on every access, so the cascade paid ~20 CLIF
/// ops to fail and then called a helper. One slot per scattered page key has no
/// replacement policy to thrash — a conflict costs one access, not the table.
///
/// # Why the tag folds the generation
///
/// `tag == page_key ^ mem_gen` is one `icmp` that answers **both** "is this the
/// page the guest means" *and* "is it still the mapping this frame resolved".
/// When the two generations agree the xor cancels and the compare *is* the key
/// check; when they disagree the slot is rejected without a second load, which
/// is what makes `VirtualProtect` / `VirtualFree` / a remap invalidate the
/// inline path. Keeping the generation in the tag is also the only thing that
/// catches a bump the dispatcher has not seen yet — a protect issued by a host
/// helper inside a chained frame (the frame's `mem_gen` is only re-stamped on
/// the next dispatcher entry).
///
/// # Layout
///
/// ABI: emitted code bakes [`REFILL_STRIDE`] and the three field offsets as
/// immediates, so reordering fields here is a code-cache-invalidating layout
/// change (bump `JitConfig::FRAME_LAYOUT_VERSION`). The stride is padded to a
/// power of two on purpose — see [`REFILL_STRIDE`].
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct RefillSlot {
    /// `page_key ^ generation` at install (see the type doc).
    pub tag: u64,
    /// Host base of the page (page-aligned; `base + (addr & 0xFFF)` is the host
    /// address of the guest byte).
    pub base: *mut u8,
    /// Software R/W bits (`TLB_PROT_R` / `TLB_PROT_W`), masked with the access
    /// mode by the emitted probe.
    pub prot: u64,
    /// Padding to [`REFILL_STRIDE`] so the emitted index arithmetic is a shift
    /// and a mask instead of a multiply.
    _pad: u64,
}

impl RefillSlot {
    /// A slot that can never be honoured: tag `TLB_EMPTY` (a page key that
    /// cannot exist, since `TLB_EMPTY ^ mem_gen` would need every high page-key
    /// bit of the guest VA set), null host base, no permissions.
    pub(super) const EMPTY: Self = Self {
        tag: TLB_EMPTY,
        base: std::ptr::null_mut(),
        prot: 0,
        _pad: 0,
    };

    /// A resolved page: `tag` folds the page key with the generation the page
    /// entry was resolved under.
    pub(super) const fn new(tag: u64, base: *mut u8, prot: u64) -> Self {
        Self {
            tag,
            base,
            prot,
            _pad: 0,
        }
    }

    /// Host mirror of the emitted validity test (`tag == page_key ^ mem_gen`
    /// and the R/W bits allow `need`).
    ///
    /// Emitted code cannot call this — it is the same predicate spelled out in
    /// CLIF by [`refill_tlb_probe`](super::mem::refill_tlb_probe). It exists so
    /// the test suite can assert the *table* semantics (a bumped generation
    /// rejects an otherwise matching slot) without depending on the CFG the
    /// probe compiles to.
    #[cfg(test)]
    #[must_use]
    pub(super) fn hits(&self, page_key: u64, mem_gen: u64, need: u64) -> bool {
        self.tag == page_key ^ mem_gen && !self.base.is_null() && self.prot & need != 0
    }
}

/// One XMM slot as lo/hi u64 with 16-byte alignment (Neon-friendly bank).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct XmmSlot {
    pub lo: u64,
    pub hi: u64,
}

impl XmmSlot {
    pub(super) const ZERO: Self = Self { lo: 0, hi: 0 };

    #[must_use]
    pub(super) fn from_u128(v: u128) -> Self {
        Self {
            lo: v as u64,
            hi: (v >> 64) as u64,
        }
    }

    #[must_use]
    pub(super) fn to_u128(self) -> u128 {
        u128::from(self.lo) | (u128::from(self.hi) << 64)
    }
}

/// Open-addressing slots for guest-VA → host block fn (block chaining).
pub(super) const CHAIN_SLOTS: usize = 512;
/// Region-direct pin slots (stack + primary heap).
/// Must match [`crate::mem::JIT_REGION_PIN_SLOTS`] (stack + heap + VA pins).
pub(super) const PIN_SLOTS: usize = crate::mem::JIT_REGION_PIN_SLOTS;
/// Multi sticky ways for inline IR (last-N pages before helper / multi-way TLB).
///
/// 2 balances 7za (large WS full-miss tax vs small-WS hit rate). 4 helps more
/// on tiny working sets but pays 4 probes on every thrash miss.
///
/// Since the inline probe became the direct-mapped [`RefillSlot`] table these
/// ways are no longer emitted into IR: they are a host-side victim set that
/// `tlb_page_ptr` scans after an inline miss (`sticky_hit` in the mem-path
/// histogram), and `tlb_set_hot` still maintains them.
pub(super) const STICKY_WAYS: usize = 2;
/// Direct-mapped refill slots for the inline mem probe (power of two).
///
/// 256 slots holds every working set the emulator has measured — DOOM Retro's
/// renderer (frame buffer + colormap + texture columns + stack + heap) is ~30
/// pages; 7-Zip's archive scans are wider but each page is streamed. 256 × 32 B
/// is 8 KiB of frame, which stays resident in L1 next to the code that probes
/// it.
pub(super) const REFILL_SLOTS: usize = 256;
/// Bytes per [`RefillSlot`] — **power of two on purpose**.
///
/// The emitted index is `((page_key * GOLDEN) >> REFILL_SHIFT) * STRIDE`, so a
/// power-of-two stride folds the multiply into the shift: two immediate ops
/// (`ushr_imm` + `band_imm`) instead of shift-add-shift. The trailing 8 bytes
/// are padding, and buying the cheaper index with them is the right trade on a
/// path the guest hits per memory operand. It also means a 32-byte slot is
/// half a cache line: with a 32-byte-aligned table base (it happens to be,
/// see `OFF_REFILL`) the probe's three loads of one slot never span two lines.
pub(super) const REFILL_STRIDE: usize = 32;
/// log2([`REFILL_STRIDE`]) — the shift the emitted index arithmetic folds in.
pub(super) const REFILL_STRIDE_SHIFT: u32 = 5;
/// Bits dropped from the golden-ratio product to select a slot: `64 - log2(256)`.
pub(super) const REFILL_SHIFT: u32 = 56;
/// Byte-offset mask the emitted probe applies to `page_key * GOLDEN`.
///
/// `((page_key * GOLDEN) >> (REFILL_SHIFT - REFILL_STRIDE_SHIFT)) & MASK`
/// equals `refill_slot(page_key) * REFILL_STRIDE`, i.e. the byte offset of the
/// slot inside [`JitCtx::refill`]. [`refill_slot`] is the host-side spelling of
/// the same arithmetic, and `refill_slot_matches_emitted_index` pins them
/// together — the constant below is only ever allowed to change with it.
pub(super) const REFILL_OFFSET_MASK: i64 = ((REFILL_SLOTS as i64) - 1) << REFILL_STRIDE_SHIFT;
/// Bytes per [`MemPin`] (`repr(C)`: 5×u64).
pub(super) const PIN_STRIDE: i32 = 40;
/// Monomorphic edge inline-cache slots (data-plane chaining).
pub(super) const EDGE_IC_SLOTS: usize = 4;

/// A guest virtual address.
///
/// WIE's core invariant is *guest VA ≠ host VA* — every guest access soft
/// translates through a region/arena base. [`MemPin`] is where both address
/// spaces meet, and as bare `u64` the only thing separating them was field
/// naming. `repr(transparent)` keeps the layout byte-identical to `u64`, so
/// the `repr(C)` struct below and the Cranelift IR that reads it at fixed
/// offsets are unaffected.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Debug)]
pub(super) struct GuestVa(u64);

impl GuestVa {
    pub(super) const ZERO: Self = Self(0);

    #[inline]
    pub(super) const fn new(va: u64) -> Self {
        Self(va)
    }

    /// Exclusive end of `[self, self + len)`, or `None` on overflow.
    #[inline]
    pub(super) fn checked_add(self, len: u64) -> Option<Self> {
        self.0.checked_add(len).map(Self)
    }

    /// Byte distance from `base` to `self` (caller has ordered them).
    #[inline]
    pub(super) fn offset_from(self, base: Self) -> u64 {
        self.0.wrapping_sub(base.0)
    }
}

/// A host address — the integer form of a `*mut u8` into an mmap arena.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(super) struct HostAddr(u64);

impl HostAddr {
    pub(super) const NULL: Self = Self(0);

    #[inline]
    pub(super) fn from_ptr(p: *mut u8) -> Self {
        Self(p as u64)
    }

    #[inline]
    pub(super) const fn is_null(self) -> bool {
        self.0 == 0
    }

    /// Host pointer `self + off`.
    ///
    /// # Safety
    /// `off` must stay within the mapped arena this address came from.
    #[inline]
    pub(super) unsafe fn add(self, off: usize) -> *mut u8 {
        unsafe { (self.0 as *mut u8).add(off) }
    }
}

/// Soft-translated region pin (stack / heap / VirtualAlloc) for JIT.
///
/// Empty pin: `host_base` null. Filled at each `run_compiled` from
/// [`crate::mem::GuestMemory::jit_region_pins`]; gen must match `mem_gen`.
///
/// The two address spaces are distinct types here so that
/// `host = host_base + (va - guest_base)` cannot be assembled from the wrong
/// operands — see [`Self::translate`], the single place that arithmetic lives.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct MemPin {
    /// Inclusive guest base VA.
    pub guest_base: GuestVa,
    /// Exclusive guest end VA.
    pub guest_end: GuestVa,
    /// Host soft-translate base.
    pub host_base: HostAddr,
    /// Memory generation at pin install.
    pub mem_gen: u64,
    /// Software R/W bits (`TLB_PROT_R` / `TLB_PROT_W`), intersection over range.
    pub allow: u64,
}

impl MemPin {
    /// Disabled / empty pin.
    pub(super) const EMPTY: Self = Self {
        guest_base: GuestVa::ZERO,
        guest_end: GuestVa::ZERO,
        host_base: HostAddr::NULL,
        mem_gen: 0,
        allow: 0,
    };

    /// Whether this slot carries no mapping.
    #[inline]
    pub(super) const fn is_empty(&self) -> bool {
        self.host_base.is_null()
    }

    /// Guest bytes covered by this pin (0 when empty).
    #[inline]
    pub(super) fn span_bytes(&self) -> u64 {
        self.guest_end.offset_from(self.guest_base)
    }

    /// Whether `[addr, addr+size)` lies entirely inside the pinned span.
    #[inline]
    pub(super) fn contains(&self, addr: GuestVa, end: GuestVa) -> bool {
        !self.is_empty() && addr >= self.guest_base && end <= self.guest_end
    }

    /// Soft translate `addr` to its host pointer.
    ///
    /// This is the *only* place `host = host_base + (va - guest_base)` is
    /// computed for a pin. Both operands are distinct types, so the guest and
    /// host bases cannot be swapped, and the containment check that makes the
    /// pointer arithmetic sound happens here rather than at each call site.
    #[inline]
    pub(super) fn translate(&self, addr: GuestVa, end: GuestVa) -> Option<*mut u8> {
        if !self.contains(addr, end) {
            return None;
        }
        let off = usize::try_from(addr.offset_from(self.guest_base)).ok()?;
        // SAFETY: `contains` proved `off` is within the pinned arena span, and
        // `host_base` is that span's soft-translate base.
        Some(unsafe { self.host_base.add(off) })
    }

    /// Build from a [`crate::mem::RegionPinInfo`] (or empty if `None`).
    pub(super) fn from_info(info: Option<crate::mem::RegionPinInfo>) -> Self {
        let Some(p) = info else {
            return Self::EMPTY;
        };
        if p.host_base.is_null() || p.guest_end <= p.guest_base {
            return Self::EMPTY;
        }
        let mut allow = 0_u64;
        if p.allow_r {
            allow |= TLB_PROT_R;
        }
        if p.allow_w {
            allow |= TLB_PROT_W;
        }
        if allow == 0 {
            return Self::EMPTY;
        }
        Self {
            guest_base: GuestVa::new(p.guest_base),
            guest_end: GuestVa::new(p.guest_end),
            host_base: HostAddr::from_ptr(p.host_base),
            mem_gen: p.generation,
            allow,
        }
    }
}

/// Guest register file snapshot for a compiled block (C ABI).
///
/// Layout is fixed; host mem helpers and Cranelift use the same offsets.
///
/// # One instance per engine, not per dispatcher entry
///
/// The struct is **persistent per-thread state**, owned by
/// [`PerThreadJitState`](super::PerThreadJitState) and built once at engine
/// construction (see [`JitCtx::new_persistent`]). The dispatcher hands compiled
/// code a pointer to that one instance instead of materialising a stack value
/// per call: `tlb` alone is 2.3 KB, and copying the frame in and out on every
/// entry cost ~145 ns on `7za a -mx9` over 200 M+ entries per run.
///
/// Consequences that keep this honest, all of them invariants rather than
/// conventions:
///
/// * **Same frame on both entry paths.** A chain edge (`chain_tail`, or the
///   emitted successor call) receives the very pointer the dispatcher passed
///   in, so a block cannot observe different state depending on how it was
///   entered — there is no second copy that could disagree.
/// * **Every raw pointer in the frame is re-stamped at each dispatcher entry**
///   (`mem`, `chain_slots`, `large_free`, `inv_gen_ptr`). That is what makes a
///   persistent frame safe across a move of the owning engine: nothing stored
///   inside the frame points at the frame's own address once the call returns.
/// * **Per-run fields must be reset by the dispatcher** (`fault`, `mem_path`,
///   the dirty masks, `chain_depth`, `insn_acc`, `chain_hops`,
///   `chain_store_ops`, `load_calls`, `store_calls`) because the frame now
///   outlives a run. Everything else (`tlb`, `refill`, `pins`, `sticky_*`, `edge_ic_*`,
///   `tlb_hot_*`) is *meant* to persist and already did — it used
///   to be copied back into the thread after each run.
#[repr(C)]
pub(super) struct JitCtx {
    pub gpr: [u64; 16],
    pub rflags: u64,
    pub rip: u64,
    /// Guest GS segment base — the TEB page the executing thread is bound to.
    ///
    /// GS-relative guest accesses (`gs:[0x68]` last-error, `gs:[0x30]`
    /// TEB.Self, …) resolve against this runtime value, never the compile-time
    /// [`crate::GS_BASE`]. The compiled-code cache is shared across threads,
    /// so a hardcoded base would make a worker engine read the primary TEB.
    pub gs_base: u64,
    /// Guest memory for load/store host helpers (cross-page / fault).
    pub mem: *mut GuestMemory,
    /// Non-zero → invalid memory; `rip` holds faulting guest IP.
    pub fault: u64,
    pub fault_addr: u64,
    pub fault_size: u64,
    /// 0 = read, 1 = write (matches iced ACCESS_*).
    pub fault_access: u64,
    /// Generation-validated set-associative page TLB.
    ///
    /// Host-helper-side only: emitted IR never reads it (the direct-mapped
    /// [`JitCtx::refill`] table carries the inline fast path), so it is free to
    /// live inside a generic cache type. `offset_of!` constants auto-derive.
    pub tlb: GenTlb<u64, TlbValue, TLB_SETS, TLB_WAYS_PER_SET>,
    /// XMM0..XMM15 as 16-byte aligned slots (lo/hi layout for IR offsets).
    pub xmm: [XmmSlot; 16],
    /// Pointer to [`CHAIN_SLOTS`] `(va, fn_ptr)` pairs (owned by `JitCpu`,
    /// live for `run_compiled`). AoS layout — one 16-byte pair per probe
    /// stays inside a single cache line, halving L1 traffic vs. the previous
    /// parallel `chain_va` / `chain_fn` arrays that lived in separate lines.
    pub chain_slots: *mut ChainSlot,
    /// Sticky single-page TLB for inline IR mem (last hit/fill); `TLB_EMPTY` if cold.
    pub tlb_hot_page: u64,
    /// Host base pointer for [`Self::tlb_hot_page`] (page-aligned guest data).
    pub tlb_hot_ptr: *mut u8,
    /// Cumulative dirty GPR mask for host writeback (`bit i` → `gpr[i]` changed).
    /// Hand-written trampolines OR their bits; Cranelift leaves 0 → host syncs all 16.
    /// Set to `0xffff` before late-bound chain so a subsequent Cranelift block is covered.
    pub gpr_dirty_bits: u64,
    /// Host load helper invocations during this `run_compiled` (appended; IR-stable).
    pub load_calls: u64,
    /// Host store helper invocations during this `run_compiled`.
    pub store_calls: u64,
    /// Software R/W bits for sticky page (`TLB_PROT_R` / `TLB_PROT_W`).
    pub tlb_hot_prot: u64,
    /// [`GuestMemory::generation`] snapshot for this `run_compiled` (pin/TLB gen check).
    pub mem_gen: u64,
    /// Generation recorded for the sticky hot page.
    pub tlb_hot_gen: u64,
    /// Region-direct pins (stack / heap / VA); empty when `host_base == 0`.
    pub pins: [MemPin; PIN_SLOTS],
    /// Monomorphic edge IC: guest target VA (0 = empty).
    ///
    /// Data-plane only — never patches finalized host code. Speeds late-bound
    /// chain hits when a block repeatedly transfers to the same successor.
    pub edge_ic_va: [u64; EDGE_IC_SLOTS],
    /// Parallel host fn pointers for [`Self::edge_ic_va`].
    pub edge_ic_fn: [u64; EDGE_IC_SLOTS],
    /// Round-robin victim for edge-IC install after a full chain-table hit.
    pub edge_ic_rr: u64,
    /// Dynamic XMM dirty mask written by compiled blocks (`bit i` → XMMi).
    pub xmm_dirty_bits: u64,
    /// Helper mem-path breakdown for this `run_compiled` (not used from Cranelift IR).
    pub mem_path: MemPathSlice,
    /// Whether [`Self::mem_path`] is being recorded at all (`WIE_JIT_MEM_TRACE`).
    ///
    /// Process-constant, stamped once at [`Self::new_persistent`] rather than per
    /// entry: it is the single branch every diagnostic counter on the helper
    /// path is behind, so it must be a plain load, not a `OnceLock` deref per
    /// resolution. Nothing else reads it.
    pub mem_path_on: u64,
    /// Multi sticky page keys (`TLB_EMPTY` = cold); a host-side **victim set**,
    /// MRU-ordered, scanned by `tlb_page_ptr` after an inline refill miss.
    ///
    /// Emitted code no longer reads these ways (the inline probe is
    /// [`Self::refill`]); `STICKY_WAYS` stays because a page whose refill slot
    /// was taken by a conflicting page must still resolve without a page walk,
    /// and because `sticky_miss_*` attributes the inline miss.
    pub sticky_page: [u64; STICKY_WAYS],
    /// Host page bases parallel to [`Self::sticky_page`].
    pub sticky_ptr: [*mut u8; STICKY_WAYS],
    /// Software R/W bits per sticky way.
    pub sticky_prot: [u64; STICKY_WAYS],
    /// Generation per sticky way.
    pub sticky_gen: [u64; STICKY_WAYS],
    /// Round-robin victim for sticky install.
    pub sticky_rr: u64,
    /// Host call-chain depth for block chaining (`emit_chain_or_exit`).
    ///
    /// Each chain hop is a host `call` into the next compiled block. Unbounded
    /// depth overflows the host stack on long guest call trees (7za large scans).
    /// When this hits [`MAX_CHAIN_DEPTH`], chaining returns to the Rust dispatcher
    /// with RIP already set so the next block re-enters without nesting.
    pub chain_depth: u64,
    /// Pointer to [`JitShared::invalidate_gen`] (shared across all engines).
    ///
    /// Emitted chain-hop / self-loop backedge guards load the current
    /// generation through this pointer and compare it against
    /// [`Self::inv_gen_baked`]; a mismatch returns to the Rust dispatcher so
    /// a cross-thread code invalidation is observed even when execution never
    /// leaves chained native code (deep guest recursion). The `Arc<JitShared>`
    /// target lives for the process lifetime, so the pointer stays valid for
    /// every `run_compiled`.
    pub inv_gen_ptr: *const AtomicU64,
    /// Invalidation generation this host frame was entered under — stamped by
    /// the dispatcher from the entry block's `CompiledRunMeta::inv_gen`, i.e.
    /// **the frame's**, not each block's.
    ///
    /// Both guards read it from here rather than carrying a compile-time
    /// immediate: the emitted chain-hop / self-loop backedge guard
    /// ([`super::emit::emit_inv_gen_check`]) and the Rust-side trampoline
    /// ([`crate::jit::trampolines::chain_tail`]). That is what makes a
    /// persisted blob chainable — with a per-block literal baked in, a blob
    /// written by an earlier process carried the wrong value forever and bailed
    /// to the dispatcher at every edge. Reading it here also keeps the emitted
    /// code free of any per-process value.
    pub inv_gen_baked: u64,
    /// Guest instructions **dynamically** retired by this `run_compiled`
    /// (every block in the host chain, including chained successors and
    /// hand-written micro-stubs).
    ///
    /// Written by generated code through [`OFF_INSN_ACC`]: each block seeds a
    /// loop-carried counter with its static length, adds that length on every
    /// self-loop back edge, and folds the result in here from the shared exit
    /// block. Read once by `run_compiled` to charge `JitStats::exec.jit_insns`.
    /// Chaining accumulates (never overwrites), so one dispatcher entry
    /// accounts for the whole native chain.
    pub insn_acc: u64,
    /// Chain edges actually taken by this `run_compiled` (a nested host call
    /// into a compiled successor).
    ///
    /// Written by generated code through [`OFF_CHAIN_HOPS`] on the three
    /// successor-call sites of `emit_chain_or_exit` (direct `FuncRef`, edge-IC
    /// hit, chain-table hit). Chaining accumulates, never overwrites, so one
    /// dispatcher entry accounts for the whole native chain.
    ///
    /// Scope: edges emitted by Cranelift lowering. A hop out of a hand-written
    /// micro-stub trampoline goes through `trampolines::chain_tail` and is NOT
    /// counted here, so this is a lower bound on total native transfers.
    pub chain_hops: u64,
    /// GPR stores those [`Self::chain_hops`] edges performed
    /// (`emit_chain_or_exit` → `writeback_gprs`).
    ///
    /// The per-edge store count is a compile-time constant, so the emitted code
    /// adds that constant here instead of counting stores at runtime. This is
    /// the quantity the store-predicate narrowing targets, and the denominator
    /// is [`Self::chain_hops`] — GPR slots only; the `rflags` slot is not a GPR.
    pub chain_store_ops: u64,
    /// Chain hops that had to leave emitted code and call the host resolver
    /// [`wie_jit_chain_lookup`](super::mem::wie_jit_chain_lookup).
    ///
    /// Emitted edges resolve their successor from the edge IC or the chain
    /// table inline (see `emit_chain_or_exit`'s tier 1/2), so this counts
    /// exactly the hops the inline probes could not answer: a table slot
    /// displaced past the second probe step, a target compiled after this
    /// block and not yet cached, or a cold IC. It is the residual "the Rust
    /// trampoline is still reached" cost, and the numerator to compare against
    /// [`Self::chain_hops`].
    ///
    /// Host-helper-side only, like the diagnostic counters around it: no `OFF_*`
    /// constant, because emitted IR never reads or writes it. Not reset per
    /// dispatch entry — it is cumulative for the engine, so a caller measures a
    /// window by differencing two reads.
    pub chain_helper_calls: u64,
    /// Guest heap control-block VA for the session running this block
    /// (`0` disables the UCRT `malloc`/`free` fast path entirely).
    ///
    /// Host-helper-side only — no `OFF_*` constant, because emitted IR never
    /// reads it. It lives HERE, not in a `static`, because the consumer is a
    /// per-guest-thread Cranelift import symbol: a process-global would make
    /// two `RuntimeSession`s in one process share one guest heap, and any
    /// reconfigure after execution starts would silently repoint every
    /// engine's allocator. `JitShared` holds the authoritative copy
    /// (`configure_fast_path` writes it, `run_compiled` publishes it into this
    /// field under its exclusive ownership of the context for the frame).
    pub heap_ctrl_va: u64,
    /// First byte of the session's guest heap region (`JitHeapLayout::base`).
    pub heap_base: u64,
    /// One past the last byte of the session's guest heap region
    /// (`JitHeapLayout::end`).
    pub heap_end: u64,
    /// Pointer to this engine's [`LargeFreeList`] in
    /// [`PerThreadJitState`](super::PerThreadJitState), live for the whole
    /// `run_compiled` frame.
    ///
    /// A raw pointer rather than a by-value `Vec` for two reasons: the list
    /// must OUTLIVE a single frame (a value would be dropped at every block
    /// boundary, so large blocks would never be reused), and a pointer keeps
    /// the helper's access to one `&mut` with no `Drop` glue in the
    /// `#[repr(C)]` C-ABI context. Same idiom as [`Self::chain_slots`].
    pub large_free: *mut LargeFreeList,
    /// **The inline mem fast path**: [`REFILL_SLOTS`] direct-mapped page slots,
    /// scattered by [`refill_slot`] and probed by emitted code (see
    /// [`RefillSlot`] and [`OFF_REFILL`]).
    ///
    /// Persistent across entries, like `tlb` and the sticky ways, and populated
    /// by `tlb_set_hot` at every resolution point of `tlb_page_ptr` (bucket hit,
    /// pin hit, walk hit) so an inline miss installs the page the helper just
    /// resolved. It is cleared whenever the guest memory generation moves
    /// (`run_compiled`'s pin refresh, `invalidate_tlb`) — that makes the folded
    /// tag compare *exact*: no installed slot can outlive the generation it was
    /// resolved under, so `tag == page_key ^ mem_gen` reduces to `tag ==
    /// page_key` plus a generation every entry shares.
    pub refill: [RefillSlot; REFILL_SLOTS],
}

impl JitCtx {
    /// The empty persistent frame an engine starts from.
    ///
    /// Called exactly once per [`PerThreadJitState`](super::PerThreadJitState),
    /// never on the dispatch path. The values are the cold state the old
    /// per-call frame was initialised with, so a fresh engine behaves
    /// identically: an empty TLB, `TLB_EMPTY` sticky/hot pages, no pins (the
    /// first `run_compiled` sees `pins_gen != mem_gen` and rebuilds them), no
    /// shadow-return entries, and no raw pointers — every pointer field is
    /// stamped per entry, and a null here would fault loudly if one were ever
    /// missed rather than silently reading a stale address.
    #[must_use]
    pub(super) fn new_persistent() -> Self {
        Self {
            gpr: [0; 16],
            rflags: 0,
            rip: 0,
            gs_base: 0,
            mem: std::ptr::null_mut(),
            fault: 0,
            fault_addr: 0,
            fault_size: 0,
            fault_access: 0,
            tlb: GenTlb::new(),
            xmm: [XmmSlot::ZERO; 16],
            chain_slots: std::ptr::null_mut(),
            tlb_hot_page: TLB_EMPTY,
            tlb_hot_ptr: std::ptr::null_mut(),
            gpr_dirty_bits: 0,
            load_calls: 0,
            store_calls: 0,
            tlb_hot_prot: 0,
            mem_gen: 0,
            tlb_hot_gen: 0,
            pins: [MemPin::EMPTY; PIN_SLOTS],
            edge_ic_va: [0; EDGE_IC_SLOTS],
            edge_ic_fn: [0; EDGE_IC_SLOTS],
            edge_ic_rr: 0,
            xmm_dirty_bits: 0,
            mem_path: MemPathSlice::default(),
            mem_path_on: u64::from(JitConfig::get().mem_path_trace_enabled()),
            sticky_page: [TLB_EMPTY; STICKY_WAYS],
            sticky_ptr: [std::ptr::null_mut(); STICKY_WAYS],
            sticky_prot: [0; STICKY_WAYS],
            sticky_gen: [0; STICKY_WAYS],
            sticky_rr: 0,
            chain_depth: 0,
            inv_gen_ptr: std::ptr::null(),
            inv_gen_baked: 0,
            insn_acc: 0,
            chain_hops: 0,
            chain_store_ops: 0,
            chain_helper_calls: 0,
            heap_ctrl_va: 0,
            heap_base: 0,
            heap_end: 0,
            large_free: std::ptr::null_mut(),
            refill: [RefillSlot::EMPTY; REFILL_SLOTS],
        }
    }
}

/// Per-`run_compiled` mem helper resolution counters (appended after IR-stable layout).
///
/// Classifies why the inline probe missed and how the helper resolved the access.
/// Cheap saturating adds; accumulate into [`super::JitStats`] after each block.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct MemPathSlice {
    /// Helper resolved through a sticky victim way (the inline probe missed).
    pub sticky_hit: u64,
    /// Multi-way set-assoc TLB hit after sticky miss.
    pub multi_hit: u64,
    /// Region pin soft-translate hit.
    pub pin_hit: u64,
    /// Full page-walk install hit.
    pub walk_hit: u64,
    /// Cross-page access (forces slow path).
    pub cross_page: u64,
    /// `tlb_page_ptr` returned `None` → GuestMemory::read/write.
    pub slow: u64,
    /// Sticky miss: page key / empty hot (working-set thrash).
    pub sticky_miss_key: u64,
    /// Sticky miss: `tlb_hot_gen != mem_gen`.
    pub sticky_miss_gen: u64,
    /// Sticky miss: R/W bit denied.
    pub sticky_miss_prot: u64,
    /// Times sticky hot page key was replaced.
    pub sticky_swaps: u64,
    /// Helper VA fell inside stack pin bounds (regardless of resolve path).
    pub addr_in_stack_pin: u64,
    /// Helper VA fell inside heap pin bounds.
    pub addr_in_heap_pin: u64,
    /// Helper VA outside both pins (VirtualAlloc / image / other).
    pub addr_outside_pins: u64,
}

// Byte offsets into [`JitCtx`] used from Cranelift IR (must match `repr(C)`).
// gpr[16] @ 0, rflags @ 128, rip @ 136, mem @ 144, fault @ 152, …
pub(super) const OFF_RFLAGS: i32 = std::mem::offset_of!(JitCtx, rflags) as i32;
pub(super) const OFF_RIP: i32 = std::mem::offset_of!(JitCtx, rip) as i32;
pub(super) const OFF_GS_BASE: i32 = std::mem::offset_of!(JitCtx, gs_base) as i32;
pub(super) const OFF_FAULT: i32 = std::mem::offset_of!(JitCtx, fault) as i32;
pub(super) const OFF_XMM: i32 = std::mem::offset_of!(JitCtx, xmm) as i32;
pub(super) const OFF_TLB_HOT_PAGE: i32 = std::mem::offset_of!(JitCtx, tlb_hot_page) as i32;
pub(super) const OFF_TLB_HOT_PTR: i32 = std::mem::offset_of!(JitCtx, tlb_hot_ptr) as i32;
pub(super) const OFF_TLB_HOT_PROT: i32 = std::mem::offset_of!(JitCtx, tlb_hot_prot) as i32;
pub(super) const OFF_MEM_GEN: i32 = std::mem::offset_of!(JitCtx, mem_gen) as i32;
pub(super) const OFF_TLB_HOT_GEN: i32 = std::mem::offset_of!(JitCtx, tlb_hot_gen) as i32;
pub(super) const OFF_PINS: i32 = std::mem::offset_of!(JitCtx, pins) as i32;
pub(super) const OFF_EDGE_IC_VA: i32 = std::mem::offset_of!(JitCtx, edge_ic_va) as i32;
pub(super) const OFF_EDGE_IC_FN: i32 = std::mem::offset_of!(JitCtx, edge_ic_fn) as i32;
pub(super) const OFF_EDGE_IC_RR: i32 = std::mem::offset_of!(JitCtx, edge_ic_rr) as i32;
pub(super) const OFF_XMM_DIRTY: i32 = std::mem::offset_of!(JitCtx, xmm_dirty_bits) as i32;
pub(super) const OFF_STICKY_PAGE: i32 = std::mem::offset_of!(JitCtx, sticky_page) as i32;
pub(super) const OFF_STICKY_PTR: i32 = std::mem::offset_of!(JitCtx, sticky_ptr) as i32;
pub(super) const OFF_STICKY_PROT: i32 = std::mem::offset_of!(JitCtx, sticky_prot) as i32;
pub(super) const OFF_STICKY_GEN: i32 = std::mem::offset_of!(JitCtx, sticky_gen) as i32;
/// The chain table base pointer — read by the emitted inline probe on every
/// chain edge ([`super::emit::emit_chain_or_exit`]).
pub(super) const OFF_CHAIN_SLOTS: i32 = std::mem::offset_of!(JitCtx, chain_slots) as i32;
pub(super) const OFF_CHAIN_DEPTH: i32 = std::mem::offset_of!(JitCtx, chain_depth) as i32;
pub(super) const OFF_INV_GEN_PTR: i32 = std::mem::offset_of!(JitCtx, inv_gen_ptr) as i32;
pub(super) const OFF_INV_GEN_BAKED: i32 = std::mem::offset_of!(JitCtx, inv_gen_baked) as i32;
/// Dynamic retired-instruction accumulator (see [`JitCtx::insn_acc`]).
pub(super) const OFF_INSN_ACC: i32 = std::mem::offset_of!(JitCtx, insn_acc) as i32;
/// Chain edges taken (see [`JitCtx::chain_hops`]).
pub(super) const OFF_CHAIN_HOPS: i32 = std::mem::offset_of!(JitCtx, chain_hops) as i32;
/// GPR stores performed by chain edges (see [`JitCtx::chain_store_ops`]).
pub(super) const OFF_CHAIN_STORE_OPS: i32 = std::mem::offset_of!(JitCtx, chain_store_ops) as i32;
/// Direct-mapped refill table base (see [`JitCtx::refill`]): the emitted probe
/// adds [`REFILL_OFFSET_MASK`]'s scatter result to this, then loads the
/// [`RefillSlot`] fields at +0 / +8 / +16.
pub(super) const OFF_REFILL: i32 = std::mem::offset_of!(JitCtx, refill) as i32;

/// Max nested host frames for JIT block chaining.
///
/// Guest `call`/`jmp`/`ret` chain via a host `call` into the successor block, so
/// every hop is eventually unwound by a host `ret`. Measured on one Apple M3,
/// 48 is much slower than 40 or below (`fib` +55 %, `indirect` +75 %). The cause
/// is unknown. 32 keeps margin under that cliff.
pub(super) const MAX_CHAIN_DEPTH: u64 = 32;

// Layout sanity: Cranelift IR offsets must match `repr(C)` packing.
const _: () = {
    assert!(std::mem::offset_of!(JitCtx, rflags) as i32 == OFF_RFLAGS);
    assert!(std::mem::offset_of!(JitCtx, rip) as i32 == OFF_RIP);
    assert!(std::mem::offset_of!(JitCtx, gs_base) as i32 == OFF_GS_BASE);
    assert!(std::mem::offset_of!(JitCtx, fault) as i32 == OFF_FAULT);
    assert!(std::mem::offset_of!(JitCtx, xmm) as i32 == OFF_XMM);
    assert!(std::mem::offset_of!(JitCtx, tlb_hot_page) as i32 == OFF_TLB_HOT_PAGE);
    assert!(std::mem::offset_of!(JitCtx, tlb_hot_ptr) as i32 == OFF_TLB_HOT_PTR);
    assert!(std::mem::offset_of!(JitCtx, tlb_hot_prot) as i32 == OFF_TLB_HOT_PROT);
    assert!(std::mem::offset_of!(JitCtx, mem_gen) as i32 == OFF_MEM_GEN);
    assert!(std::mem::offset_of!(JitCtx, tlb_hot_gen) as i32 == OFF_TLB_HOT_GEN);
    assert!(std::mem::offset_of!(JitCtx, pins) as i32 == OFF_PINS);
    assert!(std::mem::offset_of!(JitCtx, edge_ic_va) as i32 == OFF_EDGE_IC_VA);
    assert!(std::mem::offset_of!(JitCtx, edge_ic_fn) as i32 == OFF_EDGE_IC_FN);
    assert!(std::mem::offset_of!(JitCtx, edge_ic_rr) as i32 == OFF_EDGE_IC_RR);
    assert!(std::mem::offset_of!(JitCtx, xmm_dirty_bits) as i32 == OFF_XMM_DIRTY);
    assert!(std::mem::offset_of!(JitCtx, sticky_page) as i32 == OFF_STICKY_PAGE);
    assert!(std::mem::offset_of!(JitCtx, sticky_ptr) as i32 == OFF_STICKY_PTR);
    assert!(std::mem::offset_of!(JitCtx, sticky_prot) as i32 == OFF_STICKY_PROT);
    assert!(std::mem::offset_of!(JitCtx, sticky_gen) as i32 == OFF_STICKY_GEN);
    assert!(std::mem::offset_of!(JitCtx, chain_slots) as i32 == OFF_CHAIN_SLOTS);
    assert!(std::mem::offset_of!(JitCtx, chain_depth) as i32 == OFF_CHAIN_DEPTH);
    assert!(std::mem::offset_of!(JitCtx, inv_gen_ptr) as i32 == OFF_INV_GEN_PTR);
    assert!(std::mem::offset_of!(JitCtx, inv_gen_baked) as i32 == OFF_INV_GEN_BAKED);
    assert!(std::mem::offset_of!(JitCtx, insn_acc) as i32 == OFF_INSN_ACC);
    assert!(std::mem::offset_of!(JitCtx, chain_hops) as i32 == OFF_CHAIN_HOPS);
    assert!(std::mem::offset_of!(JitCtx, chain_store_ops) as i32 == OFF_CHAIN_STORE_OPS);
    assert!(std::mem::offset_of!(JitCtx, refill) as i32 == OFF_REFILL);
    // The two chain counters must be adjacent 8-byte slots: both are read and
    // written by the same emitted load-add-store pair on every chain edge, so
    // they must land in one cache line together.
    assert!(OFF_CHAIN_STORE_OPS == OFF_CHAIN_HOPS + 8);
    assert!(STICKY_WAYS > 0);
    assert!(std::mem::size_of::<MemPin>() == PIN_STRIDE as usize);
    assert!(std::mem::size_of::<XmmSlot>() == 16);
    assert!(std::mem::align_of::<XmmSlot>() >= 16);
    // Refill table ABI. The probe's addressing folds the slot stride into a
    // shift (`REFILL_STRIDE_SHIFT`), so the stride must be exactly a power of
    // two matching that shift, the slot's field offsets must be 0/8/16, and
    // `REFILL_SLOTS` must be the power of two `REFILL_SHIFT` drops bits for.
    assert!(std::mem::size_of::<RefillSlot>() == REFILL_STRIDE);
    // The emitted probe bakes these three displacements.
    assert!(std::mem::offset_of!(RefillSlot, tag) == 0);
    assert!(std::mem::offset_of!(RefillSlot, base) == 8);
    assert!(std::mem::offset_of!(RefillSlot, prot) == 16);
    assert!(REFILL_STRIDE.is_power_of_two());
    assert!(REFILL_STRIDE.trailing_zeros() == REFILL_STRIDE_SHIFT);
    assert!(REFILL_SLOTS.is_power_of_two());
    assert!(REFILL_SHIFT == 64 - REFILL_SLOTS.trailing_zeros());
    assert!(REFILL_SHIFT > REFILL_STRIDE_SHIFT);
    assert!(REFILL_OFFSET_MASK == ((REFILL_SLOTS as i64 - 1) << REFILL_STRIDE_SHIFT));
    // The probe loads tag/base/prot at `OFF_REFILL + slot_off + {0,8,16}`; every
    // one of those must be 8-byte aligned for the I64 loads to be well-formed.
    assert!((OFF_REFILL as usize).is_multiple_of(8));
    assert!(std::mem::align_of::<GenTlb<u64, TlbValue, TLB_SETS, TLB_WAYS_PER_SET>>() >= 16);
    assert!(TLB_SETS.is_power_of_two());
    assert!(CHAIN_SLOTS.is_power_of_two());
    assert!(EDGE_IC_SLOTS > 0);
    // Chain-table probe ABI. The emitted inline probe addresses a slot as
    // `chain_slots + chain_slot_offset(va)` and loads `va` at +0 / `fn_ptr` at
    // +8, so the slot must be exactly `CHAIN_SLOT_BYTES` wide with those two
    // fields at those displacements.
    assert!(std::mem::size_of::<ChainSlot>() as i64 == CHAIN_SLOT_BYTES);
    assert!(std::mem::offset_of!(ChainSlot, va) == 0);
    assert!(std::mem::offset_of!(ChainSlot, fn_ptr) == 8);
    assert!(CHAIN_SLOT_BYTES == 1 << CHAIN_SLOT_BYTES_SHIFT);
    // The emitted slot-0 offset is `(va * GOLDEN) & CHAIN_OFFSET_MASK`, so the
    // mask must cover `CHAIN_SLOTS * CHAIN_SLOT_BYTES` bytes exactly.
    assert!(CHAIN_OFFSET_MASK == ((CHAIN_SLOTS as i64 - 1) << CHAIN_SLOT_BYTES_SHIFT));
    assert!(CHAIN_OFFSET_MASK >= CHAIN_SLOT_BYTES);
};

/// Finalized block ready to run.
#[derive(Clone, Copy)]
pub(super) struct CompiledBlock {
    pub func: unsafe extern "C" fn(*mut JitCtx),
    /// Module function id (for block-chaining `declare_func_in_func`).
    /// `None` for hand-written trampolines (late-bound chain only).
    pub func_id: Option<FuncId>,
    /// The opt-level tier (hence the Cranelift module) that compiled this
    /// block. A `FuncId` is only meaningful inside its own module, so this is
    /// also what makes the block chainable: see [`ChainTarget`](super::tier::ChainTarget).
    pub tier: OptTier,
    pub insn_count: u32,
    /// Guest code range covered by this block `[guest_start, guest_end)`.
    /// Used for range-selective cache invalidation on `mem_write`.
    pub guest_start: u64,
    pub guest_end: u64,
    /// [`JitShared::invalidate_gen`] snapshot baked into this block's
    /// chain-hop / backedge guards at compile time. Carried through
    /// `CompiledRunMeta` so Rust-side trampolines compare against the same
    /// generation the emitted guards do.
    pub inv_gen: u64,
}

/// SplitMix64 / Fibonacci-hashing golden-ratio multiplier (`2^64 / φ`).
///
/// Well-mixed multiplicative scatter for hashing guest VAs into chain-table
/// slots; the odd, evenly-distributed bits avoid low-bit clustering.
pub(super) const GOLDEN_RATIO_64: u64 = 0x9E37_79B9_7F4A_7C15;

/// Hash a guest VA into a chain-table slot.
#[inline]
pub(super) fn chain_hash(va: u64) -> usize {
    let h = va.wrapping_mul(GOLDEN_RATIO_64);
    (h as usize) & (CHAIN_SLOTS - 1)
}

/// Bytes per [`ChainSlot`] — the stride of both the host linear probe and the
/// emitted inline probe.
pub(super) const CHAIN_SLOT_BYTES: i64 = 16;

/// log2([`CHAIN_SLOT_BYTES`]) — the shift folding the slot stride into the
/// emitted index arithmetic.
pub(super) const CHAIN_SLOT_BYTES_SHIFT: u32 = 4;

/// Byte-offset mask the emitted probe applies to `va * GOLDEN`:
/// `((CHAIN_SLOTS - 1) << CHAIN_SLOT_BYTES_SHIFT)`.
///
/// [`chain_hash`] keeps the **low** `log2(CHAIN_SLOTS)` bits of the
/// golden-ratio product (unlike [`refill_slot`], which harvests the high bits),
/// so the emitted index is a left shift by [`CHAIN_SLOT_BYTES_SHIFT`] whose
/// discarded overflow is exactly what the mask removes: `band_imm(ishl_imm(h,
/// 4), CHAIN_OFFSET_MASK)` is `chain_hash(va) * CHAIN_SLOT_BYTES`.
pub(super) const CHAIN_OFFSET_MASK: i64 = ((CHAIN_SLOTS as i64) - 1) << CHAIN_SLOT_BYTES_SHIFT;

/// Byte offset of `va`'s **first** chain-table slot, relative to
/// `JitCtx::chain_slots`.
///
/// A chain site's target VA is a compile-time constant (a static edge's
/// `BlockTerm` carries a literal), so the hash collapses at compile time and the
/// emitted hop bakes this offset as an immediate. That is what makes the inline
/// probe two loads and two compares with **no hash arithmetic in emitted code**:
/// the multiply, shift and mask that [`chain_hash`] performs are paid once, by
/// the compiler, and the offset reaches the probe as an `iadd` immediate.
///
/// The identity `chain_slot_offset(va) / CHAIN_SLOT_BYTES == chain_hash(va)`
/// is what keeps the emitted probe and the host insert/lookup
/// ([`chain_table_insert`], `wie_jit_chain_lookup`, `trampolines::chain_lookup`)
/// agreeing forever; `chain_slot_offsets_match_chain_hash` in
/// `tests/chain_tests.rs` pins it.
#[inline]
pub(super) fn chain_slot_offset(va: u64) -> i64 {
    i64::try_from(chain_hash(va))
        .unwrap_or(0)
        .saturating_mul(CHAIN_SLOT_BYTES)
}

/// Byte offset of the **second** slot `va`'s linear probe would visit — the
/// emitted probe's last inline step before the host helper.
///
/// `(i + 1) & (CHAIN_SLOTS - 1)` is exactly the step
/// [`chain_table_insert`] / `wie_jit_chain_lookup` take, so the two inline
/// probes cover probe lengths 1 and 2 of the same walk rather than probing
/// unrelated slots.
#[inline]
pub(super) fn chain_slot_offset_next(va: u64) -> i64 {
    i64::try_from((chain_hash(va) + 1) & (CHAIN_SLOTS - 1))
        .unwrap_or(0)
        .saturating_mul(CHAIN_SLOT_BYTES)
}

/// Host-side index of `page_key`'s [`RefillSlot`] — the arithmetic the emitted
/// probe computes as `band_imm(ushr_imm(key * GOLDEN, 51), REFILL_OFFSET_MASK)`.
///
/// Same multiply-shift idiom as [`chain_hash`]: take the *top* bits of the
/// golden-ratio product.
///
/// # Why the low bits of a VA cannot be the index
///
/// Two independent reasons, and either one alone is disqualifying:
///
/// 1. **The low 12 bits of a VA are structurally zero for a page key.** A page
///    key is `addr >> 12`, so indexing with `page_key & 255` would be indexing
///    with bits 12..20 of the address — the *page number within a 1 MiB
///    window*. Guest working sets are exactly the case where those bits repeat:
///    a stack, a heap block and a frame buffer allocated in the same 1 MiB
///    would take turns on the same 256-slot region only if their *alignment*
///    agreed, but consecutive pages of one buffer would map to consecutive
///    slots — so a 64 KiB buffer walked page by page (16 pages) would evict the
///    other 240 slots' worth of nothing and hit every time, while a real
///    collision (two buffers whose 1 MiB offsets agree mod 256 pages) is
///    systematic rather than accidental. Low-bit indexing does not scatter; it
///    partitions by address, which is the opposite of what a cache wants.
/// 2. **Multiplicative hashing needs the high bits anyway.** The low bits of
///    `k * GOLDEN` carry no information about the *page identity* beyond the
///    low bits of `k` (modular multiplication is a permutation of the low
///    bits: `(k * G) mod 2^n` depends only on `k mod 2^n`). The avalanche that
///    makes two nearby pages land in different slots is in the top bits; that
///    is what running the product through a 56-bit shift harvests.
///
/// The scatter is evaluated per memory operand by emitted code, so there is no
/// memoisation: `refill_slot` is the host mirror used by the install side and
/// is tested to agree with the emitted immediate arithmetic.
#[inline]
pub(super) fn refill_slot(page_key: u64) -> usize {
    let h = page_key.wrapping_mul(GOLDEN_RATIO_64);
    usize::try_from(h >> REFILL_SHIFT).unwrap_or(0)
}

/// Insert or update a compiled block in the open-addressing chain table.
pub(super) fn chain_table_insert(chain_slots: &mut [ChainSlot], va: u64, fn_ptr: u64) {
    if va == 0 || fn_ptr == 0 {
        return;
    }
    let mut i = chain_hash(va);
    for _ in 0..CHAIN_SLOTS {
        let slot = chain_slots[i].va;
        if slot == 0 || slot == va {
            chain_slots[i].va = va;
            chain_slots[i].fn_ptr = fn_ptr;
            return;
        }
        i = (i + 1) & (CHAIN_SLOTS - 1);
    }
    // Table full: overwrite hashed slot.
    let i = chain_hash(va);
    chain_slots[i].va = va;
    chain_slots[i].fn_ptr = fn_ptr;
}

/// Clear all chain-table entries (cache invalidation).
pub(super) fn chain_table_clear(chain_slots: &mut [ChainSlot]) {
    for s in chain_slots.iter_mut() {
        *s = ChainSlot::empty();
    }
}

mod analysis;
mod emit;
pub(crate) mod err;

/// MemFlags valid for `bitcast`: endianness only — the verifier rejects
/// notrap/aligned/alias-region bits on a pure register reinterpretation.
pub(super) fn bitcast_flags(
    _f: cranelift_codegen::ir::MemFlagsData,
) -> cranelift_codegen::ir::MemFlagsData {
    let mut f = cranelift_codegen::ir::MemFlagsData::new();
    f.set_endianness(cranelift_codegen::ir::Endianness::Little);
    f
}
mod flags;
mod gpr;
mod insn;
mod mem;
pub(crate) mod opclass;
mod region;
mod region_emit;
mod site_homes;
use site_homes::SiteHomes;
mod sse;
mod sse_fp;
mod string;
mod tlb;

#[cfg(test)]
mod dyn_call_tests;
#[cfg(test)]
mod opclass_tests;
#[cfg(test)]
mod poison_tests;
#[cfg(test)]
mod region_tests;

use analysis::{
    analyze_def_xmm, analyze_live_gprs, analyze_live_xmm, block_has_fp, block_has_mem,
    block_has_string, block_needs_flags, flags_live_in, load_xmm_pair,
};
use emit::{
    MemEnv, SuperStack, TripCounter, emit_block_wide_stack_guard, emit_body_and_term,
    term_chain_targets,
};
use flags::{FlagState, flag_bit, iconst_u64, mask_width, packed_word, select_flag};
use gpr::{
    bool_to_i64, effective_addr, flag_set, indirect_branch_target, mark_dirty, op_width_bits,
    read_op_mem, reg_index, sext_to_i64, write_gpr, write_op_mem,
};
use insn::{PendingFlags, ShiftKind, flush_pending_deferred};
use mem::{attach_homes, block_homes, call_load, call_store, hoist_pin_slot, hoist_refill};

pub(super) use gpr::wie_div64;
pub(super) use mem::{
    wie_jit_chain_lookup, wie_jit_host_span, wie_jit_load, wie_jit_store, wie_jit_string,
};
/// Region compilation's entry point — the one thing `jit::pipeline` calls.
///
/// `region::form_loop_region` and `region_emit::compile_region` stay private to
/// this module tree: the caller gets a `CompiledBlock` or a `None` that means
/// "compile a single block as before", and never sees a `LoopRegion`.
pub(super) use region_emit::try_compile_region;
pub(super) use sse::{wie_sse_int_binop, wie_sse_pshufb_hi, wie_sse_pshufb_lo, wie_sse_shift};
pub(super) use sse_fp::{
    wie_f32_binop, wie_f64_binop, wie_sse_cvt, wie_sse_fp_binop, wie_sse_fp_unop,
};
pub(crate) use tlb::refill_clear;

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
pub(super) trait ChainLookup {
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
pub(super) fn compile_block(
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
        let rflags_ptr = bcx.ins().iadd_imm(ctx_ptr, i64::from(OFF_RFLAGS));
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
                let p = bcx.ins().iadd_imm(ctx_ptr, off);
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
                let p = bcx.ins().iadd_imm(ctx_ptr, off);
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
        bcx.finalize();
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
pub(super) fn dump_ir_if_requested(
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
pub(super) fn dump_asm_if_requested(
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
pub(super) fn dump_map_if_requested(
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

#[derive(Clone, Copy)]
pub(super) enum SseBit {
    Xor,
    And,
    Or,
    Andn,
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_term(
    bcx: &mut FunctionBuilder<'_>,
    term: BlockTerm,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
    term_ip: u64,
    term_instr: Option<&Instruction>,
) -> Result<Value, LowerError> {
    match term {
        BlockTerm::Jmp { target } => Ok(iconst_u64(bcx, target)),
        // Deliberately not lowered here. `emit_body_and_term`'s jcc arm ignores
        // this function's result and calls `lower_jcc_chain`, which builds the
        // two exit edges and derives the condition once; returning
        // `select(cond, taken, not_taken)` here as well meant deriving the
        // condition a second time for a RIP that nothing read.
        BlockTerm::Jcc { .. } => Err(LowerError::verifier(
            "internal: a jcc terminator's rip is built by `lower_jcc_chain`",
        )),
        BlockTerm::Call { target, return_ip } => {
            // push return_ip; exit at target (RSP updated).
            let ret = iconst_u64(bcx, return_ip);
            let rsp = gpr[4];
            let new_rsp = bcx.ins().iadd_imm(rsp, -8);
            call_store(bcx, mem, gpr, rflags, new_rsp, 8, ret, term_ip)?;
            gpr[4] = new_rsp;
            mark_dirty(dirty, 4);
            Ok(iconst_u64(bcx, target))
        }
        BlockTerm::CallDyn { return_ip } => {
            // `call r/m64`: read the target from its operand, then push the
            // return address — operand first, because `call [rsp+…]` addresses
            // through the *pre-push* RSP (Intel SDM, and the interpreter's
            // `exec_call` says so explicitly).
            let instr = term_instr.ok_or_else(|| {
                LowerError::verifier("internal: dynamic call without its instruction")
            })?;
            let target = indirect_branch_target(bcx, instr, gpr, mem, term_ip)?;
            let ret = iconst_u64(bcx, return_ip);
            let new_rsp = bcx.ins().iadd_imm(gpr[4], -8);
            call_store(bcx, mem, gpr, rflags, new_rsp, 8, ret, term_ip)?;
            gpr[4] = new_rsp;
            mark_dirty(dirty, 4);
            Ok(target)
        }
        BlockTerm::Ret => {
            let rsp = gpr[4];
            let ret = call_load(bcx, mem, gpr, rflags, rsp, 8, term_ip)?;
            gpr[4] = bcx.ins().iadd_imm(rsp, 8);
            mark_dirty(dirty, 4);
            Ok(ret)
        }
    }
}

/// Map jcc / cmov / setcc mnemonics to shared condition evaluation.
pub(super) fn flag_cond(
    bcx: &mut FunctionBuilder<'_>,
    rflags: Value,
    m: Mnemonic,
) -> Result<Value, LowerError> {
    let zf = flag_set(bcx, rflags, Rflags::ZF);
    let cf = flag_set(bcx, rflags, Rflags::CF);
    let sf = flag_set(bcx, rflags, Rflags::SF);
    let of = flag_set(bcx, rflags, Rflags::OF);
    let pf = flag_set(bcx, rflags, Rflags::PF);
    let zf1 = bool_to_i64(bcx, zf);
    let cf1 = bool_to_i64(bcx, cf);
    let sf1 = bool_to_i64(bcx, sf);
    let of1 = bool_to_i64(bcx, of);
    let pf1 = bool_to_i64(bcx, pf);
    cond_from_bits(bcx, m, zf1, cf1, sf1, of1, pf1)
}

/// SSA path: the condition for `jcc`/`cmov`/`setcc` read straight off the
/// [`FlagState`] i1 lanes.
///
/// **Only the flags the mnemonic names are read, and every op stays on i1.**
/// It used to widen all five flags to 0/1 I64 lanes (`bool_to_i64` is a `select`
/// each), negate all five (`bxor` with 1), evaluate the condition, and re-narrow
/// it with `icmp ne 0`: ~26 CLIF ops per consumer, of which at most three are
/// read. At `opt_level = none` every one of those is a real host instruction —
/// which is why it was counted rather than assumed. DOOM Retro's hottest block
/// (`0x140066570`, 25 instructions, `je` terminator) paid for that condition
/// *twice*: once here via `lower_term`, which built an exit RIP the jcc arm then
/// discarded, and once in `lower_jcc_chain` for the actual branch.
///
/// The boolean is identical to [`cond_from_bits`]: same truth table, one written
/// over widened I64 lanes (the packed path that `WIE_JIT_SSA_FLAGS=0` selects,
/// via [`flag_cond`]) and this one over the raw i1s.
pub(super) fn flag_cond_fs(
    bcx: &mut FunctionBuilder<'_>,
    fs: &FlagState,
    m: Mnemonic,
) -> Result<Value, LowerError> {
    // `jp`/`jnp` and the `setp`/`cmovp` family are the only *hot-path* readers of
    // PF, so those two arms go through `pf_value`, which emits the deferred
    // parity ladder here instead of at the writer. Nothing else in the condition
    // set touches PF.
    Ok(match m {
        // ZF alone, and its complement. Note `not_i1`, not `bnot`: Cranelift's
        // `bnot` is a *bitwise* NOT, so `bnot(1i8)` is `0xFE`, which is still
        // non-zero and therefore still "true" as a select/brif condition.
        Mnemonic::Je | Mnemonic::Cmove | Mnemonic::Sete => fs.zf,
        Mnemonic::Jne | Mnemonic::Cmovne | Mnemonic::Setne => not_i1(bcx, fs.zf),
        // CF alone, and its complement.
        Mnemonic::Jb | Mnemonic::Cmovb | Mnemonic::Setb => fs.cf,
        Mnemonic::Jae | Mnemonic::Cmovae | Mnemonic::Setae => not_i1(bcx, fs.cf),
        // CF | ZF, and its complement !CF & !ZF.
        Mnemonic::Jbe | Mnemonic::Cmovbe | Mnemonic::Setbe => bcx.ins().bor(fs.cf, fs.zf),
        Mnemonic::Ja | Mnemonic::Cmova | Mnemonic::Seta => {
            let ncf = not_i1(bcx, fs.cf);
            let nzf = not_i1(bcx, fs.zf);
            bcx.ins().band(ncf, nzf)
        }
        // SF != OF is "less than" for a signed compare; ZF decides equality.
        Mnemonic::Jg | Mnemonic::Cmovg | Mnemonic::Setg => {
            let eq = bcx.ins().icmp(IntCC::Equal, fs.sf, fs.of);
            let nzf = not_i1(bcx, fs.zf);
            bcx.ins().band(nzf, eq)
        }
        Mnemonic::Jge | Mnemonic::Cmovge | Mnemonic::Setge => {
            bcx.ins().icmp(IntCC::Equal, fs.sf, fs.of)
        }
        Mnemonic::Jl | Mnemonic::Cmovl | Mnemonic::Setl => {
            bcx.ins().icmp(IntCC::NotEqual, fs.sf, fs.of)
        }
        Mnemonic::Jle | Mnemonic::Cmovle | Mnemonic::Setle => {
            let ne = bcx.ins().icmp(IntCC::NotEqual, fs.sf, fs.of);
            bcx.ins().bor(fs.zf, ne)
        }
        // OF / SF / PF, each with its negation.
        Mnemonic::Jo | Mnemonic::Cmovo | Mnemonic::Seto => fs.of,
        Mnemonic::Jno | Mnemonic::Cmovno | Mnemonic::Setno => not_i1(bcx, fs.of),
        Mnemonic::Js | Mnemonic::Cmovs | Mnemonic::Sets => fs.sf,
        Mnemonic::Jns | Mnemonic::Cmovns | Mnemonic::Setns => not_i1(bcx, fs.sf),
        Mnemonic::Jp | Mnemonic::Cmovp | Mnemonic::Setp => fs.pf_value(bcx),
        Mnemonic::Jnp | Mnemonic::Cmovnp | Mnemonic::Setnp => {
            let pf = fs.pf_value(bcx);
            not_i1(bcx, pf)
        }
        _ => return Err(LowerError::form("condition_mnemonic")),
    })
}

/// Boolean NOT of a Cranelift `i1`/`I8` flag lane: `0` → `1`, `1` → `0`.
///
/// `bnot` is the wrong tool here — it is a *bitwise* complement, so `bnot(1i8)`
/// is `0xFE`, which a `select`/`brif` condition still reads as true. `x == 0`
/// is one instruction and is exactly the boolean negation.
fn not_i1(bcx: &mut FunctionBuilder<'_>, v: Value) -> Value {
    bcx.ins().icmp_imm(IntCC::Equal, v, 0)
}

/// Shared jcc/cmov/setcc condition over the five flag bits as I64 values.
fn cond_from_bits(
    bcx: &mut FunctionBuilder<'_>,
    m: Mnemonic,
    zf1: Value,
    cf1: Value,
    sf1: Value,
    of1: Value,
    pf1: Value,
) -> Result<Value, LowerError> {
    let zero = iconst_u64(bcx, 0);
    let one = iconst_u64(bcx, 1);
    let not_zf = bcx.ins().bxor(zf1, one);
    let not_cf = bcx.ins().bxor(cf1, one);
    let not_of = bcx.ins().bxor(of1, one);
    let not_sf = bcx.ins().bxor(sf1, one);
    let not_pf = bcx.ins().bxor(pf1, one);

    let cond_i64 = match m {
        Mnemonic::Je | Mnemonic::Cmove | Mnemonic::Sete => zf1,
        Mnemonic::Jne | Mnemonic::Cmovne | Mnemonic::Setne => not_zf,
        Mnemonic::Ja | Mnemonic::Cmova | Mnemonic::Seta => bcx.ins().band(not_cf, not_zf),
        Mnemonic::Jae | Mnemonic::Cmovae | Mnemonic::Setae => not_cf,
        Mnemonic::Jb | Mnemonic::Cmovb | Mnemonic::Setb => cf1,
        Mnemonic::Jbe | Mnemonic::Cmovbe | Mnemonic::Setbe => bcx.ins().bor(cf1, zf1),
        Mnemonic::Jg | Mnemonic::Cmovg | Mnemonic::Setg => {
            let eq = bcx.ins().icmp(IntCC::Equal, sf1, of1);
            let eq1 = bool_to_i64(bcx, eq);
            bcx.ins().band(not_zf, eq1)
        }
        Mnemonic::Jge | Mnemonic::Cmovge | Mnemonic::Setge => {
            let eq = bcx.ins().icmp(IntCC::Equal, sf1, of1);
            bool_to_i64(bcx, eq)
        }
        Mnemonic::Jl | Mnemonic::Cmovl | Mnemonic::Setl => {
            let ne = bcx.ins().icmp(IntCC::NotEqual, sf1, of1);
            bool_to_i64(bcx, ne)
        }
        Mnemonic::Jle | Mnemonic::Cmovle | Mnemonic::Setle => {
            let ne = bcx.ins().icmp(IntCC::NotEqual, sf1, of1);
            let ne1 = bool_to_i64(bcx, ne);
            bcx.ins().bor(zf1, ne1)
        }
        Mnemonic::Jo | Mnemonic::Cmovo | Mnemonic::Seto => of1,
        Mnemonic::Jno | Mnemonic::Cmovno | Mnemonic::Setno => not_of,
        Mnemonic::Js | Mnemonic::Cmovs | Mnemonic::Sets => sf1,
        Mnemonic::Jns | Mnemonic::Cmovns | Mnemonic::Setns => not_sf,
        Mnemonic::Jp | Mnemonic::Cmovp | Mnemonic::Setp => pf1,
        Mnemonic::Jnp | Mnemonic::Cmovnp | Mnemonic::Setnp => not_pf,
        _ => return Err(LowerError::form("condition_mnemonic")),
    };
    Ok(bcx.ins().icmp(IntCC::NotEqual, cond_i64, zero))
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_cmov(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    flag_state: Option<&FlagState>,
    mem: &mut MemEnv,
    m: Mnemonic,
) -> Result<(), LowerError> {
    let cond = match flag_state {
        Some(fs) => flag_cond_fs(bcx, fs, m)?,
        None => flag_cond(bcx, rflags, m)?,
    };
    let src = read_op_mem(bcx, instr, 1, gpr, rflags, mem)?;
    let reg = instr.op_register(0);
    let idx = reg_index(reg)?;
    // Simulate both outcomes in temp slots. Not taken still writes the
    // destination to itself, which clears the upper half of a 32-bit register.
    let kept = gpr::read_gpr(gpr, reg)?;
    let mut gpr_t = *gpr;
    let mut gpr_f = *gpr;
    let mut dirty_t = [false; 16];
    write_gpr(bcx, &mut gpr_t, &mut dirty_t, reg, src)?;
    write_gpr(bcx, &mut gpr_f, &mut dirty_t, reg, kept)?;
    gpr[idx] = bcx.ins().select(cond, gpr_t[idx], gpr_f[idx]);
    mark_dirty(dirty, idx);
    Ok(())
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_setcc(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    flag_state: Option<&FlagState>,
    mem: &mut MemEnv,
    m: Mnemonic,
) -> Result<(), LowerError> {
    let cond = match flag_state {
        Some(fs) => flag_cond_fs(bcx, fs, m)?,
        None => flag_cond(bcx, rflags, m)?,
    };
    let one = iconst_u64(bcx, 1);
    let zero = iconst_u64(bcx, 0);
    let val = bcx.ins().select(cond, one, zero);
    match instr.op0_kind() {
        OpKind::Register => write_gpr(bcx, gpr, dirty, instr.op_register(0), val),
        OpKind::Memory => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            call_store(bcx, mem, gpr, rflags, addr, 1, val, instr.ip())
        }
        _ => Err(LowerError::form("setcc_form")),
    }
}

/// Compute shift result now; pack flags lazily via [`PendingFlags::Shift`].
// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_shift_lazy(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
    mem: &mut MemEnv,
    kind: ShiftKind,
) -> Result<(), LowerError> {
    // Prior ALU flags go into the SSA state, **not** into the carrier: the shift
    // reads the flags it preserves (`fs.cf` for Rcl/Rcr, `fs.of` when
    // `count_mod != 1`) as `i1`s from `FlagState`, and the only other consumer of
    // `*rflags` here is the fault edge of a *memory* operand read below, which
    // hands out whatever word was last materialised — the same fidelity every
    // other mid-block fault edge already has.
    //
    // This was the eager `flush_pending`, and it is the 39-instruction pack
    // measured at `0x17bb480fc-0x17bb48194` in SDL2's scaled-blit block: the
    // `add` before a `shr` was packed into the word, and the only reader of that
    // word was the next writer's clear-flag mask, which clears exactly the bits
    // it had just inserted. Removing it moves the pack to the block's exit edge
    // (`emit_body_and_term`), where it belongs.
    flush_pending_deferred(bcx, rflags, pending, flag_state);

    // A **memory** operand read below has a fault edge, and that edge hands the
    // guest its architectural flags — so it is the one place in this instruction
    // that needs the word. It pays for it only when the shape can fault there:
    // a register-operand shift (the hot shape, and every shift in the blit
    // block) leaves `*rflags` as the last materialised word and builds nothing.
    let fault_word = if matches!(instr.op_kind(0), OpKind::Memory)
        || matches!(instr.op_kind(1), OpKind::Memory)
    {
        packed_word(bcx, flag_state.as_ref(), *rflags)
    } else {
        *rflags
    };
    let bits = op_width_bits(instr, 0)?;
    // Left to the interpreter: rotates through carry, and a narrow rotate that
    // may come round to where it started, which still writes `CF`.
    if matches!(kind, ShiftKind::Rcl | ShiftKind::Rcr) {
        return Err(LowerError::form("rotate_through_carry"));
    }
    if matches!(kind, ShiftKind::Rol | ShiftKind::Ror) && bits < 32 {
        let full_turn = match instr.op1_kind() {
            OpKind::Register => true,
            _ => {
                let count = instr.immediate(1) & 0x1f;
                count != 0 && count.is_multiple_of(u64::from(bits))
            }
        };
        if full_turn {
            return Err(LowerError::form("rotate_full_turn"));
        }
    }
    let dst_raw = read_op_mem(bcx, instr, 0, gpr, fault_word, mem)?;
    let dst = mask_width(bcx, dst_raw, bits);
    let count_raw = read_op_mem(bcx, instr, 1, gpr, fault_word, mem)?;
    // x86 takes six count bits for a 64-bit operand and five otherwise. Only
    // rotates then reduce by the operand width.
    let count_mask = iconst_u64(bcx, if bits >= 64 { 0x3f } else { 0x1f });
    let count_masked = bcx.ins().band(count_raw, count_mask);
    let bits_v = iconst_u64(bcx, u64::from(bits));
    let plain_shift = matches!(kind, ShiftKind::Shl | ShiftKind::Shr | ShiftKind::Sar);
    let count_mod = if bits >= 64 || plain_shift {
        count_masked
    } else {
        bcx.ins().urem(count_masked, bits_v)
    };
    let is_zero = bcx.ins().icmp_imm(IntCC::Equal, count_mod, 0);

    let result_raw = match kind {
        ShiftKind::Shl => bcx.ins().ishl(dst, count_mod),
        ShiftKind::Shr => bcx.ins().ushr(dst, count_mod),
        ShiftKind::Sar => {
            let signed = sext_to_i64(bcx, dst, bits);
            bcx.ins().sshr(signed, count_mod)
        }
        ShiftKind::Rol => {
            let left = bcx.ins().ishl(dst, count_mod);
            let right_amt = bcx.ins().isub(bits_v, count_mod);
            let right = bcx.ins().ushr(dst, right_amt);
            bcx.ins().bor(left, right)
        }
        ShiftKind::Ror => {
            let right = bcx.ins().ushr(dst, count_mod);
            let left_amt = bcx.ins().isub(bits_v, count_mod);
            let left = bcx.ins().ishl(dst, left_amt);
            bcx.ins().bor(left, right)
        }
        ShiftKind::Rcl => {
            // Rcl: CF into LSB, shift left by count, MSB into CF
            let cf_val = if let Some(fs) = flag_state.as_ref() {
                select_flag(bcx, fs.cf, Rflags::CF)
            } else {
                flag_bit(bcx, *rflags, Rflags::CF)
            };
            let left = bcx.ins().ishl(dst, count_mod);
            let right_amt = bcx.ins().isub(bits_v, count_mod);
            let right = bcx.ins().ushr(dst, right_amt);
            let cf_shift = bcx.ins().ishl(cf_val, right_amt);
            let tmp = bcx.ins().bor(left, right);
            bcx.ins().bor(tmp, cf_shift)
        }
        ShiftKind::Rcr => {
            // Rcr: CF into MSB, shift right by count
            let cf_val = if let Some(fs) = flag_state.as_ref() {
                select_flag(bcx, fs.cf, Rflags::CF)
            } else {
                flag_bit(bcx, *rflags, Rflags::CF)
            };
            let right = bcx.ins().ushr(dst, count_mod);
            let left_amt = bcx.ins().isub(bits_v, count_mod);
            let left = bcx.ins().ishl(dst, left_amt);
            let cf_shift = bcx.ins().ishl(cf_val, left_amt);
            let tmp = bcx.ins().bor(left, right);
            bcx.ins().bor(tmp, cf_shift)
        }
    };
    let result = mask_width(bcx, result_raw, bits);
    let final_res = bcx.ins().select(is_zero, dst, result);
    write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, final_res, bits)?;

    // Defer flag packing; materialize_shift_flags keeps old rflags when count_mod==0.
    *pending = PendingFlags::Shift {
        kind,
        dst,
        res: result,
        count_mod,
        bits,
    };
    Ok(())
}

#[cfg(test)]
mod mem_fault_race_tests;
