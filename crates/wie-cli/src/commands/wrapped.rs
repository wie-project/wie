//! Reads the app out of any setup WIE knows: the formats of [`super::msi`],
//! [`super::inno`] and [`super::nsis`], and those that wrap another setup or a
//! plain archive.
//!
//! shortcut: like those, only the files; the programs a setup would start, its
//! conditions and its downloads are ignored.

use anyhow::{Context, Result, bail, ensure};
use lzma_rust2::filter::bcj2::Bcj2Reader;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::nsis::{below_install_dir, place, u32_at, unpack_archive, usize_at};
use super::{cabinet, inno, msi, nsis};

/// More setups inside one another than any real one has.
const MAX_DEPTH: u32 = 8;

const ZIP_FILE: &[u8] = b"PK\x03\x04";
const ZIP_END: &[u8] = b"PK\x05\x06";
const SEVEN_ZIP: &[u8] = b"7z\xBC\xAF\x27\x1C\0";
const RAR: &[u8] = b"Rar!\x1A\x07";

/// Where `needle` starts in `bytes`.
pub(super) fn find(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    let mut at = 0;
    loop {
        at += bytes.get(at..)?.iter().position(|byte| *byte == first)?;
        if bytes.get(at..)?.starts_with(needle) {
            return Some(at);
        }
        at += 1;
    }
}

/// The zip archive that `bytes` ends with, or that only a signature follows.
fn zip(bytes: &[u8]) -> Option<&[u8]> {
    let end = bytes.windows(ZIP_END.len()).rposition(|at| at == ZIP_END)?;
    let directory = usize_at(bytes, end + 12).ok()? + usize_at(bytes, end + 16).ok()?;
    let archive = bytes.get(end.checked_sub(directory)?..end + 22)?;
    archive.starts_with(ZIP_FILE).then_some(archive)
}

/// The 7z archives inside `bytes`: one in a self-extractor or in Chromium's
/// setup, one for each component in a Qt Installer Framework one.
fn seven_zips(bytes: &[u8]) -> Vec<&[u8]> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(next) = find(bytes.get(at..).unwrap_or_default(), SEVEN_ZIP) {
        at += next;
        let rest = bytes.get(at..).unwrap_or_default();
        // The table of contents is last: its offset from the end of the
        // 32-byte header, and its size, 64 bits each.
        let size = |field: usize| match (usize_at(rest, field), u32_at(rest, field + 4)) {
            (Ok(size), Ok(0)) => Some(size),
            _ => None,
        };
        let whole = size(12)
            .zip(size(20))
            .and_then(|(offset, size)| rest.get(..offset.checked_add(size)?.checked_add(32)?));
        match whole.filter(|archive| archive.len() > 32) {
            Some(archive) => {
                found.push(archive);
                at += archive.len();
            }
            None => at += SEVEN_ZIP.len(),
        }
    }
    found
}

/// The tar in a setup of Omaha, which updates Chromium browsers: LZMA over the
/// four streams of 7-Zip's BCJ2 filter, behind their sizes.
fn omaha(setup: &[u8]) -> Option<Result<Vec<u8>>> {
    let start = find(setup, &[0x5D, 0, 0, 0x80, 0])?;
    let bytes = setup.get(start..)?;
    let len = u64::from(u32_at(bytes, 5).ok()?);
    let stream = bytes.get(13..)?;
    let mut stream =
        lzma_rust2::LzmaReader::new_with_props(stream, len, 0x5D, 0x0080_0000, None).ok()?;
    let mut header = [0; 20];
    stream.read_exact(&mut header).ok()?;
    let mut words = header.as_chunks::<4>().0.iter().copied();
    let whole = u32::from_le_bytes(words.next()?);
    let sizes: Vec<u32> = words.map(u32::from_le_bytes).collect();
    if sizes.iter().copied().map(u64::from).sum::<u64>() + 20 != len {
        return None;
    }
    let read = || {
        let mut streams = Vec::new();
        for size in sizes {
            streams.push(std::io::Cursor::new(nsis::read_len(&mut stream, size)?));
        }
        nsis::read_len(&mut Bcj2Reader::try_new(streams, whole.into())?, whole)
    };
    Some(read())
}

/// The value of `name` in an XML start tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let value = tag.get(start..)?.split('"').next()?;
    let value = value.replace("&lt;", "<").replace("&gt;", ">");
    Some(value.replace("&quot;", "\"").replace("&amp;", "&"))
}

