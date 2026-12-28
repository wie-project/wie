//! Reads the files out of a Windows Installer package (`.msi`).
//!
//! shortcut: like [`super::nsis`], only the files, of every feature; no registry
//! values, shortcuts, services or custom actions.

use anyhow::{Context, Result, ensure};
use msi::{Package, Select, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read as _};
use std::path::{Path, PathBuf};

use super::cabinet;
use super::nsis::{below_install_dir, place};

type Msi<'a> = Package<Cursor<&'a [u8]>>;

/// `None` when `setup` is no Windows Installer package.
pub(super) fn open(setup: &[u8]) -> Option<Msi<'_>> {
    Package::open(Cursor::new(setup)).ok()
}

/// The `columns` of every row of `table`, as text, empty where there is none.
fn rows<const N: usize>(
    package: &mut Msi<'_>,
    table: &str,
    columns: [&str; N],
) -> Result<Vec<[String; N]>> {
    let rows = package
        .select_rows(Select::table(table).columns(&columns))
        .with_context(|| format!("the package has no usable {table} table"))?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    // The query fails on a missing column, so every row has all of them.
    Ok(rows
        .map(|row| std::array::from_fn(|index| text(&row[index])))
        .collect())
}

/// The long name in `short|long`, of the target in `target:source`.
fn long_name(name: &str) -> &str {
    let target = name.split(':').next().unwrap_or_default();
    target.rsplit('|').next().unwrap_or_default()
}

/// The folders from the one programs go to down to `directory`, or `None` when
/// it is in another system folder.
fn folders(
    directories: &HashMap<String, (String, String)>,
    directory: &str,
) -> Option<Vec<String>> {
    let mut path = Vec::new();
    let mut id = directory;
    // More levels than any path has: the table may name itself as its parent.
    for _ in 0..64 {
        let (parent, name) = directories.get(id)?;
        if parent.is_empty() || parent == id {
            break;
        }
        // A merge module adds its own identifier: `SystemFolder.1A2B...`.
        let system = id.split('.').next().unwrap_or_default();
        if parent == "TARGETDIR" && system.ends_with("Folder") {
            let programs = [
                "ProgramFiles64Folder",
                "ProgramFilesFolder",
                "LocalAppDataFolder",
            ];
            if !programs.contains(&system) {
                return None;
            }
            break;
        }
        if long_name(name) != "." {
            path.push(long_name(name).to_owned());
        }
        id = parent;
    }
    path.reverse();
    Some(path)
}

/// A file of a package: its data, the folders it goes to and its name.
type PackageFile = (PathBuf, Vec<String>, String);

/// The files of `package`, whose cabinets are inside it or in the folder
/// `beside`, with their data below `dest`.
fn package_files(package: &mut Msi<'_>, beside: &Path, dest: &Path) -> Result<Vec<PackageFile>> {
    // A package of a bundle may only set something up.
    if !package.has_table("File") || !package.has_table("Media") {
        return Ok(Vec::new());
    }
    let directories = rows(
        package,
        "Directory",
        ["Directory", "Directory_Parent", "DefaultDir"],
    )?;
    let directories: HashMap<_, _> = directories
        .into_iter()
        .map(|[id, parent, name]| (id, (parent, name)))
        .collect();
    let components: HashMap<_, _> = rows(package, "Component", ["Component", "Directory_"])?
        .into_iter()
        .map(|[component, directory]| (component, directory))
        .collect();
    let mut files = Vec::new();
    for [key, component, name] in rows(package, "File", ["File", "Component_", "FileName"])? {
        let directory = components.get(&component).map_or("", String::as_str);
        if let Some(path) = folders(&directories, directory)
            && let Some(key) = below_install_dir(&format!("\\{key}"))?
        {
            files.push((dest.join(key), path, long_name(&name).to_owned()));
        }
    }
    if !files.is_empty() {
        unpack_cabinets(package, beside, dest)?;
    }
    Ok(files)
}

/// The setup program in a package that installs no file itself, but starts one it
/// carries, as Chrome's does.
pub(super) fn setup_inside(package: &mut Msi<'_>) -> Option<Vec<u8>> {
    if package.has_table("File") && !rows(package, "File", ["File"]).ok()?.is_empty() {
        return None;
    }
    let names: Vec<_> = package.streams().collect();
    let programs = names
        .iter()
        .filter(|name| name.starts_with("Binary."))
        .filter_map(|name| {
            let mut bytes = Vec::new();
            let _len = package
                .read_stream(name)
                .ok()?
                .read_to_end(&mut bytes)
                .ok()?;
            Some(bytes)
        });
    programs.max_by_key(Vec::len)
}

/// Unpack the files of `packages`, which belong to one app, into `dest`, and
/// return the name of the folder they would install them to.
pub(super) fn unpack(packages: impl Iterator<Item = PathBuf>, dest: &Path) -> Result<String> {
    // Out of `dest`, where a file of the app could have the name of a key.
    let cabinets = dest.with_extension("cabinets");
    let placed = unpack_packages(packages, &cabinets, dest);
    if cabinets.exists() {
        fs::remove_dir_all(&cabinets)
            .with_context(|| format!("failed to remove {}", cabinets.display()))?;
    }
    placed
}

