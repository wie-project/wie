//! One translated unit as a string of bytes, which is also its form on disk.
//!
//! A unit of an earlier run is therefore used where the file is mapped: nothing
//! is decoded or copied, and the kernel can take its memory back at any time.
//!
//! In order: entry address, first and end address of its guest bytes; how many
//! words, instructions, stubs, runs and guest bytes follow; then those. All
//! numbers are little-endian, and nothing is aligned.

use std::ops::Range;
use std::sync::Arc;

use super::file::UnitFile;
use super::ip_offset;
use crate::a64::Unit;

const HEAD_BYTES: usize = 3 * 8 + 5 * 4;

enum Bytes {
    Own(Box<[u8]>),
    /// A part of a mapped file, which stays mapped and unchanged while this is.
    File(Arc<UnitFile>, Range<usize>),
}

pub(super) struct Record {
    bytes: Bytes,
    pub(super) entry: u64,
    pub(super) span: (u64, u64),
    words: usize,
    entries: usize,
    stubs: usize,
    runs: usize,
}

fn low_u32(bytes: &[u8]) -> u32 {
    bytes.first_chunk().map_or(0, |&b| u32::from_le_bytes(b))
}

pub(super) fn low_u64(bytes: &[u8]) -> u64 {
    bytes.first_chunk().map_or(0, |&b| u64::from_le_bytes(b))
}

impl Record {
    /// `unit`, translated from `entry`. `None` when an address is too far from
    /// `entry` to be one of its unit's.
    pub(super) fn new(entry: u64, unit: &Unit) -> Option<Self> {
        let (runs, bytes) = unit.source.parts();
        let mut out = Vec::with_capacity(
            HEAD_BYTES
                + unit.code.len() * 4
                + unit.entries.len() * 8
                + (unit.patch_sites.len() + runs.len()) * 16
                + bytes.len(),
        );
        for number in [entry, unit.span.0, unit.span.1] {
            out.extend_from_slice(&number.to_le_bytes());
        }
        for count in [
            unit.code.len(),
            unit.entries.len(),
            unit.patch_sites.len(),
            runs.len(),
            bytes.len(),
        ] {
            out.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
        }
        out.extend(unit.code.iter().flat_map(|word| word.to_le_bytes()));
        for &(ip, word) in &unit.entries {
            let offset = i32::try_from(ip_offset(ip, entry)).ok()?;
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&u32::try_from(word).ok()?.to_le_bytes());
        }
        for &(ip, stub) in &unit.patch_sites {
            out.extend_from_slice(&ip.to_le_bytes());
            out.extend_from_slice(&(stub as u64).to_le_bytes());
        }
        for &(at, len) in runs {
            out.extend_from_slice(&at.to_le_bytes());
            out.extend_from_slice(&u64::from(len).to_le_bytes());
        }
        out.extend_from_slice(bytes);
        Self::read(Bytes::Own(out.into()))
    }

    /// The record at `range` of `file`.
    pub(super) fn in_file(file: Arc<UnitFile>, range: Range<usize>) -> Option<Self> {
        Self::read(Bytes::File(file, range))
    }

    /// `None` when `bytes` are not as long as their head says.
    fn read(bytes: Bytes) -> Option<Self> {
        let all = bytes.all();
        let head = all.first_chunk::<HEAD_BYTES>()?;
        let count = |index: usize| low_u32(&head[24 + index * 4..]) as usize;
        let [words, entries, stubs, runs, source] = [0, 1, 2, 3, 4].map(count);
        let len = HEAD_BYTES + words * 4 + entries * 8 + (stubs + runs) * 16 + source;
        if all.len() != len {
            return None;
        }
        let record = Self {
            entry: low_u64(head),
            span: (low_u64(&head[8..]), low_u64(&head[16..])),
            words,
            entries,
            stubs,
            runs,
            bytes,
        };
        let covered: u64 = record.runs().map(|(_, len)| len as u64).sum();
        (covered == source as u64).then_some(record)
    }

    pub(super) fn bytes(&self) -> &[u8] {
        self.bytes.all()
    }

    /// Bytes of memory that are its own.
    pub(super) fn heap(&self) -> usize {
        match &self.bytes {
            Bytes::Own(bytes) => bytes.len(),
            Bytes::File(..) => 0,
        }
    }

    /// `count` pieces of `N` bytes from `at` on.
    fn pieces<const N: usize>(&self, at: usize, count: usize) -> &[[u8; N]] {
        let bytes = self.bytes().get(at..at + count * N);
        bytes.unwrap_or(&[]).as_chunks().0
    }

    fn entries_at(&self) -> usize {
        HEAD_BYTES + self.words * 4
    }

    fn stubs_at(&self) -> usize {
        self.entries_at() + self.entries * 8
    }

    fn runs_at(&self) -> usize {
        self.stubs_at() + self.stubs * 16
    }

    /// The machine code, a word each.
    pub(super) fn code(&self) -> &[[u8; 4]] {
        self.pieces(HEAD_BYTES, self.words)
    }

    /// Its instructions, in address order, for [`offset_of`] and [`word_of`].
    pub(super) fn entries(&self) -> &[[u8; 8]] {
        self.pieces(self.entries_at(), self.entries)
    }

    /// Target and word of every lookup stub.
    pub(super) fn stubs(&self) -> impl Iterator<Item = (u64, usize)> + '_ {
        let stubs = self.pieces::<16>(self.stubs_at(), self.stubs);
        stubs
            .iter()
            .map(|stub| (low_u64(stub), low_u64(&stub[8..]) as usize))
    }

    /// Address and length of each run of guest bytes.
    pub(super) fn runs(&self) -> impl Iterator<Item = (u64, usize)> + '_ {
        let runs = self.pieces::<16>(self.runs_at(), self.runs);
        runs.iter()
            .map(|run| (low_u64(run), low_u64(&run[8..]) as usize))
    }

    /// The guest bytes of all runs, one after the other.
    pub(super) fn source(&self) -> &[u8] {
        let at = self.runs_at() + self.runs * 16;
        self.bytes().get(at..).unwrap_or(&[])
    }
}

/// The guest address of an instruction, as an offset from the unit's entry.
pub(super) fn offset_of(entry: &[u8; 8]) -> i32 {
    low_u32(entry).cast_signed()
}

/// The first word of an instruction.
pub(super) fn word_of(entry: &[u8; 8]) -> usize {
    low_u32(&entry[4..]) as usize
}

impl Bytes {
    fn all(&self) -> &[u8] {
        match self {
            Self::Own(bytes) => bytes,
            Self::File(file, range) => file.bytes(range.clone()),
        }
    }
}
