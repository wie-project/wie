//! Units on disk, for the next run of the same program.
//!
//! One file holds the units of one program: a [`Header`], one record per unit,
//! and rows sorted by entry address that say where each record is. It is mapped
//! and never read as a whole, so a run pays only for the units it asks for.
//!
//! Nothing in the file is trusted. Another build of WIE (its Mach-O UUID) or
//! another CPU makes the whole file a miss, and a record that does not hash to
//! what its row says is a miss too. What is left is a guess like any other
//! stored unit: the bytes it was decoded from are compared with the guest's
//! before its words run (`VmCpu::recall`).
#![expect(unsafe_code, reason = "FFI to libSystem, and a mapped file")]

use std::fs::File;
use std::hash::BuildHasher as _;
use std::io::{self, BufWriter, Seek as _, Write};
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::sync::Arc;

use super::Template;
use crate::a64::{Constant, Source};

const MAGIC: [u8; 8] = *b"WIEUNIT1";
const HEADER_BYTES: usize = 56;
const ROW_BYTES: usize = 32;
/// A file grows by what each run adds. Past this, units of earlier runs that
/// this one did not use are left out.
const MOST_BYTES: u64 = 384 << 20;

/// What wrote a file: the build of WIE, and the CPU family it ran on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Writer {
    build: [u8; 16],
    cpu: u32,
}

impl Writer {
    /// This process. `None` when the executable has no UUID, so that nothing
    /// could tell its files from another build's.
    pub(super) fn this() -> Option<Self> {
        Some(Self {
            build: build_uuid()?,
            cpu: cpu_family(),
        })
    }
}

unsafe extern "C" {
    fn _dyld_get_image_header(index: u32) -> *const u8;
}

/// `LC_UUID` of the main executable, which the linker derives from its content.
fn build_uuid() -> Option<[u8; 16]> {
    const LC_UUID: u32 = 0x1b;
    /// `sizeof(struct mach_header_64)`, and where its `ncmds` is.
    const HEADER: usize = 32;
    const COMMANDS_AT: usize = 16;
    // SAFETY: image 0 is the main executable. dyld keeps its header mapped for
    // the life of the process, followed by `ncmds` load commands. Each starts
    // with its type and its size, and an `LC_UUID` goes on with the 16 bytes.
    unsafe {
        let header = _dyld_get_image_header(0);
        if header.is_null() {
            return None;
        }
        let commands = header.add(COMMANDS_AT).cast::<u32>().read_unaligned();
        let mut at = header.add(HEADER);
        for _ in 0..commands {
            let [command, size] = at.cast::<[u32; 2]>().read_unaligned();
            if command == LC_UUID {
                return Some(at.add(8).cast::<[u8; 16]>().read_unaligned());
            }
            at = at.add(size as usize);
        }
    }
    None
}

