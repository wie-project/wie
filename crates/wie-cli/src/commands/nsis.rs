//! Reads the files out of an NSIS setup program without running it.
//!
//! Most setups of 64-bit programs are 32-bit NSIS executables, which WIE cannot
//! run. An NSIS setup is a compiled script followed by its files; this module
//! follows the script far enough to know where each file goes.
//!
//! shortcut: only the files are read. Registry values, shortcuts and programs
//! the script would start are ignored, and so are its conditions: every file
//! meant for the install folder is unpacked, whatever component it belongs to.

use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, copy, sink};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `firstheader`, on a 512-byte boundary of the executable: flags, this, the
/// length of the script, the length of everything.
const SIGNATURE: &[u8] = b"\xEF\xBE\xAD\xDENullsoftInst";
const FIRST_HEADER_SIZE: usize = 28;

/// Set in the size of a block that is compressed on its own.
const COMPRESSED: u32 = 0x8000_0000;

// Script instructions: seven words, the opcode first.
const ENTRY_SIZE: usize = 28;
const OP_CREATE_DIR: u32 = 11;
const OP_EXTRACT_FILE: u32 = 20;
const OP_ASSIGN_VAR: u32 = 25;

// Script variables.
const VAR_INSTDIR: u16 = 21;
const VAR_OUTDIR: u16 = 22;
const VAR_PLUGINSDIR: u16 = 26;
/// `$_OUTDIR`, where `File /r` keeps the folder it started from.
const VAR_SAVED_OUTDIR: u16 = 31;

// What a string holds for a variable: no path has a NUL, so none passes for one.
const UNKNOWN: char = '\0';
const INSTALL_DIR: &str = "\0INSTDIR";
const PLUGINS_DIR: &str = "\0PLUGINSDIR";

pub(super) fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    let word = bytes.get(at..).and_then(|rest| rest.first_chunk::<4>());
    Ok(u32::from_le_bytes(
        *word.context("the setup program is cut short")?,
    ))
}

pub(super) fn usize_at(bytes: &[u8], at: usize) -> Result<usize> {
    Ok(usize::try_from(u32_at(bytes, at)?)?)
}

/// Read exactly `len` bytes, growing the buffer only as they arrive: `len`
/// comes from the file.
pub(super) fn read_len(reader: &mut dyn Read, len: u32) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let read = reader.take(u64::from(len)).read_to_end(&mut bytes)?;
    ensure!(
        u32::try_from(read) == Ok(len),
        "the setup program is cut short"
    );
    Ok(bytes)
}

fn is_lzma(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x5D, 0, 0]) && bytes.get(5) == Some(&0)
}

fn decompress(bytes: &[u8]) -> Result<Box<dyn Read + '_>> {
    if is_lzma(bytes) {
        let dictionary = u32_at(bytes, 1)?;
        let stream = bytes.get(5..).unwrap_or_default();
        let reader =
            lzma_rust2::LzmaReader::new_with_props(stream, u64::MAX, 0x5D, dictionary, None)?;
        return Ok(Box::new(reader));
    }
    if let [b'1', 0..14, ..] = bytes {
        return Ok(Box::new(super::nsis_bzip2::Decoder::new(bytes)));
    }
    Ok(Box::new(flate2::read::DeflateDecoder::new(bytes)))
}

/// The files, each behind its size.
enum Files<'a> {
    /// One stream for all of them, read up to `at`.
    Solid {
        stream: Box<dyn Read + 'a>,
        at: u64,
    },
    Separate(&'a [u8]),
}

impl<'a> Files<'a> {
    /// The compiled script, and the files that follow it.
    fn open(data: &'a [u8], script_len: u32) -> Result<(Vec<u8>, Self)> {
        // One stream opens with the length of the script. Nothing else tells
        // the two layouts apart: the size of a compressed script can look like
        // the start of a stream.
        if let Ok(mut stream) = decompress(data)
            && let Ok(first) = read_len(&mut stream, 4)
            && u32_at(&first, 0)? == script_len
        {
            let script = read_len(&mut stream, script_len)?;
            return Ok((script, Self::Solid { stream, at: 0 }));
        }
        let script = Self::Separate(data).read(0);
        let script = script
            .ok()
            .filter(|script| u32::try_from(script.len()) == Ok(script_len))
            .context("the setup program is damaged, or compressed in a way WIE cannot read")?;
        let start = usize::try_from(u32_at(data, 0)? & !COMPRESSED)? + 4;
        let files = data.get(start..).unwrap_or_default();
        Ok((script, Self::Separate(files)))
    }

