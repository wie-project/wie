//! The bytes of a PE file, as it is on disk.

use anyhow::{Context, Result};
use std::fs::File;
use std::ops::Deref;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

/// Files up to this size are read. Mapping one costs more than copying it, and
/// a copy cannot change under its reader.
pub(crate) const READ_UP_TO: u64 = 1 << 20;

/// The contents of a main module's file, kept for the life of its process.
///
/// A large file is mapped: its pages are shared by every process running it and
/// belong to the page cache. An Electron app starts seven processes from one
/// executable of 228 MB, which came to 1.6 GB as seven copies.
#[derive(Debug)]
pub enum ImageFile {
    /// Read or built in memory.
    Owned(Vec<u8>),
    /// Mapped read-only.
    Mapped {
        /// The file, still open.
        file: File,
        /// Which contents it had when it was opened.
        version: FileVersion,
        /// Its bytes.
        bytes: memmap2::Mmap,
    },
}

/// Tells one state of a file's contents from any other. Writing to a file, or
/// putting another in its place, changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileVersion {
    pub(crate) inode: u64,
    pub(crate) bytes: u64,
    /// `mtime`, in nanoseconds.
    pub(crate) modified: u64,
    /// `ctime`, in nanoseconds: a program can set the other one back.
    pub(crate) changed: u64,
}

impl FileVersion {
    /// The version `file` is now.
    pub(crate) fn of(file: &File) -> std::io::Result<Self> {
        let meta = file.metadata()?;
        let nanoseconds = |seconds: i64, rest: i64| {
            seconds
                .wrapping_mul(1_000_000_000)
                .wrapping_add(rest)
                .cast_unsigned()
        };
        Ok(Self {
            inode: meta.ino(),
            bytes: meta.len(),
            modified: nanoseconds(meta.mtime(), meta.mtime_nsec()),
            changed: nanoseconds(meta.ctime(), meta.ctime_nsec()),
        })
    }
}

impl ImageFile {
    /// The contents of the file at `path`.
    ///
    /// # Errors
    ///
    /// The file cannot be opened, read or mapped.
    pub fn open(path: &Path) -> Result<Self> {
        let mapped = Self::map(path)?;
        Ok(match mapped {
            Self::Mapped { bytes, .. } if bytes.len() as u64 <= READ_UP_TO => {
                Self::Owned(bytes.to_vec())
            }
            large => large,
        })
    }

    /// [`Self::open`] for a reader that is done with it soon.
    ///
    /// Reading a DLL into a `Vec` and freeing it after the sections are copied
    /// looks free but is not: macOS keeps the freed pages dirty in the malloc zone
    /// for the life of the process, and `shell32.dll` alone is 10 MB. A mapping's
    /// pages stay clean and file-backed.
    pub(crate) fn map(path: &Path) -> Result<Self> {
        let file = File::open(path)
            .with_context(|| format!("failed to open PE file: {}", path.display()))?;
        let version = FileVersion::of(&file)
            .with_context(|| format!("failed to stat PE file: {}", path.display()))?;
        let mut bytes = map_file(&file)
            .with_context(|| format!("failed to map PE file: {}", path.display()))?;
        if let Some((at, size)) = wie_pe::uneven_exception_directory(&bytes) {
            // On a page of its own; the file and the other pages stay shared.
            let mut changed = bytes.make_mut()?;
            if let Some(field) = changed.get_mut(at..at.saturating_add(4)) {
                field.copy_from_slice(&size.to_le_bytes());
            }
            bytes = changed.make_read_only()?;
        }
        Ok(Self::Mapped {
            file,
            version,
            bytes,
        })
    }
}

impl Default for ImageFile {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl From<Vec<u8>> for ImageFile {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Owned(bytes)
    }
}

impl Deref for ImageFile {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Mapped { bytes, .. } => bytes,
        }
    }
}

/// Map a whole file read-only. The mapping is private, so [`ImageFile::map`] can
/// correct a header in its own copy of the page.
#[expect(
    unsafe_code,
    reason = "one mapping call, which the compiler requires to vouch for: \
              the mapping aliases the file, so a concurrent truncation leaves \
              the tail unmapped and touching it raises SIGBUS. Guest DLLs are \
              written only by seeding, before any load; an installer replaces a \
              running program by renaming over it, and so does WIE its own files"
)]
pub(crate) fn map_file(file: &File) -> std::io::Result<memmap2::Mmap> {
    // SAFETY: the mapping is read-only (`Mmap`, not `MmapMut`), and no file
    // given here is truncated while it is in use (see the reason above).
    unsafe { memmap2::MmapOptions::new().map_copy_read_only(file) }
}
