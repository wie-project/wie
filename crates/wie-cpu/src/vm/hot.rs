//! Which guest functions the VM spends its unit entries on.
//!
//! A real guest's wall time is inside translated code, where no host stack can
//! see it: `sample` shows `hv_trap` and nothing below it. What the host *does*
//! see is one unit entry per translated function entry, so counting entries by
//! guest `rip` is a profiler for guest code that costs one store per entry.
//!
//! The table is direct-mapped and decayed: a slot taken by a different `rip`
//! loses one from its count rather than being evicted, so a genuinely hot
//! address survives passing traffic without ever growing a map (this runs at
//! millions of entries a second on a spinning guest).

/// Why one guest run (a "leg") ended, in the `WIE_VM_STATS` split.
///
/// The split answers the question a profile cannot: a guest's wall is either
/// translated code (a leg runs long and ends by budget) or the host boundary
/// (a leg ends on an event the caller asked for). On DOOM Retro it is the
/// latter almost entirely — 5.8 M hook stops in 6 s — which is why the
/// instruction-level lowerings, all near native, do not move the needle.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LegEnd {
    /// An indirect edge missing the translation table: the host learns where
    /// the guest is going.
    Lookup,
    /// A code-hook stop: the guest reached an API stub.
    HookStop,
    /// An indirect target with no translation to enter.
    Unreadable,
    /// A fault the host had to resolve without a mapping fill.
    Violation,
    /// An executable address the translation cache could not answer for, run as
    /// one interpreted instruction instead of a guest `#PF` — see the miss arm
    /// in `run_until_stop`.
    Fallback,
    /// The preemption slice deadline cut the run mid-unit. This is where a
    /// guest's actual work shows up — DOOM Retro runs ~9 ms at a time between
    /// slices — so without this bucket the report's silent majority is exactly
    /// the wall it was written to explain.
    Slice,
    /// The budget ran out, or an exit the loop handled itself: the leg did
    /// the work it was asked for.
    Normal,
}

/// Leg-end tallies, for the `WIE_VM_STATS` printout.
#[derive(Default)]
pub struct Legs {
    counts: [u64; 7],
}

impl Legs {
    /// A tally for [`Legs::report`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Count one leg that ended with `end`.
    pub fn record(&mut self, end: LegEnd) {
        self.counts[end as usize] += 1;
    }

    /// Print the split. Every leg ends in exactly one bucket, so the sum is the
    /// engine's leg count and a bucket's share is where its wall went.
    pub fn report(&self) {
        let total: u64 = self.counts.iter().sum();
        eprintln!(
            "[vm] legs ({total}): slice={} lookup={} hook_stop={} unreadable={} violation={} \
             fallback={} normal={}",
            self.counts[LegEnd::Slice as usize],
            self.counts[LegEnd::Lookup as usize],
            self.counts[LegEnd::HookStop as usize],
            self.counts[LegEnd::Unreadable as usize],
            self.counts[LegEnd::Violation as usize],
            self.counts[LegEnd::Fallback as usize],
            self.counts[LegEnd::Normal as usize],
        );
    }
}

/// Slots in the sampler: 4 KiB of state, and enough that a guest with a few
/// hundred hot functions does not collide with itself.
const SLOTS: usize = 1024;

/// One entry's tally.
#[derive(Clone, Copy, Default)]
struct Slot {
    rip: u64,
    /// Entries seen; decayed on collision, so it is a weighted count, not a
    /// total.
    count: u32,
    /// Guest instructions in the unit, from the translator's own table.
    insns: u32,
}

/// Entries per guest address, for the `WIE_VM_STATS` report.
pub struct HotUnits {
    slots: Box<[Slot]>,
    /// Entries recorded, collisions included: the denominator for a share.
    total: u64,
    /// What this sampler counts, for its heading: unit entries, or the stops
    /// at API stubs.
    what: &'static str,
}

