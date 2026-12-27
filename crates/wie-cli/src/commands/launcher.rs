//! A macOS application for each installed program, in `~/Applications`.
//!
//! The bundle gives the program its own name and icon in the Dock, Finder and
//! Spotlight. It holds no code: a script starts `wie` through a link inside the
//! bundle, because macOS takes a process for the application its executable's
//! path lies in.

use crate::gui::identity::{GuiIdentity, icns};
use anyhow::{Context, Result, bail};
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

/// Names the installed folder a bundle starts. Only a bundle that has it is ever
/// replaced or removed.
const MARKER: &str = "Contents/Resources/wie-program";

/// `~/Applications`, or `None` when the bottle is not the user's own.
pub(super) fn applications_dir() -> Option<PathBuf> {
    if wie_runtime::host::bottle_root_from_env().is_some() {
        return None;
    }
    Some(std::env::home_dir()?.join("Applications"))
}

/// Make the application that starts `exe` of the program in `program_dir`.
pub(super) fn create(
    applications: &Path,
    wie: &Path,
    program_dir: &Path,
    exe: &Path,
) -> Result<PathBuf> {
    let folder = program_dir
        .file_name()
        .and_then(|name| name.to_str())
        .context("the program's folder has no name")?;
    // A name the program had before must not stay behind.
    remove(applications, program_dir)?;

    let identity = GuiIdentity::load(exe);
    // Finder shows a ':' as '/', and hides a name that starts with a dot.
    let name = identity.name.replace(['/', ':'], "-");
    let name = name.trim_matches(['.', ' ']);
    let name = if name.is_empty() { folder } else { name };
    let bundle = applications.join(format!("{name}.app"));
    if bundle.symlink_metadata().is_ok() {
        bail!("{} exists and is not WIE's", bundle.display());
    }

    let macos = bundle.join("Contents/MacOS");
    let resources = bundle.join("Contents/Resources");
    fs::create_dir_all(&macos)?;
    fs::create_dir_all(&resources)?;
    // First, so that a bundle left half made is still known as ours.
    fs::write(
        bundle.join(MARKER),
        program_dir.as_os_str().as_encoded_bytes(),
    )?;
    symlink(wie, macos.join("wie"))?;
    let script = macos.join("launch");
    fs::write(&script, launch_script(folder))?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    if let Some(icon) = identity.icon.as_ref().and_then(icns) {
        fs::write(resources.join("icon.icns"), icon)?;
    }
    fs::write(bundle.join("Contents/Info.plist"), info_plist(name, folder))?;
    Ok(bundle)
}

/// Remove the applications that start the program in `program_dir`.
pub(super) fn remove(applications: &Path, program_dir: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(applications) else {
        return Ok(());
    };
    for bundle in entries.flatten().map(|entry| entry.path()) {
        if fs::read(bundle.join(MARKER))
            .is_ok_and(|dir| dir == program_dir.as_os_str().as_encoded_bytes())
        {
            fs::remove_dir_all(&bundle)
                .with_context(|| format!("failed to remove {}", bundle.display()))?;
        }
    }
    Ok(())
}

fn launch_script(folder: &str) -> String {
    let folder = folder.replace('\'', r"'\''");
    format!(
        r#"#!/bin/sh
wie="${{0%/*}}/wie"
[ -x "$wie" ] || exec osascript -e 'display alert "WIE was moved or removed" message "Install the program again with wie install."'
exec "$wie" run --gui -- '{folder}'
"#
    )
}

fn info_plist(name: &str, folder: &str) -> String {
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    // An identifier takes letters, digits, '-' and '.' only.
    let id: String = folder
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let name = escape(name);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key><string>launch</string>
	<key>CFBundleIconFile</key><string>icon</string>
	<key>CFBundleIdentifier</key><string>wie.program.{id}</string>
	<key>CFBundleName</key><string>{name}</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>NSMicrophoneUsageDescription</key><string>{name} records sound.</string>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn a_program_gets_one_application_and_another_ones_stays() {
        let root = TempDir::new("wie-launcher");
        let applications = root.path().join("Applications");
        let program = root.path().join("It's <A> & B");
        fs::create_dir_all(&program).unwrap();
        let exe = program.join("tool.exe");
        fs::write(&exe, b"MZ").unwrap();
        // A stand-in for `wie` that shows what it was asked to run.
        let wie = root.path().join("wie");
        fs::write(&wie, "#!/bin/sh\necho \"$@\"\n").unwrap();
        fs::set_permissions(&wie, fs::Permissions::from_mode(0o755)).unwrap();

        // Installing again replaces the application.
        let bundle = create(&applications, &wie, &program, &exe).unwrap();
        assert_eq!(create(&applications, &wie, &program, &exe).unwrap(), bundle);
        assert_eq!(bundle, applications.join("tool.app"));
        let ran = std::process::Command::new(bundle.join("Contents/MacOS/launch"))
            .output()
            .unwrap();
        assert_eq!(ran.stdout, b"run --gui -- It's <A> & B\n");
        let plist = std::process::Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(bundle.join("Contents/Info.plist"))
            .status()
            .unwrap();
        assert!(plist.success());

        remove(&applications, &program).unwrap();
        assert!(!bundle.exists());
        assert!(wie.exists(), "the link went, not what it leads to");

        // The user's own application of that name is left alone.
        fs::create_dir_all(bundle.join("Contents")).unwrap();
        assert!(create(&applications, &wie, &program, &exe).is_err());
        remove(&applications, &program).unwrap();
        assert!(bundle.exists());
    }
}