/// The start tags called `name`.
fn tags<'a>(xml: &'a str, name: &str) -> impl Iterator<Item = &'a str> {
    xml.split('<').filter(move |tag| {
        tag.strip_prefix(name)
            .is_some_and(|rest| rest.starts_with([' ', '>', '\r', '\n']))
    })
}

/// The text of the first `name` element.
fn text<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, text) = tags(xml, name).next()?.split_once('>')?;
    Some(text.trim())
}

/// Unpack a WiX bundle: a cabinet with its manifest, and one with the packages
/// under numbers the manifest gives names to.
fn unpack_bundle(setup: &[u8], dest: &Path) -> Result<String> {
    let mut cabinets = cabinet::inside(setup).into_iter();
    let first = cabinets.next().context("the bundle has no manifest")?;
    let parts = dest.join(".wie-parts");
    cabinet::unpack(first, &parts)?;
    let manifest = fs::read(parts.join("0")).context("the bundle has no manifest")?;
    let manifest = String::from_utf8_lossy(&manifest);
    fs::remove_dir_all(&parts)?;
    for packages in cabinets {
        cabinet::unpack(packages, &parts)?;
    }
    let packages = dest.join(".wie-packages");
    for payload in tags(&manifest, "Payload") {
        let (Some(source), Some(path)) = (
            attribute(payload, "SourcePath"),
            attribute(payload, "FilePath"),
        ) else {
            continue;
        };
        let source = below_install_dir(&format!("\\{source}"))?;
        let path = below_install_dir(&format!("\\{path}"))?;
        // Not there: a part of the bundle's own window, or a download.
        if let (Some(source), Some(path)) = (source, path)
            && let Ok(bytes) = fs::read(parts.join(source))
        {
            place(&packages.join(path), &bytes)?;
        }
    }
    let found = files_below(&packages)?;
    let found: Vec<_> = found
        .into_iter()
        .filter(|(path, _)| is(path, "msi"))
        .collect();
    ensure!(
        !found.is_empty(),
        "the bundle has no Windows Installer package inside; it may download it"
    );
    let mut name = msi::unpack(found.into_iter().map(|(path, _)| path), dest)?;
    if name.is_empty() {
        let arp = tags(&manifest, "Arp").next();
        name = arp
            .and_then(|arp| attribute(arp, "DisplayName"))
            .unwrap_or_default();
    }
    for folder in [parts, packages] {
        if folder.exists() {
            fs::remove_dir_all(folder)?;
        }
    }
    Ok(name)
}

fn is(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

/// Every file below `folder`, with its size. A link is an error: it could lead
/// out of the bottle, and no Windows setup has one.
fn files_below(folder: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in
            fs::read_dir(&folder).with_context(|| format!("failed to read {}", folder.display()))?
        {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                files.push((entry.path(), entry.metadata()?.len()));
            } else {
                bail!(
                    "the setup program has a link inside: {}",
                    entry.path().display()
                );
            }
        }
    }
    files.sort();
    Ok(files)
}

/// `name` with its `%20` and the like replaced, as packages write file names.
fn percent_decoded(name: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = name.as_bytes();
    while let Some((byte, after)) = rest.split_first() {
        rest = after;
        let code = after
            .get(..2)
            .and_then(|digits| std::str::from_utf8(digits).ok());
        match code.and_then(|digits| u8::from_str_radix(digits, 16).ok()) {
            Some(code) if *byte == b'%' => {
                bytes.push(code);
                rest = after.get(2..).unwrap_or_default();
            }
            _ => bytes.push(*byte),
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|_| name.to_owned())
}

/// Give the files of a package below `folder` their real names.
fn decode_names(folder: &Path) -> Result<()> {
    for (path, _) in files_below(folder)? {
        let relative = path.strip_prefix(folder)?.to_string_lossy();
        if !relative.contains('%') {
            continue;
        }
        let decoded = below_install_dir(&format!("\\{}", percent_decoded(&relative)))?;
        let target = folder.join(decoded.context("a file of the package has no name")?);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&path, &target)?;
    }
    Ok(())
}

/// Leave in `dest` only what is in `inner`, a folder below it.
fn keep_only(dest: &Path, inner: &Path) -> Result<()> {
    let kept = dest.with_extension("kept");
    fs::rename(inner, &kept)
        .and_then(|()| fs::remove_dir_all(dest))
        .and_then(|()| fs::rename(&kept, dest))
        .with_context(|| format!("failed to move {}", inner.display()))
}

