//! Large PE images laid out as they are in memory, one file per image.
//!
//! A section's place in a PE file and its place in memory differ by less than a
//! host page, so an image cannot be mapped from its own file: it is copied, once
//! per guest process. For an Electron app that is seven copies of 228 MB, nearly
//! all of it never written. A file with the bytes already in place can be mapped
//! privately instead: the processes share the pages, which belong to the page
//! cache, and one that writes (an import address, a relocation) gets its own copy
//! of that page.
//!
//! The first process to load an image writes the file, which takes no longer than
//! the copy. Later runs check it whole before they use it; one that is damaged, or
//! that is not about the program file as it is now, is written again. DLLs gain as
//! much: an app brings 100 MB of them, and each guest process loads its own.

use crate::image_file::{FileVersion, ImageFile, READ_UP_TO};
use std::fs::File;
use std::hash::BuildHasher as _;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

const MAGIC: u64 = u64::from_le_bytes(*b"WIEIMG01");
/// What follows the image: the numbers of [`trailer`].
const TRAILER_BYTES: usize = 64;
/// Threads that check a file, and the least that is worth one.
const CHECKERS: usize = 8;
const LEAST_PART: usize = 4 << 20;

/// Images by the version of their file; `None` for one that cannot be kept.
type Known = foldhash::HashMap<FileVersion, Option<Arc<File>>>;

/// The directory, once [`keep_in`] named one, and what is known of its files.
static KEPT: Mutex<Option<(PathBuf, Known)>> = Mutex::new(None);

/// Use and add to the laid-out images in `dir`. Without this call every image is
/// copied.
pub fn keep_in(dir: PathBuf) {
    *KEPT.lock().unwrap_or_else(PoisonError::into_inner) = Some((dir, Known::default()));
}

/// The laid-out form of the PE `file`, read from `path`, whose image is `size`
/// bytes. `None` when there is none to use: the file is small, or could not be
/// written.
///
/// The caller maps it privately: the pages are those of every other process.
#[must_use]
pub fn find(path: &Path, file: &ImageFile, size: usize) -> Option<Arc<File>> {
    let ImageFile::Mapped { version, .. } = file else {
        return None;
    };
    if version.bytes <= READ_UP_TO {
        return None;
    }
    // Held while the file is written: whoever waits wants the same one.
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let (dir, known) = kept.as_mut()?;
    if let Some(answer) = known.get(version) {
        return answer.clone();
    }
    let at = dir.join(file_name(path));
    let found = open(&at, version, size).or_else(|| match write(&at, file, size) {
        Ok(written) => Some(written),
        Err(error) => {
            tracing::warn!("no laid-out image at {}: {error:#}", at.display());
            None
        }
    });
    let found = found.map(Arc::new);
    let _new = known.insert(*version, found.clone());
    found
}

fn file_name(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let hash = foldhash::quality::FixedState::default().hash_one(path);
    format!("{stem}-{hash:016x}.image")
}

/// The numbers that end the file of an image of `len` bytes hashing to `sum`.
fn trailer(version: &FileVersion, len: u64, sum: u64) -> [u8; TRAILER_BYTES] {
    let FileVersion {
        inode,
        bytes,
        modified,
        changed,
    } = *version;
    let mut out = [0; TRAILER_BYTES];
    let numbers = [MAGIC, inode, bytes, modified, changed, len, sum, 0];
    for (slot, number) in out.as_chunks_mut::<8>().0.iter_mut().zip(numbers) {
        *slot = number.to_le_bytes();
    }
    out
}

/// The hash of an image, over as many threads as make it unnoticeable.
fn hash(image: &[u8]) -> u64 {
    let hasher = &foldhash::quality::FixedState::with_seed(MAGIC);
    let part = image.len().div_ceil(CHECKERS).max(LEAST_PART);
    std::thread::scope(|scope| {
        let parts: Vec<_> = image
            .chunks(part)
            .map(|part| scope.spawn(move || hasher.hash_one(part)))
            .collect();
        // A checker that died makes the hash wrong, which is a miss.
        let sums: Vec<u64> = parts
            .into_iter()
            .map(|part| part.join().unwrap_or(0))
            .collect();
        hasher.hash_one(sums)
    })
}

/// The file at `path`, if it is the whole image of that `version`.
fn open(path: &Path, version: &FileVersion, size: usize) -> Option<File> {
    let file = File::open(path).ok()?;
    let len = u64::try_from(size).ok()?;
    if file.metadata().ok()?.len() != len.checked_add(TRAILER_BYTES as u64)? {
        return None;
    }
    let map = crate::image_file::map_file(&file).ok()?;
    let (image, end) = map.split_at_checked(size)?;
    if *end != trailer(version, len, hash(image)) {
        return None;
    }
    // What was used longest ago is deleted first.
    let _marked = file.set_modified(SystemTime::now());
    Some(file)
}