fn cpu_family() -> u32 {
    let mut family = 0_u32;
    let mut len = size_of::<u32>();
    // SAFETY: the name is NUL-terminated and `len` is the size of `family`.
    let _status = unsafe {
        libc::sysctlbyname(
            c"hw.cpufamily".as_ptr(),
            (&raw mut family).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    family
}

fn hash(bytes: &[u8]) -> u64 {
    foldhash::quality::FixedState::with_seed(0x5749_4555).hash_one(bytes)
}

/// A file mapped read-only.
struct Mapping {
    at: *const u8,
    len: usize,
}

// SAFETY: the mapping is private and read-only, and lives as long as this.
unsafe impl Send for Mapping {}
// SAFETY: as above.
unsafe impl Sync for Mapping {}

impl Mapping {
    fn new(file: &File) -> Option<Self> {
        let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
        if len < HEADER_BYTES {
            return None;
        }
        // SAFETY: a new private mapping of `len` bytes. Files are replaced by a
        // rename and never written in place, so what is mapped stays whole.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        (at != libc::MAP_FAILED).then_some(Self { at: at.cast(), len })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `new` mapped `len` readable bytes at `at`.
        unsafe { std::slice::from_raw_parts(self.at, self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `new` mapped exactly this, and no borrow outlives `self`.
        let _status = unsafe { libc::munmap(self.at.cast_mut().cast(), self.len) };
    }
}

/// Reads little-endian numbers off the front of a slice.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.bytes(N)?.try_into().ok()
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn many<const N: usize, T, F: Fn(&[u8; N]) -> T>(
        &mut self,
        count: u32,
        read: F,
    ) -> Option<impl Iterator<Item = T> + use<'a, N, T, F>> {
        let bytes = self.bytes((count as usize).checked_mul(N)?)?;
        Some(bytes.as_chunks().0.iter().map(read))
    }
}

fn low_u32(bytes: &[u8]) -> u32 {
    bytes.first_chunk().map_or(0, |&b| u32::from_le_bytes(b))
}

fn low_u64(bytes: &[u8]) -> u64 {
    bytes.first_chunk().map_or(0, |&b| u64::from_le_bytes(b))
}

/// One row: where the record of the unit at `entry` is, and its hash.
#[derive(Clone, Copy)]
struct Row {
    entry: u64,
    at: u64,
    hash: u64,
    len: u64,
}

impl Row {
    fn read(bytes: &[u8; ROW_BYTES]) -> Self {
        Self {
            entry: low_u64(bytes),
            at: low_u64(&bytes[8..]),
            hash: low_u64(&bytes[16..]),
            len: low_u64(&bytes[24..]),
        }
    }

    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        for field in [self.entry, self.at, self.hash, self.len] {
            out.write_all(&field.to_le_bytes())?;
        }
        Ok(())
    }
}

/// The bytes before the header's own hash.
fn header(writer: Writer, rows: u64, rows_at: u64) -> [u8; HEADER_BYTES] {
    let mut out = [0; HEADER_BYTES];
    out[..8].copy_from_slice(&MAGIC);
    out[8..24].copy_from_slice(&writer.build);
    out[24..28].copy_from_slice(&writer.cpu.to_le_bytes());
    out[32..40].copy_from_slice(&rows.to_le_bytes());
    out[40..48].copy_from_slice(&rows_at.to_le_bytes());
    let sum = hash(&out[..48]);
    out[48..].copy_from_slice(&sum.to_le_bytes());
    out
}

/// The units one file holds.
pub(super) struct UnitFile {
    map: Mapping,
    rows: std::ops::Range<usize>,
}

impl UnitFile {
    /// The file at `path`, if `writer` wrote it and it is whole.
    pub(super) fn open(path: &Path, writer: Writer) -> Option<Self> {
        let map = Mapping::new(&File::open(path).ok()?)?;
        let head = map.bytes().first_chunk::<HEADER_BYTES>()?;
        let (count, at) = (low_u64(&head[32..]), low_u64(&head[40..]));
        if *head != header(writer, count, at) {
            return None;
        }
        let at = usize::try_from(at).ok()?;
        let len = usize::try_from(count).ok()?.checked_mul(ROW_BYTES)?;
        let rows = at..at.checked_add(len)?;
        (rows.end == map.len).then_some(Self { map, rows })
    }

    /// Read the whole file, in order. The units a launch asks for are all over
    /// it, and a page at a time is ten times slower when it is not cached.
    pub(super) fn read_ahead(&self) {
        // The smallest page of any Mac.
        for page in self.map.bytes().chunks(0x1000) {
            let _read = std::hint::black_box(page.first().copied());
        }
    }

    fn rows(&self) -> &[[u8; ROW_BYTES]] {
        let rows = self.map.bytes().get(self.rows.clone()).unwrap_or(&[]);
        rows.as_chunks().0
    }

    /// The record of `row`, if it is the one that was written.
    fn record(&self, row: &Row) -> Option<&[u8]> {
        let at = usize::try_from(row.at).ok()?;
        let end = at.checked_add(usize::try_from(row.len).ok()?)?;
        let record = self.map.bytes().get(at..end)?;
        (hash(record) == row.hash).then_some(record)
    }

    /// The unit last saved for `entry`, whatever the guest has there now.
    pub(super) fn get(&self, entry: u64) -> Option<Template> {
        let rows = self.rows();
        let found = rows.binary_search_by_key(&entry, |row| low_u64(row)).ok()?;
        let unit = decode(self.record(&Row::read(rows.get(found)?))?)?;
        (unit.entry == entry).then_some(unit)
    }
}

/// `unit` as a record.
fn encode(unit: &Template, out: &mut Vec<u8>) {
    let (runs, bytes) = unit.source.parts();
    out.clear();
    for number in [unit.entry, unit.span.0, unit.span.1] {
        out.extend_from_slice(&number.to_le_bytes());
    }
    for count in [
        unit.words.len(),
        unit.entries.len(),
        unit.stubs.len(),
        unit.slot_words.len(),
        runs.len(),
        bytes.len(),
    ] {
        out.extend_from_slice(&(count as u32).to_le_bytes());
    }
    out.extend(unit.words.iter().flat_map(|word| word.to_le_bytes()));
    for &(offset, word) in &unit.entries {
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&word.to_le_bytes());
    }
    for &(ip, stub) in &unit.stubs {
        out.extend_from_slice(&ip.to_le_bytes());
        out.extend_from_slice(&(stub as u64).to_le_bytes());
    }
    for &(word, constant) in &unit.slot_words {
        let (kind, value) = match constant {
            Constant::Value(value) => (0, value),
            Constant::Table => (1, 0),
            Constant::YmmHi => (2, 0),
        };
        for number in [word as u64, kind, value] {
            out.extend_from_slice(&number.to_le_bytes());
        }
    }
    for &(at, len) in runs {
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&u64::from(len).to_le_bytes());
    }
    out.extend_from_slice(bytes);
}

