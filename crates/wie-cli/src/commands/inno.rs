//! Reads the files out of an Inno Setup program without running it.
//!
//! shortcut: like [`super::nsis`], only the files, whatever component, task or
//! check they depend on; no registry values, shortcuts or post-install steps.

use anyhow::{Context, Result};
use innospect::InnoInstaller;
use std::path::Path;

use super::nsis::{below_install_dir, is_x64, place};

/// `None` when `setup` is no Inno Setup program.
pub(super) fn open(setup: &[u8]) -> Option<InnoInstaller<'_>> {
    InnoInstaller::from_bytes(setup).ok()
}

/// Where `destination` is in the install folder of `app`: `rest` of the path,
/// without the folder. VS Code and its relatives work out the folder and the
/// program's name in script code, which only a run could evaluate; such a folder
/// is taken for the install folder, and such a program is given the app's name.
fn below_app(destination: &str, app: &str, bytes: &[u8]) -> Option<String> {
    let rest = destination.strip_prefix("{app}").or_else(|| {
        let (_, rest) = destination.strip_prefix("{code:")?.split_once('}')?;
        Some(rest)
    })?;
    if rest.starts_with("\\{code:") && is_x64(bytes) && !app.is_empty() {
        return Some(format!("\\{app}.exe"));
    }
    // A brace that is part of a name is doubled; any other names a constant.
    let plain = rest.replace("{{", "\0");
    (!plain.contains('{')).then(|| plain.replace('\0', "{"))
}

/// Unpack the files `setup` would install into `dest`, and return the name of
/// the folder it would install them to, empty when a script works it out.
pub(super) fn unpack(setup: &InnoInstaller<'_>, dest: &Path) -> Result<String> {
    let folder = setup
        .header()
        .and_then(|header| header.default_dir_name())
        .and_then(|folder| folder.rsplit('\\').next())
        .filter(|folder| !folder.contains('{'))
        .unwrap_or_default();
    for file in setup.extract_files() {
        let (file, bytes) = file.context("failed to read a file of the setup program")?;
        if let Some(rest) = below_app(&file.destination, folder, &bytes)
            && let Some(path) = below_install_dir(&rest)?
        {
            place(&dest.join(path), &bytes)?;
        }
    }
    Ok(folder.to_owned())
}

#[cfg(test)]
mod tests {
    use super::below_app;

    #[test]
    fn a_computed_folder_and_program_name_stand_for_the_app() {
        let mut x64 = vec![0u8; 80];
        x64[60] = 64;
        x64[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        let below = |path, bytes: &[u8]| below_app(path, "Editor", bytes);
        assert_eq!(below("{app}\\a.dll", &x64).as_deref(), Some("\\a.dll"));
        assert_eq!(below("{code:Dir}\\b\\c", b"").as_deref(), Some("\\b\\c"));
        assert_eq!(
            below("{code:Dir}\\{code:Exe}", &x64).as_deref(),
            Some("\\Editor.exe")
        );
        assert_eq!(below("{app}\\a{{b}.x", b"").as_deref(), Some("\\a{b}.x"));
        assert_eq!(below("{app}\\{language}.x", b""), None);
        assert_eq!(below("{tmp}\\helper.exe", &x64), None);
    }
}
