//! Unpacks Windows cabinets (`.cab`).
//!
//! The system's `tar` reads every compression a cabinet has, but refuses one in
//! which two files share their data, as WiX makes them, and a name with a drive
//! or a `..` in it. So `tar` gets the cabinet with another table of files, one
//! for each folder of data, and the real files are cut out of those.

use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::ops::Range;
use std::path::Path;

use super::nsis::{below_install_dir, place, u32_at, unpack_archive, usize_at};

const SIGNATURE: &[u8] = b"MSCF\0\0\0\0";
/// Size of the fixed part of the header, and of a file's entry before its name.
const HEADER: usize = 36;
const ENTRY: usize = 16;

fn u16_at(bytes: &[u8], at: usize) -> Result<u16> {
    let pair = bytes.get(at..).and_then(|rest| rest.first_chunk::<2>());
    Ok(u16::from_le_bytes(
        *pair.context("the cabinet is cut short")?,
    ))
}

struct File {
    name: String,
    folder: u16,
    offset: u32,
    size: u32,
}

/// The files of the cabinet, and where their table is.
fn files(cabinet: &[u8]) -> Result<(Vec<File>, Range<usize>)> {
    ensure!(cabinet.starts_with(SIGNATURE), "not a cabinet");
    ensure!(
        u16_at(cabinet, 30)? & 3 == 0,
        "the cabinet is one part of several, which WIE cannot read"
    );
    let start = usize_at(cabinet, 16)?;
    let mut at = start;
    let mut files = Vec::new();
    for _ in 0..u16_at(cabinet, 28)? {
        let name = cabinet.get(at + ENTRY..).unwrap_or_default();
        let len = name.iter().position(|byte| *byte == 0);
        let name = name.get(..len.context("the cabinet is cut short")?);
        let name = name.unwrap_or_default();
        files.push(File {
            name: String::from_utf8_lossy(name).into_owned(),
            folder: u16_at(cabinet, at + 8)?,
            offset: u32_at(cabinet, at + 4)?,
            size: u32_at(cabinet, at)?,
        });
        at += ENTRY + name.len() + 1;
    }
    Ok((files, start..at))
}

/// The cabinet with one file for each folder of data, named by its number.
fn by_folder(cabinet: &[u8], files: &[File], table: Range<usize>) -> Result<Vec<u8>> {
    let mut sizes: BTreeMap<u16, u32> = BTreeMap::new();
    for file in files {
        let end = file.offset.checked_add(file.size);
        let size = sizes.entry(file.folder).or_default();
        *size = (*size).max(end.context("the cabinet is damaged")?);
    }
    let mut entries = Vec::new();
    for (folder, size) in &sizes {
        entries.extend(size.to_le_bytes());
        entries.extend([0; 4]);
        entries.extend(folder.to_le_bytes());
        entries.extend([0x21, 0, 0, 0, 0x20, 0]); // 1980-01-01 00:00, archive
        entries.extend(folder.to_string().bytes());
        entries.push(0);
    }
    let mut cabinet = cabinet.to_vec();
    let room = cabinet.get_mut(table).unwrap_or_default();
    room.get_mut(..entries.len())
        .context("the cabinet has more folders than files")?
        .copy_from_slice(&entries);
    let count = u16::try_from(sizes.len())?.to_le_bytes();
    cabinet
        .get_mut(28..30)
        .context("the cabinet is cut short")?
        .copy_from_slice(&count);
    Ok(cabinet)
}

/// The cabinets inside `bytes`, outside one another.
pub(super) fn inside(bytes: &[u8]) -> Vec<&[u8]> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(next) = super::wrapped::find(bytes.get(at..).unwrap_or_default(), SIGNATURE) {
        at += next;
        let rest = bytes.get(at..).unwrap_or_default();
        let whole = usize_at(rest, 8).ok().and_then(|size| rest.get(..size));
        match whole.filter(|cabinet| cabinet.len() > HEADER && files(cabinet).is_ok()) {
            Some(cabinet) => {
                found.push(cabinet);
                at += cabinet.len();
            }
            None => at += SIGNATURE.len(),
        }
    }
    found
}

/// Unpack the files of `cabinet` into `dest`.
pub(super) fn unpack(cabinet: &[u8], dest: &Path) -> Result<()> {
    let (files, table) = files(cabinet)?;
    let folders = dest.join(".wie-folders");
    let unpacked = by_folder(cabinet, &files, table)
        .and_then(|cabinet| unpack_archive(&cabinet, &folders))
        .and_then(|()| {
            for file in &files {
                let path = below_install_dir(&format!("\\{}", file.name))?;
                let path = path.context("a file of the cabinet has no name")?;
                let mut data = fs::File::open(folders.join(file.folder.to_string()))?;
                let _at = data.seek(SeekFrom::Start(file.offset.into()))?;
                let mut bytes = Vec::new();
                let _len = data.take(file.size.into()).read_to_end(&mut bytes)?;
                place(&dest.join(path), &bytes)?;
            }
            Ok(())
        });
    if folders.exists() {
        fs::remove_dir_all(&folders)
            .with_context(|| format!("failed to remove {}", folders.display()))?;
    }
    unpacked
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::test_support::TempDir;

    /// A cabinet of one uncompressed folder holding `data`, cut into `files`.
    pub(crate) fn cabinet(data: &[u8], files: &[(&str, Range<u32>)]) -> Vec<u8> {
        let mut entries = Vec::new();
        for (name, range) in files {
            entries.extend((range.end - range.start).to_le_bytes());
            entries.extend(range.start.to_le_bytes());
            entries.extend([0, 0, 0x21, 0, 0, 0, 0x20, 0]);
            entries.extend(name.bytes());
            entries.push(0);
        }
        let data_at = u32::try_from(HEADER + 8 + entries.len()).unwrap();
        let len = u16::try_from(data.len()).unwrap();
        let mut bytes = SIGNATURE.to_vec();
        bytes.extend((data_at + 8 + u32::from(len)).to_le_bytes());
        bytes.extend([0; 4]);
        bytes.extend(44u32.to_le_bytes());
        bytes.extend([0, 0, 0, 0, 3, 1, 1, 0]);
        bytes.extend(u16::try_from(files.len()).unwrap().to_le_bytes());
        bytes.extend([0; 6]);
        bytes.extend(data_at.to_le_bytes());
        bytes.extend([1, 0, 0, 0]);
        bytes.extend(entries);
        bytes.extend([0; 4]); // no checksum
        bytes.extend([len.to_le_bytes(), len.to_le_bytes()].concat());
        bytes.extend(data);
        bytes
    }

    #[test]
    fn files_that_share_their_data_are_all_unpacked() {
        let shared = [("a\\b.txt", 0..5), ("c.txt", 0..5), ("d.txt", 5..11)];
        let setup = [
            &b"MSCF\0\0\0\0 stub "[..],
            &cabinet(b"first second", &shared),
        ]
        .concat();
        let found = inside(&setup);
        assert_eq!(found.len(), 1);
        let dest = TempDir::new("wie-cabinet");
        unpack(found[0], dest.path()).unwrap();
        let read = |name: &str| fs::read(dest.path().join(name)).unwrap();
        assert_eq!(read("a/b.txt"), b"first");
        assert_eq!(read("c.txt"), b"first");
        assert_eq!(read("d.txt"), b" secon");
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 3);
        let outside = cabinet(b"evil", &[("..\\evil.exe", 0..4)]);
        assert!(unpack(&outside, dest.path()).is_err());
    }
}