/// Lay the image of `file` out in a new file at `path`.
fn write(path: &Path, file: &ImageFile, size: usize) -> anyhow::Result<File> {
    let ImageFile::Mapped {
        file: source,
        version,
        bytes,
    } = file
    else {
        anyhow::bail!("not a file");
    };
    let pe = goblin::pe::PE::parse(bytes)?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let out = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)?;
    let written = (|| {
        let len = u64::try_from(size)?;
        out.set_len(len)?;
        wie_pe::write_image(&pe, bytes, 0, &mut |at, part| {
            // An image that does not fit its own size is not worth keeping.
            let end = at.checked_add(u64::try_from(part.len())?);
            anyhow::ensure!(end.is_some_and(|end| end <= len), "section past the image");
            Ok(out.write_all_at(part, at)?)
        })?;
        let sum = hash(&crate::image_file::map_file(&out)?);
        anyhow::ensure!(
            FileVersion::of(source)? == *version,
            "the program file changed"
        );
        // Not synced: what a crash loses, the check of the next run finds.
        out.write_all_at(&trailer(version, len, sum), len)?;
        Ok(std::fs::rename(&temporary, path)?)
    })();
    if written.is_err() {
        let _gone: io::Result<()> = std::fs::remove_file(&temporary);
    }
    written.map(|()| out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wie-image-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("directory");
        dir
    }

    /// A program file of more than one section, large enough to be mapped.
    fn program(dir: &Path) -> (PathBuf, Arc<ImageFile>) {
        let path = dir.join("program.exe");
        let mut bytes = crate::clr::synthetic::native_image();
        bytes.resize(3 << 20, 0x5A);
        std::fs::write(&path, bytes).expect("program");
        let file = ImageFile::open(&path).expect("open");
        assert!(matches!(file, ImageFile::Mapped { .. }));
        (path, Arc::new(file))
    }

    fn version(file: &ImageFile) -> FileVersion {
        match file {
            ImageFile::Mapped { version, .. } => *version,
            ImageFile::Owned(_) => unreachable!("mapped"),
        }
    }

    #[test]
    fn a_written_image_is_what_the_loader_writes() {
        let dir = directory("written");
        let (_path, file) = program(&dir);
        let pe = goblin::pe::PE::parse(&file).expect("parse");
        let size = wie_pe::pe_identity_from_bytes(Path::new("program.exe"), &file)
            .expect("identity")
            .size_of_image as usize;
        let mut loaded = vec![0_u8; size];
        wie_pe::write_image(&pe, &file, 0, &mut |at, part| {
            let at = usize::try_from(at)?;
            loaded[at..at + part.len()].copy_from_slice(part);
            Ok(())
        })
        .expect("load");

        let at = dir.join("program.image");
        write(&at, &file, size).expect("write");
        let laid_out = open(&at, &version(&file), size).expect("a hit");
        let map = crate::image_file::map_file(&laid_out).expect("map");
        assert!(map[..size] == loaded, "the bytes differ");
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    #[test]
    fn a_damaged_or_outdated_image_is_a_miss() {
        let dir = directory("damaged");
        let (path, file) = program(&dir);
        let size = wie_pe::pe_identity_from_bytes(&path, &file)
            .expect("identity")
            .size_of_image as usize;
        let at = dir.join("program.image");
        write(&at, &file, size).expect("write");
        assert!(open(&at, &version(&file), size).is_some());

        // The program changed: same length, one other byte.
        let program = File::options().write(true).open(&path).expect("program");
        program.write_all_at(b"x", 2 << 20).expect("change");
        let changed = ImageFile::open(&path).expect("open");
        assert_ne!(version(&changed), version(&file));
        assert!(open(&at, &version(&changed), size).is_none());
        // And an image of what was open before it changed is never kept.
        let late = dir.join("late.image");
        assert!(write(&late, &file, size).is_err());
        assert!(!late.exists());

        // One byte of the image, then its end.
        let whole = std::fs::read(&at).expect("image");
        let mut damaged = whole.clone();
        damaged[size / 2] ^= 1;
        std::fs::write(&at, damaged).expect("damage");
        assert!(open(&at, &version(&file), size).is_none());
        std::fs::write(&at, &whole[..whole.len() - 1]).expect("cut");
        assert!(open(&at, &version(&file), size).is_none());
        std::fs::write(&at, whole).expect("restore");
        assert!(open(&at, &version(&file), size).is_some());
        std::fs::remove_dir_all(dir).expect("clean up");
    }
}