fn decode(record: &[u8]) -> Option<Template> {
    let mut from = Reader(record);
    let (entry, first, end) = (from.u64()?, from.u64()?, from.u64()?);
    let words = from.u32()?;
    let entries = from.u32()?;
    let stubs = from.u32()?;
    let slots = from.u32()?;
    let runs = from.u32()?;
    let bytes = from.u32()?;
    Some(Template {
        entry,
        span: (first, end),
        words: from.many(words, |b: &[u8; 4]| low_u32(b))?.collect(),
        entries: from
            .many(entries, |b: &[u8; 8]| {
                (low_u32(b).cast_signed(), low_u32(&b[4..]))
            })?
            .collect(),
        stubs: from
            .many(stubs, |b: &[u8; 16]| {
                (low_u64(b), low_u64(&b[8..]) as usize)
            })?
            .collect(),
        slot_words: from
            .many(slots, |b: &[u8; 24]| {
                let constant = match low_u64(&b[8..]) {
                    0 => Constant::Value(low_u64(&b[16..])),
                    1 => Constant::Table,
                    2 => Constant::YmmHi,
                    _ => return None,
                };
                Some((low_u64(b) as usize, constant))
            })?
            .collect::<Option<_>>()?,
        source: Source::from_parts(
            from.many(runs, |b: &[u8; 16]| (low_u64(b), low_u64(&b[8..]) as u32))?
                .collect(),
            from.bytes(bytes as usize)?.to_vec(),
        )?,
        image: true,
        saved: true.into(),
    })
}

/// Replace the file at `path` with `units`, which have no two entries alike,
/// and the units of `old` that they do not replace.
pub(super) fn write(
    path: &Path,
    writer: Writer,
    units: &[Arc<Template>],
    old: Option<&UnitFile>,
) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let written =
        write_to(&temporary, writer, units, old).and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _gone = std::fs::remove_file(&temporary);
    }
    written
}

fn write_to(
    path: &Path,
    writer: Writer,
    units: &[Arc<Template>],
    old: Option<&UnitFile>,
) -> io::Result<()> {
    let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
    out.write_all(&[0; HEADER_BYTES])?;
    let mut at = HEADER_BYTES as u64;
    let mut rows = Vec::with_capacity(units.len());
    let mut add = |entry: u64, record: &[u8], hash: u64| -> io::Result<u64> {
        let len = record.len() as u64;
        out.write_all(record)?;
        rows.push(Row {
            entry,
            at,
            hash,
            len,
        });
        at += len;
        Ok(at)
    };
    let mut record = Vec::new();
    let mut size = 0;
    for unit in units {
        encode(unit, &mut record);
        size = add(unit.entry, &record, hash(&record))?;
    }
    let used: foldhash::HashSet<u64> = units.iter().map(|unit| unit.entry).collect();
    for row in old.map_or(&[][..], UnitFile::rows).iter().map(Row::read) {
        if size + row.len > MOST_BYTES {
            break;
        }
        if !used.contains(&row.entry)
            && let Some(record) = old.and_then(|old| old.record(&row))
        {
            size = add(row.entry, record, row.hash)?;
        }
    }
    rows.sort_unstable_by_key(|row| row.entry);
    for row in &rows {
        row.write(&mut out)?;
    }
    let mut file = out.into_inner()?;
    file.rewind()?;
    file.write_all(&header(writer, rows.len() as u64, at))
}