fn only_folder(folder: &Path) -> Result<Option<PathBuf>> {
    let entries: Vec<_> = fs::read_dir(folder)?.collect::<Result<_, _>>()?;
    Ok(match entries.as_slice() {
        [entry] if entry.file_type()?.is_dir() => Some(entry.path()),
        _ => None,
    })
}

/// Find the app in the unpacked archive `dest`: the archive may be a package, or
/// hold another setup.
fn settle(dest: &Path, depth: u32) -> Result<String> {
    let files = files_below(dest)?;
    let below = |path: &str| dest.join(path);

    if below("AppxManifest.xml").is_file() {
        decode_names(dest)?;
        let manifest = fs::read(below("AppxManifest.xml"))?;
        let manifest = String::from_utf8_lossy(&manifest);
        let program = tags(&manifest, "Application").find_map(|tag| attribute(tag, "Executable"));
        if let Some(program) = program {
            fs::write(
                below(super::apps::PREFERRED_EXE_FILE),
                program.replace('\\', "/"),
            )?;
        }
        // A name that starts so is in the package's resources.
        let shown = text(&manifest, "DisplayName").filter(|name| !name.starts_with("ms-resource:"));
        let id = tags(&manifest, "Identity").find_map(|tag| attribute(tag, "Name"));
        let id = id.unwrap_or_default();
        return Ok(match shown {
            Some(name) => name.to_owned(),
            None => id.rsplit('.').next().unwrap_or_default().to_owned(),
        });
    }

    if below("AppxMetadata").is_dir() {
        let manifest = fs::read(below("AppxMetadata/AppxBundleManifest.xml"))
            .context("the bundle has no manifest")?;
        let manifest = String::from_utf8_lossy(&manifest);
        let packages = || {
            tags(&manifest, "Package")
                .filter(|tag| attribute(tag, "Type").is_some_and(|kind| kind == "application"))
        };
        let of = |processor: &'static str| {
            packages().find(move |tag| {
                attribute(tag, "Architecture").unwrap_or("neutral".to_owned()) == processor
            })
        };
        let package = of("x64").or_else(|| of("neutral"));
        let name = package.and_then(|tag| attribute(tag, "FileName"));
        let name = name.context("the bundle has no 64-bit package")?;
        let name = below_install_dir(&format!("\\{name}"))?.context("a package has no name")?;
        return unpack_file(&dest.join(name), dest, depth);
    }

    if let Some((nuspec, _)) = files
        .iter()
        .find(|(path, _)| is(path, "nuspec") && path.parent() == Some(dest))
    {
        // Squirrel and Velopack: the app is below `lib`.
        let nuspec = fs::read(nuspec)?;
        let nuspec = String::from_utf8_lossy(&nuspec);
        let name = text(&nuspec, "id").unwrap_or_default().to_owned();
        let lib = only_folder(&below("lib"))?.context("the package has no app inside")?;
        keep_only(dest, &lib)?;
        decode_names(dest)?;
        return Ok(name);
    }

    // Packages at the top of the archive, or one setup that is most of it.
    let packages: Vec<_> = files
        .iter()
        .filter(|(path, _)| is(path, "msi") && path.parent() == Some(dest))
        .map(|(path, _)| path.clone())
        .collect();
    if !packages.is_empty() {
        let inner = dest.with_extension(depth.to_string());
        let name = msi::unpack(packages.into_iter(), &inner)?;
        fs::remove_dir_all(dest)?;
        fs::rename(&inner, dest)?;
        return Ok(name);
    }
    let whole: u64 = files.iter().map(|(_, size)| size).sum();
    if let Some((path, size)) = files.iter().max_by_key(|(_, size)| size)
        && size * 2 > whole
        && let Some(name) = unpack_inner(path, dest, depth)?
    {
        return Ok(name);
    }

    // Firefox and its relatives: the app beside the program that installs it.
    if below("core").is_dir() && below("setup.exe").is_file() {
        keep_only(dest, &below("core"))?;
        return Ok(String::new());
    }
    let mut name = String::new();
    while let Some(folder) = only_folder(dest)? {
        // Chromium's is always called `Chrome-bin`.
        let called = folder.file_name().unwrap_or_default().to_string_lossy();
        name = if called.ends_with("-bin") {
            String::new()
        } else {
            called.into_owned()
        };
        keep_only(dest, &folder)?;
    }
    Ok(name)
}