    /// The file at `offset`. A solid stream only goes forward.
    fn read(&mut self, offset: u32) -> Result<Vec<u8>> {
        match self {
            Self::Solid { stream, at } => {
                let offset = u64::from(offset);
                let gap = offset
                    .checked_sub(*at)
                    .context("two files of the setup program overlap")?;
                let _skipped = copy(&mut stream.by_ref().take(gap), &mut sink())?;
                let len = u32_at(&read_len(stream, 4)?, 0)?;
                *at = offset + 4 + u64::from(len);
                read_len(stream, len)
            }
            Self::Separate(data) => {
                let start = usize::try_from(offset)?;
                let size = u32_at(data, start)?;
                let len = usize::try_from(size & !COMPRESSED)?;
                let bytes = data
                    .get(start + 4..)
                    .and_then(|rest| rest.get(..len))
                    .context("the setup program is cut short")?;
                if size & COMPRESSED == 0 {
                    return Ok(bytes.to_vec());
                }
                let mut file = Vec::new();
                let _len = decompress(bytes)?.read_to_end(&mut file)?;
                Ok(file)
            }
        }
    }
}

/// The folders the script is in at one instruction.
struct Folders {
    out: String,
    saved: String,
}

/// How a script writes its strings.
#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    Unicode,
    /// One byte a character, the codes 1 to 4 as in Unicode.
    Ansi,
    /// NSIS 2: the codes are 252 to 255, the other way round.
    OldAnsi,
}

impl Folders {
    /// What a code in a string stands for.
    fn value(&self, code: u16, [low, high]: [u8; 2]) -> &str {
        // Seven bits in each byte.
        let number = u16::from(low & 0x7F) | u16::from(high & 0x7F) << 7;
        match (code, number) {
            (3, VAR_INSTDIR) => INSTALL_DIR,
            (3, VAR_OUTDIR) => &self.out,
            (3, VAR_SAVED_OUTDIR) => &self.saved,
            (3, VAR_PLUGINSDIR) => PLUGINS_DIR,
            _ => "\0",
        }
    }
}

struct Script<'a> {
    bytes: &'a [u8],
    entries: &'a [u8],
    strings: &'a [u8],
    encoding: Encoding,
}

impl<'a> Script<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self> {
        // After the flags: offset and count of the pages, sections,
        // instructions, strings and language tables.
        let block = |index: usize| usize_at(bytes, 4 + index * 8);
        let count = usize_at(bytes, 4 + 2 * 8 + 4)?;
        let entries = bytes
            .get(block(2)?..)
            .and_then(|rest| rest.get(..count.checked_mul(ENTRY_SIZE)?));
        let strings = bytes.get(block(3)?..block(4)?);
        let (Some(entries), Some(strings)) = (entries, strings) else {
            bail!("the script of the setup program is damaged");
        };
        // The table opens with the empty string. The old codes are letters in
        // the new encoding, so look for the new way to write `$INSTDIR`.
        let encoding = if strings.starts_with(&[0, 0]) {
            Encoding::Unicode
        } else if strings.windows(3).any(|code| code == [3, 0x95, 0x80]) {
            Encoding::Ansi
        } else {
            Encoding::OldAnsi
        };
        Ok(Self {
            bytes,
            entries,
            strings,
            encoding,
        })
    }

    /// The last part of the default install folder, which names the app.
    fn install_folder_name(&self) -> Result<String> {
        // `install_directory_auto_append`, fourth word from the end of the
        // fixed part, which the first block follows.
        let at = usize_at(self.bytes, 4)?.saturating_sub(16);
        let folders = Folders {
            out: String::new(),
            saved: String::new(),
        };
        Ok(self.string(u32_at(self.bytes, at)?, &folders))
    }

    /// String `index`, its variables replaced, by [`UNKNOWN`] where only a run
    /// could tell.
    fn string(&self, index: u32, folders: &Folders) -> String {
        let start = usize::try_from(index).unwrap_or(usize::MAX);
        if self.encoding == Encoding::Unicode {
            let units = self.strings.as_chunks::<2>().0.iter().skip(start);
            let mut units = units.map(|pair| u16::from_le_bytes(*pair));
            let mut text: Vec<u16> = Vec::new();
            while let Some(unit) = units.next().filter(|unit| *unit != 0) {
                let 1..=4 = unit else {
                    text.push(unit);
                    continue;
                };
                let Some(value) = units.next() else { break };
                if unit == 4 {
                    text.push(value);
                } else {
                    text.extend(folders.value(unit, value.to_le_bytes()).encode_utf16());
                }
            }
            return String::from_utf16_lossy(&text);
        }
        // shortcut: text is read as Latin-1, whatever the language of the
        // setup; only file names in another alphabet come out wrong.
        let mut bytes = self.strings.iter().copied().skip(start);
        let mut text = String::new();
        while let Some(byte) = bytes.next().filter(|byte| *byte != 0) {
            let code = match (self.encoding, byte) {
                (Encoding::Ansi, 1..=4) => byte,
                (Encoding::OldAnsi, 252..) => u8::MAX - byte + 1,
                _ => {
                    text.push(char::from(byte));
                    continue;
                }
            };
            let Some(low) = bytes.next() else { break };
            if code == 4 {
                text.push(char::from(low));
                continue;
            }
            let Some(high) = bytes.next() else { break };
            text.push_str(folders.value(code.into(), [low, high]));
        }
        text
    }

    /// Where the script puts the file at each offset, in script order.
    fn targets(&self) -> Result<BTreeMap<u32, Vec<String>>> {
        let mut targets: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let mut folders = Folders {
            out: INSTALL_DIR.to_owned(),
            saved: INSTALL_DIR.to_owned(),
        };
        for entry in self.entries.as_chunks::<ENTRY_SIZE>().0 {
            let word = |index: usize| u32_at(entry, index * 4);
            match word(0)? {
                OP_CREATE_DIR if word(2)? != 0 => folders.out = self.string(word(1)?, &folders),
                OP_ASSIGN_VAR if word(1)? == u32::from(VAR_SAVED_OUTDIR) => {
                    folders.saved = self.string(word(2)?, &folders);
                }
                OP_EXTRACT_FILE => {
                    let name = self.string(word(2)?, &folders);
                    let path = if name.starts_with(UNKNOWN) {
                        name
                    } else {
                        format!("{}\\{name}", folders.out)
                    };
                    targets.entry(word(3)?).or_default().push(path);
                }
                _ => {}
            }
        }
        Ok(targets)
    }
}

