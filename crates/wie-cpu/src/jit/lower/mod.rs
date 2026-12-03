//! Lower pure-GPR (+ simple mem / jcc) blocks to Cranelift IR and finalize host code.
//!
//! The TLB/pin/sticky constants and the `JitCtx` layout live here; the per-block
//! compile entry point is `compile.rs`, the condition helpers `cond.rs`, and the
//! `WIE_JIT_DUMP_*` writers `dump.rs`.

use super::config::JitConfig;
use super::fast_api::LargeFreeList;
use super::gen_tlb::GenTlb;
use super::tier::OptTier;
use crate::mem::GuestMemory;
use cranelift_module::FuncId;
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
/// (`ushr_imm_u` + `band_imm_u`) instead of shift-add-shift. The trailing 8 bytes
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

pub(super) use gpr::wie_div64;
pub(super) use mem::{
    wie_cas128, wie_jit_chain_lookup, wie_jit_host_span, wie_jit_load, wie_jit_store,
    wie_jit_string,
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

mod compile;
mod cond;
mod dump;

pub(super) use compile::{ChainLookup, compile_block};
pub(super) use cond::{
    SseBit, flag_cond, flag_cond_fs, lower_cmov, lower_setcc, lower_shift_lazy, lower_term,
};
pub(super) use dump::{dump_asm_if_requested, dump_ir_if_requested, dump_map_if_requested};

#[cfg(test)]
mod mem_fault_race_tests;
