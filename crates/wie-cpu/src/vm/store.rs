//! The units this process has translated, for every vCPU to place.
//!
//! Each vCPU runs its own code cache, and most of what one translates another
//! one translated before, or this one did before its cache recycled the words.
//! A [`Template`] is a unit that names no vCPU, no guest process and no cache
//! position, so placing it again costs a copy. Guest processes share the store
//! too: they run the same images at the same addresses, and one that has other
//! code at an address finds that out by the comparison below.
//!
//! # A stored unit is only a guess
//!
//! Nothing invalidates an entry when its guest bytes change: it is keyed by an
//! address and keeps the bytes it was decoded from, and the vCPU that wants it
//! compares those with the ones the guest has now, after marking their pages as
//! code (`VmCpu::recall`). So a hit rests on the argument a translation rests
//! on, and also holds for a write no fault reports. A mismatch is a miss.
//!
//! The same argument covers a unit an earlier run left on disk ([`file`]).

mod file;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use foldhash::HashMap;
use smallvec::SmallVec;

use crate::a64::{Constant, Source, Unit};
use crate::mem::PAGE_SIZE;
use file::{UnitFile, Writer};

/// Threads translate at once during start-up, each holding one shard for a map
/// access and nothing more.
const SHARDS: usize = 64;
/// Bytes of templates kept, at most (and one unit per half shard).
const MOST_BYTES: usize = 256 << 20;
/// Bytes in the newer half of one shard before it becomes the older half.
const HALF_BYTES: usize = MOST_BYTES / SHARDS / 2;
/// New units worth writing the file again for: about 0.1 s of translation.
const WORTH_SAVING: usize = 2000;
/// How long after the start the file is written, if it is worth it. The wait
/// doubles with each time it was, up to [`LAST_SAVE`].
const FIRST_SAVE: Duration = Duration::from_secs(10);
const LAST_SAVE: Duration = Duration::from_secs(640);

/// A unit any vCPU can place.
pub(super) struct Template {
    entry: u64,
    words: Box<[u32]>,
    /// Guest address as an offset from `entry`, and the word it starts at.
    entries: Box<[(i32, u32)]>,
    span: (u64, u64),
    stubs: Box<[(u64, usize)]>,
    slot_words: SmallVec<[(usize, Constant); 2]>,
    source: Source,
    /// Decoded from a mapped PE image, which the next run maps again. What a
    /// guest JIT wrote is worth nothing then.
    image: bool,
    /// It is in the file, so the store may forget it.
    saved: AtomicBool,
}

impl Template {
    /// `unit`, translated by [`crate::a64::translate_shared`] from `entry`.
    /// `None` when an address is too far from `entry` to be one of its unit's.
    pub(super) fn new(entry: u64, mut unit: Unit) -> Option<Self> {
        debug_assert!(unit.cross_sites.is_empty());
        let entries = unit
            .entries
            .iter()
            .map(|&(ip, word)| {
                let offset = i32::try_from(ip.wrapping_sub(entry).cast_signed()).ok()?;
                Some((offset, u32::try_from(word).ok()?))
            })
            .collect::<Option<_>>()?;
        unit.source.shrink();
        Some(Self {
            entry,
            words: unit.code.into(),
            entries,
            span: unit.span,
            stubs: unit.patch_sites.into_vec().into(),
            slot_words: unit.slot_words,
            source: unit.source,
            image: false,
            saved: AtomicBool::new(false),
        })
    }

    /// `unit`, whose words are numbered from word `at` of a cache.
    #[cfg(test)]
    pub(super) fn at(at: usize, mut unit: Unit) -> Self {
        for (_, word) in unit.entries.iter_mut().chain(&mut unit.patch_sites) {
            *word -= at;
        }
        unit.cross_sites.clear();
        let entry = unit.entries.first().map_or(0, |&(ip, _)| ip);
        Self::new(entry, unit).expect("in range")
    }

    /// Lets the unit go to disk if `is_image` says that the guest range its
    /// bytes lie in is one PE image.
    pub(super) fn mark_image(&mut self, is_image: impl FnOnce(u64, u64) -> bool) {
        let (runs, _) = self.source.parts();
        let first = runs.iter().map(|&(at, _)| at).min();
        let end = runs.iter().map(|&(at, len)| at.saturating_add(len.into()));
        self.image = first
            .zip(end.max())
            .is_some_and(|(first, end)| is_image(first, end));
    }