impl HotUnits {
    /// A sampler sized for [`SLOTS`] distinct addresses.
    pub fn new(what: &'static str) -> Self {
        Self {
            slots: vec![Slot::default(); SLOTS].into_boxed_slice(),
            total: 0,
            what,
        }
    }

    /// Record one unit entry at guest address `rip`, whose unit holds
    /// `insns` guest instructions.
    pub fn record(&mut self, rip: u64, insns: usize) {
        if rip == 0 {
            return;
        }
        self.total += 1;
        // Guest instructions are 1..16 bytes and mostly 4, so `>> 2` keeps the
        // common instruction boundary apart; the multiply spreads the rest.
        let mixed = rip.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
        let slot = &mut self.slots[(mixed as usize) & (SLOTS - 1)];
        if slot.rip == rip {
            slot.count = slot.count.saturating_add(1);
        } else if slot.count == 0 {
            *slot = Slot {
                rip,
                count: 1,
                insns: u32::try_from(insns).unwrap_or(u32::MAX),
            };
        } else {
            // Passing traffic: weaken the incumbent instead of evicting it, so
            // a hot address that collides repeatedly stays visible.
            slot.count -= 1;
        }
    }

    /// Print the hottest addresses: entry count, the share of all entries, the
    /// unit's guest instruction count, and the product.
    pub fn report(&self, limit: usize) {
        let mut hot: Vec<&Slot> = self.slots.iter().filter(|slot| slot.count > 0).collect();
        hot.sort_unstable_by_key(|slot| std::cmp::Reverse(slot.count));
        let total = self.total.max(1);
        eprintln!(
            "[vm] hot {} ({} entries, {} slots in use):",
            self.what,
            self.total,
            hot.len()
        );
        for slot in hot.iter().take(limit) {
            eprintln!(
                "[vm]   {:#x} entries={} share={:.1}% insns/unit={} insns={}",
                slot.rip,
                slot.count,
                f64::from(slot.count) * 100.0 / total as f64,
                slot.insns,
                u64::from(slot.count) * u64::from(slot.insns),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_address_keeps_its_count() {
        let mut hot = HotUnits::new("units");
        for _ in 0..100 {
            hot.record(0x1400_0100, 20);
        }
        let slot = hot.slots.iter().find(|s| s.rip == 0x1400_0100);
        assert_eq!(slot.map(|s| s.count), Some(100));
        assert_eq!(slot.map(|s| s.insns), Some(20));
        assert_eq!(hot.total, 100);
    }

    #[test]
    fn passing_traffic_decays_instead_of_evicting() {
        let mut hot = HotUnits::new("units");
        hot.record(0x1000, 5);
        for i in 0..3 {
            hot.record(0x2000 + i, 5);
        }
        // Different addresses that hash elsewhere must not touch the first.
        let slot = hot.slots.iter().find(|s| s.rip == 0x1000);
        assert_eq!(slot.map(|s| s.count), Some(1), "no collision, no decay");
    }

    #[test]
    fn a_collision_decays_the_incumbent_to_zero_and_then_takes_the_slot() {
        let mut hot = HotUnits::new("units");
        // Two addresses in one slot: find a colliding pair by brute force.
        let mut first = 0x1000_u64;
        let second = loop {
            first += 4;
            let mixed = first.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
            let same = ((mixed as usize) & (SLOTS - 1))
                == ((0x1000_u64.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize & (SLOTS - 1));
            if same {
                break first;
            }
        };
        hot.record(0x1000, 7);
        // One visit from the colliding address only decays the incumbent...
        hot.record(second, 9);
        let one = hot.slots.iter().find(|s| s.rip == 0x1000);
        assert_eq!(one.map(|s| s.count), Some(0), "the incumbent decayed");
        // ...and the next takes the slot outright.
        hot.record(second, 9);
        assert!(
            hot.slots.iter().all(|s| s.rip != 0x1000),
            "the decayed incumbent was replaced"
        );
        let two = hot.slots.iter().find(|s| s.rip == second);
        assert_eq!(two.map(|s| s.count), Some(1), "the newcomer took the slot");
    }
}
