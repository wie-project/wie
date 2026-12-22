//! The Hypervisor.framework backend: a VM that runs translated guest code at
//! EL1, and the memory hand-off that lets the rest of the crate reach the same
//! pages.
//!
//! - [`hv`] is the machine: VM, vCPU, vectors, stage-1 tables, registers.
//! - [`space`] is the one VM a process gets, and the guest-physical span each
//!   guest session occupies inside it (a child process shares the parent's).
//! - [`Mirror`] is what makes [`crate::GuestMemory`] the memory authority,
//!   by projecting its pages into stage 1 with their real protections.
//! - [`VmCpu`] is the [`crate::CpuEngine`] over both: translated code runs in
//!   the VM, and anything the translator refuses is one iced step on the same
//!   memory.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod addresses;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cache;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod codemap;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod counters;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod cpu_engine;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hot;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hv;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod lists;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod mirror;
mod report;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod space;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod store;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use cpu_engine::VmCpu;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use hot::{HotUnits, LegEnd, Legs};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use hv::{Exit, Parked, Registers, Vm, VmShared};
/// The VM's vCPU budget, process-wide: what a guest thread needs one of, and
/// what a fallback to the interpreter is explained by.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use hv::{live_vcpus, max_vcpus, vcpu_budget};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use mirror::Mirror;
/// Whether the process has a Hypervisor.framework VM at all — what the backend
/// report wants to know when one *session* could not attach.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[must_use]
pub fn machine_opened() -> bool {
    space::machine_opened()
}

/// Bytes the code caches of every guest process take, and bytes of their maps.
#[must_use]
pub fn code_cache_bytes() -> (usize, usize) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return hv::code_cache_bytes();
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    (0, 0)
}

/// Heap bytes of the units kept for every guest process to place.
#[must_use]
pub fn translation_store_bytes() -> usize {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return store::TranslationStore::shared().footprint();
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    0
}

/// Start from the translations an earlier run of the same program left in the
/// file at `path`, and keep it up to date while this process runs. Call it once,
/// before the first session.
///
/// A file that is missing, damaged, or from another build of WIE counts as
/// empty.
///
/// # Errors
/// The thread that writes the file did not start.
pub fn keep_translations(path: std::path::PathBuf) -> std::io::Result<()> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return store::TranslationStore::shared().keep_in(path);
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        let _ = path;
        Ok(())
    }
}

/// What translating cost each guest session of this process, one line each,
/// guest children included. Empty unless `WIE_RUNTIME_PROFILE` is set.
#[must_use]
pub fn translation_report_lines() -> Vec<String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return counters::report_lines();
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    Vec::new()
}

/// One [`VmCpu`] engine's boundary counters, the shape the `WIE_VM_STATS`
/// exit printout renders. [`crate::CpuEngine::vm_stats`] hands these to the
/// runtime's profile report so a `WIE_RUNTIME_PROFILE` run shows VM work
/// without the separate switch.
///
/// Wall fields (`open_ns`, `run_ns`, …) are per-engine: a merge across the
/// primary and worker engines sums them, and the engines' walls overlap, so a
/// merged total is an upper bound on busy wall — the same convention the
/// runtime's `workers:` line documents for its own sums.
///
/// One field is cheaper gated than the rest: `run_ns` is read around every
/// `hv_vcpu_run` only when `WIE_VM_STATS` is set (the clock read costs a few
/// percent of a run), so without it `run_ns` is 0 while `runs` is still
/// exact. Everything else is measured unconditionally.
#[derive(Debug, Default, Clone, Copy)]
pub struct VmStats {
    /// Host time creating the VM and bringing the vCPU up.
    pub open_ns: u64,
    /// Unit entries from the runtime (one per `run_until_stop` leg).
    pub entries: u64,
    /// `hv_vcpu_run` calls.
    pub runs: u64,
    /// Host time inside `hv_vcpu_run` (guest execution). 0 unless
    /// `WIE_VM_STATS` is set — see the type doc.
    pub run_ns: u64,
    /// Guest code units the cache holds at the end — not the work done: a
    /// recycle or an eviction drops them, where `translations` keeps counting.
    pub units: u64,
    /// Guest code units translated since the engine opened, never reset. The
    /// ratio to `units` is how much re-translation the guest's working set
    /// cost: a thrashing guest translates the same code repeatedly.
    pub translations: u64,
    /// Host time translating.
    pub translate_ns: u64,
    /// Stage-1 syncs (mirror refreshes).
    pub syncs: u64,
    /// Host time syncing.
    pub sync_ns: u64,
    /// Fallback instructions stepped by the interpreter.
    pub steps: u64,
    /// Demand faults stage 1 served.
    pub faults: u64,
    /// Shadow-guard page faults (unmatched `ret` storms).
    pub guard_faults: u64,
    /// `ret` faults through a forged shadow pair.
    pub wild_returns: u64,
    /// Locked read-modify-writes run on the host for a misaligned operand.
    pub rmw_emulated: u64,
    /// Guest instructions retired — an upper bound: a whole entered unit is
    /// charged at every unit entry.
    pub instructions: u64,
    /// Waits for words of the code cache to come free.
    pub evictions: u64,
    /// Words a vCPU fetched before a peer had written them, and fetched again.
    pub early_fetches: u64,
    /// Slice deadlines that ran out mid-run ([`Vm::arm_slice`]): a guest run
    /// cut before its own exit so budgets, SIGINT and profilers get their
    /// turn. One per engine; merged sums overlap like the walls do.
    pub slices: u64,
}

impl VmStats {
    /// Fold another engine's snapshot in. Counters sum; per-engine walls
    /// overlap, so the merged wall fields are an upper bound (see the type
    /// doc).
    pub fn merge(&mut self, other: &Self) {
        self.open_ns = self.open_ns.saturating_add(other.open_ns);
        self.entries = self.entries.saturating_add(other.entries);
        self.runs = self.runs.saturating_add(other.runs);
        self.run_ns = self.run_ns.saturating_add(other.run_ns);
        self.units = self.units.saturating_add(other.units);
        self.translations = self.translations.saturating_add(other.translations);
        self.translate_ns = self.translate_ns.saturating_add(other.translate_ns);
        self.syncs = self.syncs.saturating_add(other.syncs);
        self.sync_ns = self.sync_ns.saturating_add(other.sync_ns);
        self.steps = self.steps.saturating_add(other.steps);
        self.faults = self.faults.saturating_add(other.faults);
        self.guard_faults = self.guard_faults.saturating_add(other.guard_faults);
        self.wild_returns = self.wild_returns.saturating_add(other.wild_returns);
        self.rmw_emulated = self.rmw_emulated.saturating_add(other.rmw_emulated);
        self.instructions = self.instructions.saturating_add(other.instructions);
        self.evictions = self.evictions.saturating_add(other.evictions);
        self.early_fetches = self.early_fetches.saturating_add(other.early_fetches);
        self.slices = self.slices.saturating_add(other.slices);
    }
}