    /// Whether the next save has to write it.
    fn is_news(&self) -> bool {
        self.image && !self.saved.load(Ordering::Relaxed)
    }

    pub(super) fn code(&self) -> &[u32] {
        &self.words
    }

    /// The constants that belong to the vCPU: word, and value for one that has
    /// its lookup table and its `ymm` page at these addresses.
    pub(super) fn constants(
        &self,
        table: u64,
        ymm_hi: u64,
    ) -> impl Iterator<Item = (usize, u64)> + '_ {
        self.slot_words.iter().map(move |&(word, constant)| {
            let value = match constant {
                Constant::Table => table,
                Constant::YmmHi => ymm_hi,
                Constant::Value(value) => value,
            };
            (word, value)
        })
    }

    /// The guest bytes it was decoded from, `[first, end)`: [`Unit::span`].
    pub(super) fn span(&self) -> (u64, u64) {
        self.span
    }

    /// Guest instructions it translated.
    pub(super) fn instructions(&self) -> usize {
        self.entries.len()
    }

    /// Guest address and first word of every instruction, for a unit at word
    /// `at` of the cache.
    pub(super) fn entries(&self, at: usize) -> impl Iterator<Item = (u64, usize)> + '_ {
        self.entries
            .iter()
            .map(move |&(offset, word)| (self.ip(offset), at + word as usize))
    }

    /// Target and word of every lookup stub, for a unit at word `at`.
    pub(super) fn stubs(&self, at: usize) -> impl Iterator<Item = (u64, usize)> + '_ {
        self.stubs.iter().map(move |&(ip, stub)| (ip, at + stub))
    }

    /// The instruction that `word` belongs to, and the first of its words. Of
    /// two at one word (a `nop` has none of its own), the one at the higher
    /// address.
    pub(super) fn origin(&self, word: usize) -> Option<(usize, u64)> {
        self.entries
            .iter()
            .filter(|&&(_, first)| first as usize <= word)
            .max_by_key(|&&(offset, first)| (first, offset))
            .map(|&(offset, first)| (first as usize, self.ip(offset)))
    }

    fn ip(&self, offset: i32) -> u64 {
        self.entry.wrapping_add_signed(i64::from(offset))
    }

    /// The unit at word `at` of a cache whose vCPU has its lookup table and its
    /// `ymm` page at these addresses, as the translator would have made it.
    #[cfg(test)]
    fn place(&self, at: usize, table: u64, ymm_hi: u64) -> Unit {
        debug_assert!(at.is_multiple_of(2), "the pool is aligned to the unit");
        let mut code = self.words.to_vec();
        for (word, value) in self.constants(table, ymm_hi) {
            if let Some(slot) = code.get_mut(word..word + 2) {
                slot.copy_from_slice(&[value as u32, (value >> 32) as u32]);
            }
        }
        Unit {
            code,
            entries: self.entries(at).collect(),
            span: self.span,
            patch_sites: self.stubs(at).collect(),
            ..Unit::default()
        }
    }

    /// Whether the guest has the bytes this was decoded from. `same` is asked
    /// about each piece, none of which crosses a page.
    pub(super) fn matches<E>(
        &self,
        mut same: impl FnMut(u64, &[u8]) -> Result<bool, E>,
    ) -> Result<bool, E> {
        for (mut at, mut run) in self.source.runs() {
            while !run.is_empty() {
                let left = (PAGE_SIZE - at % PAGE_SIZE) as usize;
                let (piece, rest) = run.split_at(left.min(run.len()));
                if !same(at, piece)? {
                    return Ok(false);
                }
                (at, run) = (at.wrapping_add(piece.len() as u64), rest);
            }
        }
        Ok(true)
    }

    fn footprint(&self) -> usize {
        size_of::<Self>()
            + size_of_val(&*self.words)
            + size_of_val(&*self.entries)
            + size_of_val(&*self.stubs)
            + self.source.footprint()
    }
}

type Units = HashMap<u64, Arc<Template>>;

