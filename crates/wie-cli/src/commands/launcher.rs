//! A macOS application for each installed program, in `~/Applications` with a
//! ` (WIE)` suffix so users and launchers can distinguish it from native apps.
//!
//! The bundle gives the program its own name and icon in the Dock, Finder and
//! Spotlight. It holds no code: a script starts `wie` through a link inside the
//! bundle, because macOS takes a process for the application its executable's
//! path lies in.

use crate::gui::identity::{GuiIdentity, icns};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

/// Names the installed folder a bundle starts. Only a bundle that has it is ever
/// replaced or removed.
const MARKER: &str = "Contents/Resources/wie-program";
/// Display name of the bundle, kept beside [`MARKER`] so `Info.plist` can be
/// regenerated when the guest registers custom URL schemes.
const NAME_FILE: &str = "Contents/Resources/wie-name";
/// One lowercased URL scheme per line registered via `CFBundleURLTypes`.
const SCHEMES_FILE: &str = "Contents/Resources/wie-schemes";

/// `~/Applications`, or `None` when the bottle is not the user's own.
pub(crate) fn applications_dir() -> Option<PathBuf> {
    if wie_runtime::host::bottle_root_from_env().is_some() {
        return None;
    }
    Some(std::env::home_dir()?.join("Applications"))
}

/// If `argv0` is the `Contents/MacOS/wie` executable inside a WIE `.app`
/// bundle, return the installed program directory recorded in `wie-program`.
pub fn bundle_program_dir(argv0: &Path) -> Option<PathBuf> {
    let contents = argv0.parent()?.parent()?;
    let raw = fs::read(contents.join("Resources/wie-program")).ok()?;
    let text = std::str::from_utf8(&raw).ok()?.trim();
    (!text.is_empty()).then(|| PathBuf::from(text))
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
    let display_name = if name.ends_with(" (WIE)") {
        name.to_owned()
    } else {
        format!("{name} (WIE)")
    };
    let bundle = applications.join(format!("{display_name}.app"));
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
    fs::write(bundle.join(NAME_FILE), &display_name)?;
    // Copy (APFS copy-on-write clone) rather than symlink: macOS LaunchServices
    // resolves `CFBundleExecutable` symlinks before setting `argv[0]`, which
    // would hide the `.app` bundle from `bundle_program_dir` and break `kAEGetURL`.
    fs::copy(wie, macos.join("wie"))?;
    if let Some(icon) = identity.icon.as_ref().and_then(icns) {
        fs::write(resources.join("icon.icns"), icon)?;
    }
    fs::write(
        bundle.join("Contents/Info.plist"),
        info_plist(&display_name, folder, &[]),
    )?;
    Ok(bundle)
}

/// Register a custom URL scheme (e.g. `x-github-desktop-auth`) on the macOS
/// `.app` bundle for `program_dir` and refresh LaunchServices. Returns `true`
/// when `scheme` was newly added.
pub(crate) fn register_url_scheme(
    applications: &Path,
    program_dir: &Path,
    scheme: &str,
) -> Result<bool> {
    let scheme = scheme.trim().to_ascii_lowercase();
    if scheme.is_empty() {
        return Ok(false);
    }
    let Some((bundle, marker_dir)) = find_bundle(applications, program_dir) else {
        return Ok(false);
    };
    let schemes_path = bundle.join(SCHEMES_FILE);
    let mut schemes: Vec<String> = fs::read_to_string(&schemes_path)
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_ascii_lowercase())
        .filter(|line| !line.is_empty())
        .collect();
    if schemes.iter().any(|existing| existing == &scheme) {
        return Ok(false);
    }
    schemes.push(scheme);
    schemes.sort();
    schemes.dedup();
    fs::write(&schemes_path, format!("{}\n", schemes.join("\n")))?;

    let folder = marker_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("app");
    let name = fs::read_to_string(bundle.join(NAME_FILE))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            bundle
                .file_stem()
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| folder.to_owned());
    fs::write(
        bundle.join("Contents/Info.plist"),
        info_plist(&name, folder, &schemes),
    )?;
    #[cfg(not(test))]
    drop(
        std::process::Command::new(
            "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
        )
        .args(["-f"])
        .arg(&bundle)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status(),
    );
    Ok(true)
}

fn find_bundle(applications: &Path, program_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let entries = fs::read_dir(applications).ok()?;
    for bundle in entries.flatten().map(|entry| entry.path()) {
        let Ok(raw) = fs::read(bundle.join(MARKER)) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        let marker_dir = PathBuf::from(text.trim());
        if program_dir == marker_dir || program_dir.starts_with(&marker_dir) {
            return Some((bundle, marker_dir));
        }
    }
    None
}

/// Remove the applications that start the program in `program_dir`, including
/// any legacy bundle left in the old `WIE/` subfolder.
pub(super) fn remove(applications: &Path, program_dir: &Path) -> Result<()> {
    for dir in [applications.to_path_buf(), applications.join("WIE")] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for bundle in entries.flatten().map(|entry| entry.path()) {
            if fs::read(bundle.join(MARKER))
                .is_ok_and(|marker| marker == program_dir.as_os_str().as_encoded_bytes())
            {
                fs::remove_dir_all(&bundle)
                    .with_context(|| format!("failed to remove {}", bundle.display()))?;
            }
        }
    }
    Ok(())
}

fn info_plist(name: &str, folder: &str, schemes: &[String]) -> String {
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
    let url_types = if schemes.is_empty() {
        String::new()
    } else {
        let mut items = String::new();
        for scheme in schemes {
            let escaped = escape(scheme);
            items.push_str(&format!("\t\t\t\t<string>{escaped}</string>\n"));
        }
        format!(
            "\t<key>CFBundleURLTypes</key>\n\t<array>\n\t\t<dict>\n\t\t\t<key>CFBundleURLName</key><string>wie.program.{id}</string>\n\t\t\t<key>CFBundleURLSchemes</key>\n\t\t\t<array>\n{items}\t\t\t</array>\n\t\t</dict>\n\t</array>\n"
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key><string>wie</string>
	<key>CFBundleIconFile</key><string>icon</string>
	<key>CFBundleIdentifier</key><string>wie.program.{id}</string>
	<key>CFBundleName</key><string>{name}</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>NSMicrophoneUsageDescription</key><string>{name} records sound.</string>
{url_types}</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::os::unix::fs::PermissionsExt as _;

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
        assert_eq!(bundle, applications.join("tool (WIE).app"));
        assert_eq!(
            bundle_program_dir(&bundle.join("Contents/MacOS/wie")).as_deref(),
            Some(program.as_path())
        );
        assert!(register_url_scheme(&applications, &program, "x-github-desktop-auth").unwrap());
        assert!(
            !register_url_scheme(&applications, &program, "x-github-desktop-auth").unwrap(),
            "duplicate scheme is a no-op"
        );
        let plist_text = fs::read_to_string(bundle.join("Contents/Info.plist")).unwrap();
        assert!(plist_text.contains("<string>x-github-desktop-auth</string>"));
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