/// `rest`, what follows the install folder in a script's path, as a host path.
/// `None` when it is another folder after all, or only a run could tell.
pub(super) fn below_install_dir(rest: &str) -> Result<Option<PathBuf>> {
    if !rest.starts_with('\\') {
        return Ok(None);
    }
    let mut below = PathBuf::new();
    for part in rest.split(['\\', '/']) {
        match part {
            "" | "." => {}
            // Names from a download: none may leave the folder.
            ".." => bail!("the setup program writes outside its folder: {rest}"),
            _ if part.contains(UNKNOWN) => return Ok(None),
            _ => below.push(part),
        }
    }
    Ok(Some(below))
}

pub(super) fn is_x64(image: &[u8]) -> bool {
    usize_at(image, 60)
        .ok()
        .and_then(|header| image.get(header..)?.get(..6))
        .is_some_and(|start| start == b"PE\0\0\x64\x86")
}

/// Write one file of a setup. One setup for several processors has a file for
/// each at the same path: the x64 one stays.
pub(super) fn place(path: &Path, bytes: &[u8]) -> Result<()> {
    if !is_x64(bytes) && fs::read(path).is_ok_and(|present| is_x64(&present)) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(path, bytes).with_context(|| format!("failed to write {}", path.display()))
}

/// The offset of the archive that holds the app, for a setup that hands one to
/// an unpacking plugin (electron-builder): the x64 one when there are several.
fn app_archive(targets: &BTreeMap<u32, Vec<String>>) -> Option<u32> {
    let archives = targets.iter().filter_map(|(offset, paths)| {
        let path = paths.iter().find(|path| path.starts_with(PLUGINS_DIR))?;
        let name = path.rsplit('\\').next()?.to_ascii_lowercase();
        (name.ends_with(".7z") || name.ends_with(".zip")).then_some((*offset, name))
    });
    archives
        .max_by_key(|(_, name)| (name.contains("64") && !name.contains("arm64"), name.clone()))
        .map(|(offset, _)| offset)
}