/// Two halves instead of a list in order of use: a unit found in the older one
/// moves to the newer one, and a full newer half replaces the older one.
#[derive(Default)]
struct Shard {
    newer: Units,
    newer_bytes: usize,
    older: Units,
}

impl Shard {
    /// Returns the units that fell out, for the caller to free unlocked.
    fn insert(&mut self, entry: u64, unit: Arc<Template>) -> Units {
        self.newer_bytes += unit.footprint();
        if let Some(old) = self.newer.insert(entry, unit) {
            self.newer_bytes -= old.footprint();
        }
        if self.newer_bytes <= HALF_BYTES {
            return Units::default();
        }
        self.newer_bytes = 0;
        std::mem::replace(&mut self.older, std::mem::take(&mut self.newer))
    }
}

/// Templates by entry address.
pub(super) struct TranslationStore {
    shards: [Mutex<Shard>; SHARDS],
    /// What earlier runs of the program translated, once
    /// [`Self::keep_in`] named the file.
    saved: RwLock<Option<Arc<UnitFile>>>,
    /// Units of PE images put here since the file was written.
    unsaved: AtomicUsize,
    /// The ones of them that no longer fit in a shard. A launch translates more
    /// than the store holds, and its first units are the next run's first too.
    /// `None` when no file is kept.
    fallen: Mutex<Option<Vec<Arc<Template>>>>,
}