fn unpack_packages(
    packages: impl Iterator<Item = PathBuf>,
    cabinets: &Path,
    dest: &Path,
) -> Result<String> {
    let mut files = Vec::new();
    let mut product = String::new();
    for (index, path) in packages.enumerate() {
        let bytes =
            fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
        let mut package = open(&bytes)
            .with_context(|| format!("{} is no Windows Installer package", path.display()))?;
        let beside = path.parent().unwrap_or(&path);
        let of_package = package_files(&mut package, beside, &cabinets.join(index.to_string()))
            .with_context(|| format!("failed to unpack {}", path.display()))?;
        if index == 0 {
            let properties = rows(&mut package, "Property", ["Property", "Value"])?;
            let name = properties
                .into_iter()
                .find(|[name, _]| name == "ProductName");
            product = name.map(|[_, value]| value).unwrap_or_default();
        } else {
            // None of them names the whole.
            product.clear();
        }
        files.extend(of_package);
    }
    ensure!(
        !files.is_empty(),
        "the package only adds system files; WIE brings the Microsoft runtimes itself"
    );
    let common = common_folders(&files);
    for (source, path, name) in &files {
        let inside = path.get(common.len()..).unwrap_or_default().join("\\");
        let Some(target) = below_install_dir(&format!("\\{inside}\\{name}"))? else {
            continue;
        };
        let bytes =
            fs::read(source).with_context(|| format!("the package has no data for {name}"))?;
        place(&dest.join(target), &bytes)?;
    }
    Ok(common.last().cloned().unwrap_or(product))
}

/// The folders every file is in: the app's own, below its maker's.
fn common_folders(files: &[PackageFile]) -> Vec<String> {
    let mut paths = files.iter().map(|(_, path, _)| path);
    let mut common = paths.next().cloned().unwrap_or_default();
    for path in paths {
        let same = common.iter().zip(path).take_while(|(a, b)| a == b).count();
        common.truncate(same);
    }
    common
}

/// Unpack the cabinets of the package, whose files are named by their key.
fn unpack_cabinets(package: &mut Msi<'_>, beside: &Path, dest: &Path) -> Result<()> {
    let media = rows(package, "Media", ["Cabinet"])?;
    let cabinets = media.iter().filter(|[cabinet]| !cabinet.is_empty());
    let mut found = false;
    for [cabinet] in cabinets {
        let mut bytes = Vec::new();
        if let Some(stream) = cabinet.strip_prefix('#') {
            let _len = package
                .read_stream(stream)
                .with_context(|| format!("the package lacks its cabinet {stream}"))?
                .read_to_end(&mut bytes)?;
        } else {
            let name = below_install_dir(&format!("\\{cabinet}"))?;
            let path = beside.join(name.context("a cabinet of the package has no name")?);
            bytes = fs::read(&path).with_context(|| {
                format!(
                    "the package keeps its files beside it, in {}",
                    path.display()
                )
            })?;
        }
        cabinet::unpack(&bytes, dest)?;
        found = true;
    }
    ensure!(
        found,
        "the package keeps its files beside it without a cabinet, which WIE cannot read"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn a_directory_is_resolved_from_the_program_folder_down() {
        let table = [
            ("TARGETDIR", "", "SourceDir"),
            ("ProgramFiles64Folder", "TARGETDIR", "PFiles"),
            ("Maker", "ProgramFiles64Folder", "MAKER~1|The Maker"),
            ("INSTALLFOLDER", "Maker", "App:src"),
            ("Same", "INSTALLFOLDER", "."),
            ("Lib", "Same", "lib"),
            ("System64Folder.1A2B", "TARGETDIR", "Sys"),
            ("InSystem", "System64Folder.1A2B", "x"),
            ("A", "B", "a"),
            ("B", "A", "b"),
        ];
        let table =
            table.map(|(id, parent, name)| (id.to_owned(), (parent.to_owned(), name.to_owned())));
        let table = HashMap::from(table);
        let path = |id| folders(&table, id).map(|path| path.join("/"));
        assert_eq!(path("Lib").as_deref(), Some("The Maker/App/lib"));
        assert_eq!(path("InSystem"), None);
        assert_eq!(path("Missing"), None);
        // A loop ends.
        assert!(path("A").is_some());
        let file = |id| (PathBuf::new(), folders(&table, id).unwrap(), String::new());
        let common = common_folders(&[file("Lib"), file("Same")]);
        assert_eq!(common, ["The Maker", "App"]);
    }

    #[test]
    fn a_cabinet_beside_the_package_is_read() {
        let mut file = Cursor::new(Vec::new());
        let mut package = Package::create(::msi::PackageType::Installer, &mut file).unwrap();
        let columns = vec![
            ::msi::Column::build("DiskId").primary_key().int16(),
            ::msi::Column::build("Cabinet").nullable().string(255),
        ];
        package.create_table("Media", columns).unwrap();
        let row = vec![Value::from(1), Value::from("app.cab")];
        let row = ::msi::Insert::into("Media").row(row);
        package.insert_rows(row).unwrap();
        package.flush().unwrap();
        drop(package);
        let bytes = file.into_inner();

        let (beside, dest) = (TempDir::new("wie-msi"), TempDir::new("wie-msi-files"));
        let mut package = open(&bytes).unwrap();
        let error = unpack_cabinets(&mut package, beside.path(), dest.path()).unwrap_err();
        assert!(error.to_string().contains("app.cab"), "{error}");
        let cabinet = cabinet::tests::cabinet(b"program", &[("key", 0..7)]);
        fs::write(beside.path().join("app.cab"), cabinet).unwrap();
        unpack_cabinets(&mut package, beside.path(), dest.path()).unwrap();
        assert_eq!(fs::read(dest.path().join("key")).unwrap(), b"program");
    }
}