/// Replace what is in `dest` by the app in the setup `path` below it. `None`,
/// and nothing changed, when it is no setup after all.
fn unpack_inner(path: &Path, dest: &Path, depth: u32) -> Result<Option<String>> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let inner = dest.with_extension(depth.to_string());
    let name = unpack(&bytes, path, &inner, depth + 1)?;
    if name.is_some() {
        fs::remove_dir_all(dest)?;
        fs::rename(&inner, dest)?;
    }
    Ok(name)
}

fn unpack_file(path: &Path, dest: &Path, depth: u32) -> Result<String> {
    unpack_inner(path, dest, depth)?
        .with_context(|| format!("{} is no package WIE can read", path.display()))
}

/// Whether `image` is an executable and not a DLL.
fn is_program(image: &[u8]) -> bool {
    const IMAGE_FILE_DLL: u32 = 0x2000;
    let flags = usize_at(image, 60).and_then(|header| u32_at(image, header.saturating_add(20)));
    image.starts_with(b"MZ") && flags.is_ok_and(|flags| flags >> 16 & IMAGE_FILE_DLL == 0)
}

/// Unpack the app `setup`, the content of the file at `path`, would install into
/// `dest`. Returns its name, empty when the setup has none that is certain, or
/// `None` when WIE does not know the format.
pub(super) fn unpack(setup: &[u8], path: &Path, dest: &Path, depth: u32) -> Result<Option<String>> {
    ensure!(depth < MAX_DEPTH, "too many setups inside one another");
    if let Some(mut package) = msi::open(setup) {
        if let Some(inner) = msi::setup_inside(&mut package) {
            return unpack(&inner, path, dest, depth + 1);
        }
        return msi::unpack(std::iter::once(path.to_owned()), dest).map(Some);
    }
    if [ZIP_FILE, SEVEN_ZIP, RAR]
        .iter()
        .any(|mark| setup.starts_with(mark))
    {
        unpack_archive(setup, dest)?;
        return settle(dest, depth).map(Some);
    }
    if !is_program(setup) {
        return Ok(None);
    }
    if let Some(inno) = inno::open(setup) {
        return inno::unpack(&inno, dest).map(Some);
    }
    if nsis::is_setup(setup) {
        return nsis::unpack(setup, dest).map(Some);
    }
    let headers = setup.get(..4096).unwrap_or(setup);
    if find(headers, b".wixburn").is_some() {
        return unpack_bundle(setup, dest).map(Some);
    }
    if let Some(files) = omaha(setup) {
        unpack_archive(&files?, dest)?;
        return settle(dest, depth).map(Some);
    }
    let mut archives = seven_zips(setup);
    let mut zip = zip(setup);
    if depth > 0 {
        // The app itself may carry a small archive.
        let most = |len: usize| len > setup.len() / 2;
        archives.retain(|archive| most(archive.len()));
        zip = zip.filter(|archive| most(archive.len()));
    }
    let mark: Vec<u8> = "POSTRUNPROGRAM"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    if !archives.is_empty() {
        for archive in archives {
            unpack_archive(archive, dest)?;
        }
    } else if find(setup, &mark).is_some()
        && let Some(cabinet) = cabinet::inside(setup).first()
    {
        // Windows' own IExpress.
        cabinet::unpack(cabinet, dest)?;
    } else if let Some(archive) = (0..setup.len())
        .step_by(512)
        .filter_map(|start| setup.get(start..))
        .find(|rest| rest.starts_with(RAR))
    {
        unpack_archive(archive, dest)?;
    } else if let Some(archive) = zip {
        unpack_archive(archive, dest)?;
    } else {
        return Ok(None);
    }
    settle(dest, depth).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_a_package_are_decoded() {
        assert_eq!(percent_decoded("a%20b%C3%A9.dll"), "a b\u{e9}.dll");
        for kept in ["100%", "%zz", "%2", "%\u{e9}", "%FF"] {
            assert_eq!(percent_decoded(kept), kept);
        }
    }

    #[test]
    fn a_manifest_is_read() {
        let xml = "<Payloads/><Payload Id=\"a\" Name='x'>\n<Payload\n Name=\"b &amp;lt; &quot;c&quot;\"/>\
                   <Name> App </Name>";
        let names: Vec<_> = tags(xml, "Payload")
            .map(|tag| attribute(tag, "Name"))
            .collect();
        assert_eq!(names, [None, Some("b &lt; \"c\"".to_owned())]);
        assert_eq!(text(xml, "Name"), Some("App"));
        assert_eq!(text(xml, "Missing"), None);
    }
}