impl TranslationStore {
    /// The one store of the process.
    pub(super) fn shared() -> &'static Self {
        static STORE: LazyLock<TranslationStore> = LazyLock::new(TranslationStore::new);
        &STORE
    }

    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::default()),
            saved: RwLock::default(),
            unsaved: AtomicUsize::new(0),
            fallen: Mutex::new(None),
        }
    }

    fn shard(&self, entry: u64) -> &Mutex<Shard> {
        // The top six bits of a multiplicative hash.
        &self.shards[(entry.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize]
    }

    /// The unit last translated at `entry`, whatever the guest has there now.
    pub(super) fn get(&self, entry: u64) -> Option<Arc<Template>> {
        let found = {
            let mut shard = crate::lock::lock_unpoisoned(self.shard(entry));
            if let Some(unit) = shard.newer.get(&entry) {
                return Some(Arc::clone(unit));
            }
            shard.older.remove(&entry)
        };
        let found = found.or_else(|| Some(Arc::new(self.file()?.get(entry)?)))?;
        self.insert(entry, &found);
        Some(found)
    }

    fn insert(&self, entry: u64, unit: &Arc<Template>) {
        let out = crate::lock::lock_unpoisoned(self.shard(entry)).insert(entry, Arc::clone(unit));
        if out.is_empty() {
            return;
        }
        if let Some(fallen) = crate::lock::lock_unpoisoned(&self.fallen).as_mut() {
            fallen.extend(out.into_values().filter(|unit| unit.is_news()));
        }
    }

    fn file(&self) -> Option<Arc<UnitFile>> {
        let saved = self.saved.read();
        saved
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn open(&self, path: &Path, writer: Writer) {
        let file = UnitFile::open(path, writer).map(Arc::new);
        let mut saved = self
            .saved
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *saved = file;
    }

    /// Start from the units in the file at `path`, and keep writing the new
    /// ones there while the process runs.
    pub(super) fn keep_in(&'static self, path: PathBuf) -> std::io::Result<()> {
        let Some(writer) = Writer::this() else {
            return Ok(());
        };
        self.open(&path, writer);
        *crate::lock::lock_unpoisoned(&self.fallen) = Some(Vec::new());
        let _detached = std::thread::Builder::new()
            .name("wie-units".to_owned())
            .spawn(move || {
                if let Some(file) = self.file() {
                    file.read_ahead();
                }
                super::hv::run_in_background();
                let mut wait = FIRST_SAVE;
                loop {
                    std::thread::sleep(wait);
                    if self.unsaved.load(Ordering::Relaxed) < WORTH_SAVING {
                        continue;
                    }
                    if let Err(error) = self.save(&path, writer) {
                        tracing::warn!("cannot save translations to {}: {error}", path.display());
                    }
                    wait = (wait * 2).min(LAST_SAVE);
                }
            })?;
        Ok(())
    }

    /// Add the units of PE images that are new to the file at `path`, and go on
    /// from that file.
    fn save(&self, path: &Path, writer: Writer) -> std::io::Result<()> {
        self.unsaved.store(0, Ordering::Relaxed);
        // Oldest first: the last one collected for an entry is the one to write.
        let mut news: HashMap<u64, Arc<Template>> = HashMap::default();
        if let Some(fallen) = crate::lock::lock_unpoisoned(&self.fallen).as_mut() {
            news.extend(fallen.drain(..).map(|unit| (unit.entry, unit)));
        }
        for shard in &self.shards {
            let shard = crate::lock::lock_unpoisoned(shard);
            for (&entry, unit) in shard.older.iter().chain(&shard.newer) {
                if unit.is_news() {
                    let _older = news.insert(entry, Arc::clone(unit));
                }
            }
        }
        let units: Vec<Arc<Template>> = news.into_values().collect();
        file::write(path, writer, &units, self.file().as_deref())?;
        for unit in &units {
            unit.saved.store(true, Ordering::Relaxed);
        }
        self.open(path, writer);
        Ok(())
    }

    /// Bytes of the units it holds.
    pub(super) fn footprint(&self) -> usize {
        let bytes = |units: &Units| units.values().map(|unit| unit.footprint()).sum::<usize>();
        self.shards
            .iter()
            .map(|shard| {
                let shard = crate::lock::lock_unpoisoned(shard);
                bytes(&shard.newer) + bytes(&shard.older)
            })
            .sum()
    }

    /// Keep `unit` as the one for `entry`, unless its bytes do not decide it.
    pub(super) fn put(&self, entry: u64, unit: &Arc<Template>) {
        if !unit.source.is_complete() {
            return;
        }
        if unit.image {
            let _before = self.unsaved.fetch_add(1, Ordering::Relaxed);
        }
        self.insert(entry, unit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a64::translate_shared;

    pub(super) fn translated(code: &[u8], entry: u64) -> Unit {
        translate_shared(
            &|ip, out| {
                let from = code.get((ip.wrapping_sub(entry)) as usize..).unwrap_or(&[]);
                let got = from.len().min(out.len());
                out[..got].copy_from_slice(&from[..got]);
                got
            },
            entry,
            &|_| false,
        )
        .expect("translates")
    }

    /// The words placed at `at` are the ones the vCPU would have translated
    /// there itself.
    #[test]
    fn a_placed_template_is_the_unit_translated_in_place() {
        // `vaddps ymm0, ymm1, ymm2; call rax; ret`: both per-vCPU constants and
        // a return address in the pool, and no stub, which a shared unit spells
        // differently.
        let code = [0xc5, 0xf4, 0x58, 0xc2, 0xff, 0xd0, 0xc3];
        let (entry, at, table, ymm) = (
            0x14_0000_1000,
            6,
            0xffff_0000_1234_0000,
            0xffff_0000_5678_0000,
        );
        let template = Template::new(entry, translated(&code, entry)).expect("in range");
        assert_eq!(template.slot_words.len(), 2);
        let placed = template.place(at, table, ymm);
        let mut native =
            crate::a64::translate(&code, entry, entry, at, table, ymm, &|_| None).expect("unit");
        native
            .code
            .resize(placed.code.len(), placed.code.last().copied().unwrap_or(0));
        assert_eq!(placed.code, native.code);
        assert_eq!(placed.entries, native.entries);
        assert_eq!(placed.span, native.span);
    }

    /// The stub moves with the unit, so the engine links the word it is at.
    #[test]
    fn a_placed_stub_is_where_its_words_are() {
        // `call +0x100`, whose callee is no part of the unit.
        let code = [0xe8, 0, 1, 0, 0, 0xc3];
        let template = Template::new(0x1000, translated(&code, 0x1000)).expect("in range");
        let (home, moved) = (template.place(0, 0, 0), template.place(6, 0, 0));
        let [(target, stub)] = home.patch_sites[..] else {
            panic!("one stub: {:?}", home.patch_sites);
        };
        assert_eq!(target, 0x1105);
        assert!(stub < home.code.len());
        assert_eq!(moved.patch_sites[..], [(target, stub + 6)]);
    }

    #[test]
    fn a_template_compares_every_byte_page_by_page() {
        let entry = 0x1fff;
        // `mov eax, 1; ret` across a page edge.
        let code = [0xb8, 1, 0, 0, 0, 0xc3];
        let template = Template::new(entry, translated(&code, entry)).expect("in range");
        for changed in 0..=code.len() {
            let mut now = code.to_vec();
            if let Some(byte) = now.get_mut(changed) {
                *byte ^= 1;
            }
            let same = template.matches(|at, piece| {
                assert_eq!(at >> 12, (at + piece.len() as u64 - 1) >> 12);
                let from = (at - entry) as usize;
                Ok::<_, ()>(now[from..from + piece.len()] == *piece)
            });
            assert_eq!(same, Ok(changed == code.len()), "byte {changed}");
        }
    }

    #[test]
    fn an_undecodable_unit_is_not_kept() {
        let store = TranslationStore::new();
        // `06` is no instruction in 64-bit mode.
        let unit = Template::new(0x1000, translated(&[0x06], 0x1000)).expect("in range");
        store.put(0x1000, &Arc::new(unit));
        assert!(store.get(0x1000).is_none());
    }

    /// Another process starts with the units of PE images and with nothing a
    /// guest JIT wrote, and saving again loses none of them.
    #[test]
    fn a_saved_store_hands_on_image_code_only() {
        let writer = Writer::this().expect("a linked executable has a UUID");
        let path = std::env::temp_dir().join(format!("wie-store-{}", std::process::id()));
        let put = |store: &TranslationStore, entry: u64, image: bool| {
            let mut unit = Template::new(entry, translated(&[0xc3], entry)).expect("in range");
            unit.mark_image(|first, end| {
                assert_eq!((first, end), (entry, entry + 1));
                image
            });
            store.put(entry, &Arc::new(unit));
        };
        let first = TranslationStore::new();
        put(&first, 0x1000, true);
        put(&first, 0x2000, false);
        assert_eq!(first.unsaved.load(Ordering::Relaxed), 1);
        first.save(&path, writer).expect("save");
        assert_eq!(first.unsaved.load(Ordering::Relaxed), 0);

        let second = TranslationStore::new();
        second.open(&path, writer);
        put(&second, 0x3000, true);
        second.save(&path, writer).expect("save");

        let third = TranslationStore::new();
        third.open(&path, writer);
        *crate::lock::lock_unpoisoned(&third.fallen) = Some(Vec::new());
        let has = [0x1000, 0x2000, 0x3000].map(|entry| third.get(entry).is_some());
        assert_eq!(has, [true, false, true]);
        assert_eq!(
            third.unsaved.load(Ordering::Relaxed),
            0,
            "loading is not news"
        );

        // A unit that falls out of its shard before the file is written is in it
        // all the same.
        put(&third, 0x4000, true);
        let here = third.shard(0x4000);
        for entry in (0x5000..)
            .filter(|&entry| std::ptr::eq(third.shard(entry), here))
            .take(2)
        {
            crate::lock::lock_unpoisoned(here).newer_bytes = HALF_BYTES;
            put(&third, entry, false);
        }
        let fallen = || {
            let fallen = crate::lock::lock_unpoisoned(&third.fallen);
            fallen.as_ref().map(Vec::len)
        };
        assert_eq!(fallen(), Some(1));
        third.save(&path, writer).expect("save");
        assert_eq!(fallen(), Some(0));
        assert!(third.get(0x4000).is_some());
        std::fs::remove_file(path).expect("clean up");
    }

    #[test]
    fn a_shard_keeps_what_is_used_within_its_bound() {
        let mut shard = Shard::default();
        let unit = Arc::new(Template::new(0, translated(&[0xc3], 0)).expect("in range"));
        let fits = HALF_BYTES / unit.footprint();
        for entry in 0..=fits as u64 {
            shard.insert(entry, Arc::clone(&unit));
        }
        assert_eq!(shard.older.len(), fits + 1, "the full half was retired");
        assert_eq!((shard.newer.len(), shard.newer_bytes), (0, 0));
        // The same entry again and again is one unit's worth of memory.
        for _ in 0..3 {
            shard.insert(7, Arc::clone(&unit));
        }
        assert_eq!(shard.newer_bytes, unit.footprint());
    }
}