/// Unpack a 7z, zip or cabinet file into `dest` with the system's `tar`, which
/// reads them all, and refuses names that lead out of `dest`.
pub(super) fn unpack_archive(archive: &[u8], dest: &Path) -> Result<()> {
    fs::create_dir_all(dest).with_context(|| format!("failed to create {}", dest.display()))?;
    let file = dest.join(".wie-archive");
    fs::write(&file, archive).with_context(|| format!("failed to write {}", file.display()))?;
    let output = Command::new("/usr/bin/tar")
        .arg("-xf")
        .arg(&file)
        .arg("-C")
        .arg(dest)
        .output()
        .context("failed to start tar")?;
    ensure!(
        output.status.success(),
        "failed to unpack the app's archive: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    fs::remove_file(&file).with_context(|| format!("failed to remove {}", file.display()))
}

fn first_header(setup: &[u8]) -> Option<usize> {
    (0..setup.len()).step_by(512).find(|start| {
        setup
            .get(start + 4..)
            .is_some_and(|rest| rest.starts_with(SIGNATURE))
    })
}

pub(super) fn is_setup(image: &[u8]) -> bool {
    first_header(image).is_some()
}

/// Unpack the files `setup` would install into `dest`, and return the name of
/// the folder it would install them to, empty when the script works it out.
pub(super) fn unpack(setup: &[u8], dest: &Path) -> Result<String> {
    let start = first_header(setup).context("not an NSIS setup program")?;
    let script_len = u32_at(setup, start + 20)?;
    let data = setup.get(start + FIRST_HEADER_SIZE..).unwrap_or_default();
    let (script, mut files) = Files::open(data, script_len)?;
    let script = Script::new(&script)?;
    let targets = script.targets()?;
    let archive = app_archive(&targets);
    for (offset, paths) in targets {
        if archive == Some(offset) {
            unpack_archive(&files.read(offset)?, dest)?;
            continue;
        }
        let mut inside = Vec::new();
        for rest in paths
            .iter()
            .filter_map(|path| path.strip_prefix(INSTALL_DIR))
        {
            inside.extend(below_install_dir(rest)?);
        }
        if inside.is_empty() {
            continue;
        }
        let bytes = files.read(offset)?;
        for path in inside {
            place(&dest.join(path), &bytes)?;
        }
    }
    script.install_folder_name()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::io::Write as _;

    /// The words of a script string: text, with `$name` for a variable.
    fn units(text: &str) -> Vec<u16> {
        let mut units = Vec::new();
        for (index, part) in text.split('$').enumerate() {
            let mut part = part;
            if index > 0 {
                let (number, rest) = part.split_at(2);
                units.extend([3, number.parse::<u16>().unwrap() | 0x8080]);
                part = rest;
            }
            units.extend(part.encode_utf16());
        }
        units.push(0);
        units
    }

    /// A script of these instructions, whose text arguments go to its string
    /// table, and whose install folder is `App`.
    fn script(entries: &[(u32, [&str; 2], u32)]) -> Vec<u8> {
        let mut strings = units("");
        let mut intern = |text: &str| {
            let at = u32::try_from(strings.len()).unwrap();
            strings.extend(units(text));
            at
        };
        let app = intern("App");
        let mut code: Vec<u32> = Vec::new();
        for (op, [first, second], number) in entries {
            let (first, second) = (intern(first), intern(second));
            code.extend(match *op {
                OP_CREATE_DIR => [*op, first, *number, 0, 0, 0, 0],
                OP_ASSIGN_VAR => [*op, *number, second, 0, 0, 0, 0],
                _ => [*op, 0, second, *number, 0, 0, 0],
            });
        }
        // Flags, eight blocks, then the fixed part up to the first block.
        let (fixed, code_len) = (100, u32::try_from(code.len() * 4).unwrap());
        let strings_at = fixed + code_len;
        let end = strings_at + u32::try_from(strings.len() * 2).unwrap();
        let mut words = vec![0u32; 25];
        words[1] = fixed;
        words[5] = fixed;
        words[6] = u32::try_from(entries.len()).unwrap();
        words[7] = strings_at;
        words[9] = end;
        words[21] = app;
        words.extend(code);
        let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        bytes.extend(strings.iter().flat_map(|unit| unit.to_le_bytes()));
        bytes
    }

    fn deflate(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn sized(bytes: &[u8], flag: u32) -> Vec<u8> {
        let size = u32::try_from(bytes.len()).unwrap() | flag;
        [&size.to_le_bytes(), bytes].concat()
    }

    fn setup(script: &[u8], data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; 512 + 4];
        bytes.extend(SIGNATURE);
        bytes.extend(u32::try_from(script.len()).unwrap().to_le_bytes());
        bytes.extend([0; 4]);
        bytes.extend(data);
        bytes
    }

    #[test]
    fn files_land_where_the_script_puts_them() {
        let mut x64 = vec![0u8; 80];
        x64[60] = 64;
        x64[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        let files = [&b"program"[..], b"plugin", &x64, b"for another processor"];
        let mut offsets = Vec::new();
        let (mut separate, mut solid) = (Vec::new(), Vec::new());
        for file in files {
            offsets.push((separate.len(), solid.len()));
            separate.extend(sized(&deflate(file), COMPRESSED));
            solid.extend(sized(file, 0));
        }
        let offset = |index: usize, one: bool| {
            let (separate, solid) = offsets[index];
            u32::try_from(if one { solid } else { separate }).unwrap()
        };
        for one_stream in [false, true] {
            let script = script(&[
                (
                    OP_EXTRACT_FILE,
                    ["", "$26\\System.dll"],
                    offset(1, one_stream),
                ),
                (OP_CREATE_DIR, ["$21", ""], 1),
                (OP_EXTRACT_FILE, ["", "App.exe"], offset(0, one_stream)),
                (OP_ASSIGN_VAR, ["", "$22"], 31),
                (OP_CREATE_DIR, ["$31\\lib", ""], 1),
                // Makes a folder without going there.
                (OP_CREATE_DIR, ["$21\\empty", ""], 0),
                (OP_EXTRACT_FILE, ["", "a.dll"], offset(2, one_stream)),
                (OP_EXTRACT_FILE, ["", "a.dll"], offset(3, one_stream)),
                (OP_CREATE_DIR, ["$25", ""], 1),
                (OP_EXTRACT_FILE, ["", "temporary"], offset(0, one_stream)),
            ]);
            let data = if one_stream {
                deflate(&[sized(&script, 0), solid.clone()].concat())
            } else {
                [sized(&deflate(&script), COMPRESSED), separate.clone()].concat()
            };
            let dest = TempDir::new("wie-nsis");
            let name = unpack(&setup(&script, &data), dest.path()).unwrap();
            assert_eq!(name, "App");
            let read = |path: &str| fs::read(dest.path().join(path)).unwrap();
            assert_eq!(read("App.exe"), b"program");
            assert_eq!(read("lib/a.dll"), x64);
            assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn a_file_cannot_leave_the_install_folder() {
        let script = script(&[(OP_EXTRACT_FILE, ["", "$21\\..\\..\\evil.exe"], 0)]);
        let data = [sized(&script, 0), sized(b"evil", 0)].concat();
        let dest = TempDir::new("wie-nsis-escape");
        let error = unpack(&setup(&script, &data), dest.path()).unwrap_err();
        assert!(error.to_string().contains("outside its folder"), "{error}");
    }

    #[test]
    fn a_damaged_setup_is_an_error() {
        let script = script(&[(OP_EXTRACT_FILE, ["", "$21\\App.exe"], 0)]);
        let whole = setup(&script, &[sized(&script, 0), sized(b"program", 0)].concat());
        let dest = TempDir::new("wie-nsis-damaged");
        for len in 512 + 20..whole.len() {
            assert!(unpack(&whole[..len], dest.path()).is_err(), "{len} bytes");
        }
        assert!(unpack(&whole, dest.path()).is_ok());
    }

    #[test]
    fn a_raw_lzma_stream_is_read() {
        // Python: lzma.compress(b"files files files files", FORMAT_ALONE),
        // without the eight bytes of its length.
        let stream =
            b"\x5d\0\0\x80\0\0\x33\x1a\x49\xd6\xbb\x93\xf2\xaf\x73\xef\x0b\xff\xff\xf9\xbf\x40\0";
        let mut text = String::new();
        let _len = decompress(stream)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "files files files files");
    }

    #[test]
    fn the_x64_archive_of_several_is_taken() {
        let targets = ["app-32.7z", "app-64.7z", "app-arm64.7z", "nsis7z.dll"];
        let targets = targets.iter().zip(0..);
        let targets = targets
            .map(|(name, offset)| (offset, vec![format!("{PLUGINS_DIR}\\{name}")]))
            .collect();
        assert_eq!(app_archive(&targets), Some(1));
        assert_eq!(app_archive(&BTreeMap::new()), None);
    }

    #[test]
    fn a_string_of_each_encoding_is_read() {
        let folders = Folders {
            out: "out".to_owned(),
            saved: String::new(),
        };
        let text = |encoding, strings: &[u8], index| {
            let script = Script {
                bytes: &[],
                entries: &[],
                strings,
                encoding,
            };
            script.string(index, &folders)
        };
        let expected = format!("{INSTALL_DIR}\\\u{e9}\u{1}");
        // The variable, a letter above ASCII, and a control code taken as text.
        assert_eq!(
            text(Encoding::Ansi, b"\0\x03\x95\x80\\\xe9\x04\x01\0next", 1),
            expected
        );
        assert_eq!(
            text(Encoding::OldAnsi, b"\0\xfd\x95\x80\\\xe9\xfc\x01\0next", 1),
            expected
        );
        // Cut in a code, and past the end.
        assert_eq!(text(Encoding::Ansi, b"a\x03\x95", 0), "a");
        assert_eq!(text(Encoding::Ansi, b"a", 9), "");
    }
}