#[cfg(test)]
mod tests {
    use super::super::tests::translated;
    use super::*;

    const WRITER: Writer = Writer {
        build: [7; 16],
        cpu: 3,
    };
    /// `vaddps ymm0, ymm1, ymm2; call +0x100; ret`: a per-vCPU constant and a
    /// stub.
    const CODE: [u8; 10] = [0xc5, 0xf4, 0x58, 0xc2, 0xe8, 0, 1, 0, 0, 0xc3];

    fn unit(entry: u64) -> Arc<Template> {
        Arc::new(Template::new(entry, translated(&CODE, entry)).expect("in range"))
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("wie-units-{}-{name}", std::process::id()))
    }

    fn record(unit: &Template) -> Vec<u8> {
        let mut out = Vec::new();
        encode(unit, &mut out);
        out
    }

    #[test]
    fn a_unit_comes_back_as_it_was_written() {
        let path = scratch("round-trip");
        let (low, high) = (unit(0x1000), unit(0x7fff_0000_1000));
        assert!(!low.slot_words.is_empty() && !low.stubs.is_empty());
        write(&path, WRITER, &[Arc::clone(&high), Arc::clone(&low)], None).expect("write");
        let file = UnitFile::open(&path, WRITER).expect("open");
        for unit in [&low, &high] {
            let back = file.get(unit.entry).expect("found");
            assert_eq!(record(&back), record(unit));
        }
        assert!(file.get(0x1001).is_none());
        std::fs::remove_file(path).expect("clean up");
    }

    /// A second run adds its units to the ones already there, and replaces the
    /// ones it translated again.
    #[test]
    fn writing_keeps_the_units_of_the_old_file() {
        let path = scratch("merge");
        write(&path, WRITER, &[unit(0x1000), unit(0x2000)], None).expect("write");
        let old = UnitFile::open(&path, WRITER).expect("open");
        let entry = 0x2000;
        let changed = Template::new(entry, translated(&[0xc3], entry)).expect("in range");
        let new = [Arc::new(changed), unit(0x3000)];
        write(&path, WRITER, &new, Some(&old)).expect("write");
        let file = UnitFile::open(&path, WRITER).expect("open");
        assert_eq!(file.rows().len(), 3);
        for unit in [&unit(0x1000), &new[0], &new[1]] {
            let back = file.get(unit.entry).expect("found");
            assert_eq!(record(&back), record(unit));
        }
        std::fs::remove_file(path).expect("clean up");
    }

    /// Whatever byte is wrong, and wherever the file ends, the answer is a miss
    /// or the unit that was written: never another one, and never a crash.
    #[test]
    fn a_damaged_file_is_a_miss() {
        let path = scratch("damage");
        let unit = unit(0x1000);
        write(&path, WRITER, &[Arc::clone(&unit)], None).expect("write");
        let whole = std::fs::read(&path).expect("read");
        let read = |bytes: &[u8]| {
            std::fs::write(&path, bytes).expect("write");
            UnitFile::open(&path, WRITER).and_then(|file| file.get(0x1000))
        };
        for at in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[at] ^= 0x10;
            assert!(read(&bytes).is_none(), "byte {at}");
        }
        for len in 0..whole.len() {
            assert!(read(&whole[..len]).is_none(), "cut to {len}");
        }
        assert!(read(&whole).is_some());
        std::fs::remove_file(path).expect("clean up");
    }

    #[test]
    fn a_file_of_another_build_or_cpu_is_a_miss() {
        let path = scratch("writer");
        write(&path, WRITER, &[unit(0x1000)], None).expect("write");
        let mut build = WRITER;
        build.build[15] ^= 1;
        assert!(UnitFile::open(&path, build).is_none());
        assert!(UnitFile::open(&path, Writer { cpu: 4, ..WRITER }).is_none());
        assert!(UnitFile::open(&path, WRITER).is_some());
        std::fs::remove_file(path).expect("clean up");
    }

    #[test]
    fn this_build_has_an_identity() {
        let this = Writer::this().expect("a linked executable has a UUID");
        assert_ne!(this.build, [0; 16]);
        assert_ne!(this.cpu, 0);
        assert_eq!(Writer::this(), Some(this));
    }
}
