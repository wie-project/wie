//! What a [`VmCpu`] prints when it goes away: the `WIE_VM_STATS` summary.
//!
//! A separate module from [`crate::vm::cpu_engine`] only to keep that file
//! under the source cap; the impl is the engine's own `Drop`, so the counters
//! it reads are declared there and reached through `pub(crate)`.

use super::cpu_engine::{VmCpu, stats};

impl Drop for VmCpu {
    fn drop(&mut self) {
        if !stats() {
            return;
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        let cost = &self.vm.cost;
        eprintln!(
            "[vm] open {:.2} ms; {} entries; {} runs {:.2} ms; {} units {:.2} ms; {} syncs {:.2} ms; {} steps; {} faults ({} shadow-guard, {} wild-ret); {} locked rmw emulated; {} slices",
            ms(cost.open_ns),
            self.entries,
            cost.runs,
            ms(cost.run_ns),
            self.units,
            ms(self.translate_ns),
            self.syncs,
            ms(self.sync_ns),
            self.steps,
            self.faults,
            self.guard_faults,
            self.wild_returns,
            self.rmw_emulated,
            self.slices
        );
        self.legs.report();
        if let Some(stops) = self.hot_stops.as_ref() {
            stops.report(12);
        }
        // Upper bound: a whole entered unit per unit entry. Runs is the vCPU's
        // own run count, so the quotient is the per-run instruction estimate
        // the profiles were missing.
        eprintln!(
            "[vm] ~{} guest instructions (~{:.1}/run, entered-unit estimate)",
            self.instructions,
            self.instructions as f64 / cost.runs.max(1) as f64
        );
        if let Some(hot) = self.hot.as_ref() {
            hot.report(16);
        }
        if self.evictions > 0 {
            eprintln!(
                "[vm] {} cache evictions ({} units translated, {} resident), {} words in the cache at the end",
                self.evictions,
                self.translations,
                self.map.resident(),
                self.map.words()
            );
        }
        if self.unsupported.is_empty() {
            return;
        }
        let mut list: Vec<(&String, &u64)> = self.unsupported.iter().collect();
        list.sort_by_key(|&(_, &count)| std::cmp::Reverse(count));
        let total: u64 = self.unsupported.values().sum();
        let top: Vec<String> = list
            .iter()
            .take(30)
            .map(|(name, count)| format!("{name}={count}"))
            .collect();
        eprintln!("[vm] {total} fallback instructions: {}", top.join(" "));
    }
}
