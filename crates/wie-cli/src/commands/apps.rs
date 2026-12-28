//! Single-bottle app management (`wie install`, `wie setup`, `wie apps`, `wie uninstall`)
//! and in-bottle target resolution for `wie run`.
//!
//! WIE uses one default bottle (`~/Library/Application Support/WIE/bottle`,
//! overridable via `WIE_ROOT` for tests/CI). The bottle is created and seeded
//! lazily the first time WIE needs the guest filesystem. Installed apps live
//! under `{bottle}/drive_c/Program Files/<name>/`.

use crate::commands::util::write_line;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead as _, IsTerminal, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use wie_runtime::host::{
    VolumeConfig, bottle_guest_path_to_host, bottle_root_from_env, drive_letter,
    global_bottle_root, host_path_to_guest, seed_default_skeleton,
};

/// Default bottle root: `WIE_ROOT` when set, otherwise the per-user app-data
/// bottle (`~/Library/Application Support/WIE/bottle`).
#[must_use]
pub fn default_bottle_root() -> PathBuf {
    bottle_root_from_env().unwrap_or_else(global_bottle_root)
}

/// `{bottle_root}/drive_c` — the guest `C:\` volume.
#[must_use]
pub fn drive_c_dir(bottle_root: &Path) -> PathBuf {
    bottle_root.join("drive_c")
}

/// `{bottle_root}/drive_c/Program Files` — where `wie install` places apps.
fn program_files_dir(bottle_root: &Path) -> PathBuf {
    drive_c_dir(bottle_root).join("Program Files")
}

/// System skeleton directory under `Program Files` that is not a user app.
const SYSTEM_COMMON_FILES: &str = "common files";

/// Per-app preference file storing the relative path to the default `.exe`
/// when an installed folder contains multiple executables.
pub(super) const PREFERRED_EXE_FILE: &str = ".wie-exe";

/// Read the saved default executable preference for an installed app, if
/// present and still pointing to a regular file inside `app_dir`.
fn read_preferred_exe(app_dir: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(app_dir.join(PREFERRED_EXE_FILE)).ok()?;
    let rel = raw.trim();
    if rel.is_empty() {
        return None;
    }
    let candidate = app_dir.join(rel);
    if candidate.is_file() && is_under(&candidate, app_dir) {
        Some(candidate)
    } else {
        None
    }
}

/// Persist the chosen default executable (as a path relative to `app_dir`) in
/// `{app_dir}/.wie-exe`.
fn write_preferred_exe(app_dir: &Path, exe: &Path) -> Result<()> {
    let rel = exe
        .strip_prefix(app_dir)
        .with_context(|| format!("{} is not inside {}", exe.display(), app_dir.display()))?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    fs::write(app_dir.join(PREFERRED_EXE_FILE), format!("{rel_str}\n")).with_context(|| {
        format!(
            "failed to save default exe preference in {}",
            app_dir.display()
        )
    })?;
    Ok(())
}

/// Resolve an explicit `--exe <relpath>` inside `app_dir` (exact relative path
/// or case-insensitive basename match among the app's `.exe`s).
fn resolve_explicit_app_exe(app_dir: &Path, exe_arg: &str) -> Result<PathBuf> {
    let normalized = exe_arg.replace('\\', "/");
    let direct = app_dir.join(&normalized);
    if direct.is_file() && is_under(&direct, app_dir) {
        return Ok(direct);
    }
    let needle = normalized.to_ascii_lowercase();
    let exes = collect_app_exes(app_dir);
    let matches: Vec<&PathBuf> = exes
        .iter()
        .filter(|p| {
            let rel_match = p.strip_prefix(app_dir).ok().is_some_and(|r| {
                r.to_string_lossy().replace('\\', "/").to_ascii_lowercase() == needle
            });
            let name_match = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase() == needle);
            rel_match || name_match
        })
        .collect();
    match matches.as_slice() {
        [only] => Ok((*only).clone()),
        [] => bail!(
            "executable '{exe_arg}' not found inside installed app ({})",
            app_dir.display()
        ),
        many => {
            let listing: Vec<String> = many
                .iter()
                .filter_map(|p| p.strip_prefix(app_dir).ok())
                .map(|p| format!("    {}", p.display()))
                .collect();
            bail!("ambiguous --exe '{exe_arg}':\n{}", listing.join("\n"));
        }
    }
}

/// Interactive picker for choosing a default executable when an installed
/// folder has multiple `.exe`s. Returns `None` if stdin is not a TTY or the
/// user cancels (`q` / EOF).
fn prompt_select_exe(
    app_name: &str,
    app_dir: &Path,
    candidates: &[PathBuf],
) -> Result<Option<PathBuf>> {
    if !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    let labels: Vec<String> = candidates
        .iter()
        .map(|path| {
            path.strip_prefix(app_dir)
                .unwrap_or(path)
                .display()
                .to_string()
        })
        .collect();
    eprintln!("Select default executable for '{app_name}':");
    for (idx, label) in labels.iter().enumerate() {
        let default = if idx == 0 { " (default)" } else { "" };
        eprintln!("  {}. {label}{default}", idx + 1);
    }
    eprintln!("Enter a number, or 'q' to cancel:");
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line.context("failed to read executable selection")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(candidates.first().cloned());
        }
        if trimmed.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        match trimmed.parse::<usize>() {
            Ok(number) if (1..=candidates.len()).contains(&number) => {
                return Ok(candidates.get(number - 1).cloned());
            }
            _ => eprintln!(
                "Invalid selection '{trimmed}': enter 1-{}, 'q' to cancel, or press Enter for the default",
                candidates.len()
            ),
        }
    }
    Ok(None)
}

/// Return `true` if `exe` is a Windows GUI PE (`IMAGE_SUBSYSTEM_WINDOWS_GUI` = 2).
/// Reads only the PE header (no full-file load). Returns `false` on any I/O or
/// format mismatch so non-PE / CUI binaries stay in non-GUI mode.
#[must_use]
pub fn is_gui_subsystem_pe(exe: &Path) -> bool {
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    let Ok(mut file) = fs::File::open(exe) else {
        return false;
    };
    let mut dos = [0u8; 64];
    if file.read_exact(&mut dos).is_err() || &dos[0..2] != b"MZ" {
        return false;
    }
    let lfanew = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
    if file.seek(SeekFrom::Start(u64::from(lfanew))).is_err() {
        return false;
    }
    // PE signature (4) + COFF header (20) + Optional header through Subsystem (70).
    let mut pe = [0u8; 94];
    if file.read_exact(&mut pe).is_err() || &pe[0..4] != b"PE\0\0" {
        return false;
    }
    let magic = u16::from_le_bytes([pe[24], pe[25]]);
    if magic != 0x010B && magic != 0x020B {
        return false;
    }
    let subsystem = u16::from_le_bytes([pe[92], pe[93]]);
    subsystem == IMAGE_SUBSYSTEM_WINDOWS_GUI
}

/// Lazily create and seed the bottle's `drive_c` skeleton if it does not exist.
/// Idempotent: safe to call before every operation that needs the bottle FS.
pub fn ensure_bottle(bottle_root: &Path) -> Result<()> {
    fs::create_dir_all(drive_c_dir(bottle_root))
        .with_context(|| format!("failed to create bottle at {}", bottle_root.display()))?;
    seed_default_skeleton(bottle_root)
        .with_context(|| format!("failed to seed bottle at {}", bottle_root.display()))?;
    Ok(())
}

/// Validate an app directory name: one non-empty path component, no separators,
/// no `.` or `..`.
fn validate_app_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && !name.contains(std::path::MAIN_SEPARATOR);
    if !valid {
        bail!("invalid app name '{name}': must be a single directory name");
    }
    Ok(())
}

/// Recursively copy `src` to `dst` (regular files and directories only).
///
/// Symlinks are skipped, never followed, so a link cannot loop or escape the
/// source tree into the bottle.
fn copy_into(src: &Path, dst: &Path) -> Result<()> {
    let meta =
        fs::symlink_metadata(src).with_context(|| format!("failed to stat {}", src.display()))?;
    if meta.is_dir() {
        fs::create_dir_all(dst).with_context(|| format!("failed to create {}", dst.display()))?;
        for entry in
            fs::read_dir(src).with_context(|| format!("failed to read {}", src.display()))?
        {
            let entry = entry?;
            copy_into(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        fs::copy(src, dst)
            .with_context(|| format!("failed to copy {} → {}", src.display(), dst.display()))?;
        Ok(())
    } else {
        Ok(())
    }
}

/// Derive the default installed app name from a host path: directory basename
/// for a folder, file stem for a single file.
fn default_app_name(host_path: &Path, is_dir: bool) -> Result<String> {
    let raw = if is_dir {
        host_path.file_name()
    } else {
        host_path.file_stem().or_else(|| host_path.file_name())
    };
    let name = raw
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("cannot derive app name from {}", host_path.display()))?;
    validate_app_name(&name)?;
    Ok(name)
}

/// Install a host folder or executable into `{bottle_root}/drive_c/Program Files/<name>/`.
///
/// If `exe` is provided, records it in `.wie-exe` as the default executable.
/// Returns the resolved app name and destination directory inside `drive_c`.
pub fn install_into(
    bottle_root: &Path,
    host_path: &Path,
    name: Option<&str>,
    exe: Option<&str>,
    force: bool,
) -> Result<(String, PathBuf)> {
    let meta = fs::symlink_metadata(host_path)
        .with_context(|| format!("failed to stat {}", host_path.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "refusing to install symlink (pass the real path): {}",
            host_path.display()
        );
    }
    if !meta.is_dir() && !meta.is_file() {
        bail!(
            "install source must be a directory or regular file: {}",
            host_path.display()
        );
    }

    let app_name = match name {
        Some(explicit) => {
            validate_app_name(explicit)?;
            explicit.to_owned()
        }
        None => default_app_name(host_path, meta.is_dir())?,
    };

    ensure_bottle(bottle_root)?;

    let dest_dir = program_files_dir(bottle_root).join(&app_name);
    if dest_dir.exists() {
        if !force {
            bail!(
                "app '{app_name}' is already installed at {} (pass --force to overwrite)",
                dest_dir.display()
            );
        }
        fs::remove_dir_all(&dest_dir)
            .with_context(|| format!("failed to replace existing app '{app_name}'"))?;
    }

    if meta.is_dir() {
        copy_into(host_path, &dest_dir)?;
    } else {
        let file_name = host_path
            .file_name()
            .with_context(|| format!("file has no name: {}", host_path.display()))?;
        fs::create_dir_all(&dest_dir)
            .with_context(|| format!("failed to create {}", dest_dir.display()))?;
        copy_into(host_path, &dest_dir.join(file_name))?;
    }

    if let Some(explicit_exe) = exe {
        let chosen = resolve_explicit_app_exe(&dest_dir, explicit_exe)?;
        write_preferred_exe(&dest_dir, &chosen)?;
    } else {
        let exes = collect_app_exes(&dest_dir);
        if exes.len() > 1
            && let Some(matched) = find_stem_matching_exe(&app_name, &exes)
        {
            write_preferred_exe(&dest_dir, &matched)?;
        }
    }

    Ok((app_name, dest_dir))
}

/// CLI entry point for `wie install <path> [--name <name>] [--exe <relpath>] [--force]`.
pub fn install_command(
    host_path: &Path,
    name: Option<&str>,
    exe: Option<&str>,
    force: bool,
) -> Result<()> {
    let root = default_bottle_root();
    let (app_name, dest_dir) = install_into(&root, host_path, name, exe, force)?;
    register_app(&root, &app_name, &dest_dir)
}

/// Where a setup program works: a folder of its own in the bottle, outside
/// `Program Files`, where it would pass for an app.
fn setup_folder(bottle_root: &Path) -> PathBuf {
    drive_c_dir(bottle_root)
        .join("Temp")
        .join(format!("wie-setup-{}", std::process::id()))
}

/// Whether Windows runs `image` as a 64-bit program.
fn check_64_bit(path: &Path, image: Vec<u8>) -> Result<()> {
    let image = wie_pe::assembly_as_pe64(&image).unwrap_or(image);
    wie_pe::inspect_pe_bytes(path, &image).map(drop)
}

/// Install the app of a setup program by unpacking it, which works for the
/// 32-bit ones WIE cannot run and needs no wizard. `false` when the setup has to
/// run instead.
pub fn unpack_setup(bottle_root: &Path, setup: &Path) -> Result<bool> {
    let bytes = fs::read(setup).with_context(|| format!("failed to read {}", setup.display()))?;
    ensure_bottle(bottle_root)?;
    let folder = setup_folder(bottle_root);
    let placed = super::wrapped::unpack(&bytes, setup, &folder.join("app"), 0)
        .with_context(|| format!("failed to unpack {}", setup.display()))
        .and_then(|name| {
            name.map(|name| place_unpacked(bottle_root, setup, &folder.join("app"), &name))
                .transpose()
        });
    if folder.exists()
        && let Err(error) = fs::remove_dir_all(&folder)
    {
        eprintln!("wie: {} stays behind: {error}", folder.display());
    }
    let (app_name, dest_dir) = match placed {
        Ok(Some(placed)) => placed,
        Ok(None) => return Ok(false),
        // The setup may know better.
        Err(error) if check_64_bit(setup, bytes).is_ok() => {
            eprintln!("wie: {error:#}; running the setup instead");
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let mut out = std::io::stdout().lock();
    let _ = write_line(
        &mut out,
        "unpacked the setup's files instead of running it: no registry entries, shortcuts \
         or extra runtimes were added",
    )?;
    drop(out);
    register_app(bottle_root, &app_name, &dest_dir)?;
    Ok(true)
}

/// Move an unpacked app into `Program Files`, under the name its setup gives
/// it, or else that of the program its setup is named after, or its largest one.
fn place_unpacked(
    bottle_root: &Path,
    setup: &Path,
    folder: &Path,
    name: &str,
) -> Result<(String, PathBuf)> {
    let mut exes = collect_app_exes(folder);
    exes.retain(|exe| fs::read(exe).is_ok_and(|image| check_64_bit(exe, image).is_ok()));
    let setup_name = setup.file_name().unwrap_or_default();
    let setup_name = setup_name.to_string_lossy().to_ascii_lowercase();
    let main = exes.iter().max_by_key(|exe| {
        let stem = exe.file_stem().unwrap_or_default().to_string_lossy();
        let same = setup_name.starts_with(&stem.to_ascii_lowercase());
        let named_after = if same { stem.len() } else { 0 };
        (named_after, fs::metadata(exe).map_or(0, |meta| meta.len()))
    });
    let Some(main) = main else {
        bail!("{} installs no 64-bit program", setup.display());
    };
    let app_name = if validate_app_name(name).is_ok() {
        name.to_owned()
    } else {
        default_app_name(main, false)?
    };
    if let Some(present) = find_installed_app_dir(bottle_root, &app_name) {
        bail!(
            "app '{app_name}' is already installed at {}; remove it first with: \
             wie uninstall '{app_name}'",
            present.display()
        );
    }
    let dest_dir = program_files_dir(bottle_root).join(&app_name);
    fs::create_dir_all(program_files_dir(bottle_root))?;
    fs::rename(folder, &dest_dir)
        .with_context(|| format!("failed to create {}", dest_dir.display()))?;
    Ok((app_name, dest_dir))
}

/// Copy a setup program into a folder of its own in the bottle, and return the
/// copy. The caller removes the folder when the setup is done.
pub fn stage_setup(bottle_root: &Path, setup: &Path) -> Result<PathBuf> {
    let bytes = fs::read(setup).with_context(|| format!("failed to read {}", setup.display()))?;
    check_64_bit(setup, bytes).with_context(|| {
        format!(
            "{} is not a 64-bit setup program, nor a 32-bit one WIE knows how to unpack; \
             look for a portable (zip) download and use `wie install <folder>`",
            setup.display()
        )
    })?;
    let file_name = setup
        .file_name()
        .with_context(|| format!("file has no name: {}", setup.display()))?;
    ensure_bottle(bottle_root)?;
    let copy = setup_folder(bottle_root).join(file_name);
    copy_into(setup, &copy)?;
    Ok(copy)
}

/// The apps in the bottle that are not in `before`.
fn new_apps(bottle_root: &Path, before: &[InstalledApp]) -> Result<Vec<InstalledApp>> {
    let mut apps = list_installed_apps(bottle_root)?;
    apps.retain(|app| before.iter().all(|old| old.dir != app.dir));
    Ok(apps)
}

/// Register the apps a setup program added since `before` was listed.
pub fn register_new_apps(bottle_root: &Path, before: &[InstalledApp]) -> Result<()> {
    let apps = new_apps(bottle_root, before)?;
    if apps.is_empty() {
        let mut out = std::io::stdout().lock();
        let _ = write_line(
            &mut out,
            "the setup ended, and added no new folder to C:\\Program Files",
        )?;
    }
    for app in apps {
        register_app(bottle_root, &app.name, &app.dir)?;
    }
    Ok(())
}

/// Make the app in `dest_dir` ready to run: its default executable, the runtime
/// DLLs that needs, and its Mac application.
fn register_app(root: &Path, app_name: &str, dest_dir: &Path) -> Result<()> {
    let exes = collect_app_exes(dest_dir);
    let guest_dir = guest_label(root, dest_dir);
    {
        let mut out = std::io::stdout().lock();
        let _ = write_line(&mut out, &format!("installed '{app_name}' -> {guest_dir}"))?;
    }

    // If multiple executables exist and none was auto-selected by --exe or
    // stem match, offer an interactive selector and remember the choice.
    if exes.len() > 1
        && read_preferred_exe(dest_dir).is_none()
        && let Some(chosen) = match find_stem_matching_exe(app_name, &exes) {
            Some(matched) => Some(matched),
            None => prompt_select_exe(app_name, dest_dir, &exes)?,
        }
    {
        write_preferred_exe(dest_dir, &chosen)?;
    }

    let chosen = read_preferred_exe(dest_dir).or_else(|| match exes.as_slice() {
        [single] => Some(single.clone()),
        _ => None,
    });
    // Now, not at the first run: another program may be what starts this one.
    if let Some(exe) = &chosen
        && let Err(error) = super::ensure_guest_dlls(exe)
    {
        eprintln!("wie: {error:#}; the first run tries again");
    }
    let mut out = std::io::stdout().lock();
    if let Some(exe) = chosen {
        let rel = exe.strip_prefix(dest_dir).unwrap_or(&exe).display();
        let mode = if is_gui_subsystem_pe(&exe) {
            ""
        } else {
            "--console "
        };
        let _ = write_line(&mut out, &format!("  exe: {rel}"))?;
        let _ = write_line(&mut out, &format!("  run: wie run {mode}{app_name}"))?;
        #[cfg(target_os = "macos")]
        if is_gui_subsystem_pe(&exe)
            && let Some(applications) = super::launcher::applications_dir()
        {
            let made = std::env::current_exe()
                .map_err(Into::into)
                .and_then(|wie| super::launcher::create(&applications, &wie, dest_dir, &exe));
            // The program is installed all the same.
            let line = match made {
                Ok(bundle) => format!("  app: {}", bundle.display()),
                Err(error) => format!("  app: none ({error:#})"),
            };
            let _ = write_line(&mut out, &line)?;
        }
    } else {
        match exes.as_slice() {
            [] => {
                let _ = write_line(&mut out, "  (no .exe files found in folder)")?;
            }
            many => {
                let names: Vec<String> = many
                    .iter()
                    .take(AMBIGUITY_LIST_LIMIT)
                    .filter_map(|p| p.strip_prefix(dest_dir).ok())
                    .map(|p| p.display().to_string())
                    .collect();
                let _ = write_line(&mut out, &format!("  exes: {}", names.join(", ")))?;
                let _ = write_line(
                    &mut out,
                    &format!("  run:  wie run {app_name} (or re-install with --exe <file>)"),
                )?;
            }
        }
    }
    Ok(())
}

/// Installed app entry discovered under `drive_c/Program Files/`.
#[derive(Debug, PartialEq, Eq)]
pub struct InstalledApp {
    pub name: String,
    pub dir: PathBuf,
    pub exes: Vec<PathBuf>,
}

/// List all apps installed under `{bottle_root}/drive_c/Program Files/`.
/// Does not create the bottle if it does not exist yet.
pub fn list_installed_apps(bottle_root: &Path) -> Result<Vec<InstalledApp>> {
    let pf = program_files_dir(bottle_root);
    let entries = match fs::read_dir(&pf) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read installed apps in {}", pf.display()));
        }
    };
    let mut apps = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case(SYSTEM_COMMON_FILES) {
            continue;
        }
        let exes = collect_app_exes(&path);
        apps.push(InstalledApp {
            name,
            dir: path,
            exes,
        });
    }
    apps.sort_by_key(|a| a.name.to_ascii_lowercase());
    Ok(apps)
}

/// CLI entry point for `wie apps`.
pub fn apps_command() -> Result<()> {
    let root = default_bottle_root();
    let apps = list_installed_apps(&root)?;
    let mut out = std::io::stdout().lock();
    if apps.is_empty() {
        let _ = write_line(
            &mut out,
            "No apps installed. Install one with: wie install <folder>",
        )?;
        return Ok(());
    }
    for app in apps {
        let exe_summary = if let Some(pref) = read_preferred_exe(&app.dir) {
            pref.strip_prefix(&app.dir)
                .unwrap_or(&pref)
                .display()
                .to_string()
        } else if app.exes.is_empty() {
            "(no .exe)".to_owned()
        } else {
            app.exes
                .iter()
                .take(4)
                .filter_map(|p| p.strip_prefix(&app.dir).ok())
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = write_line(&mut out, &format!("  {:<20} {}", app.name, exe_summary))?;
    }
    Ok(())
}

/// Uninstall an app from `{bottle_root}/drive_c/Program Files/<name>/`.
pub fn uninstall_from(bottle_root: &Path, name: &str) -> Result<PathBuf> {
    validate_app_name(name)?;
    let Some(dir) = find_installed_app_dir(bottle_root, name) else {
        bail!("app '{name}' is not installed");
    };
    fs::remove_dir_all(&dir)
        .with_context(|| format!("failed to remove app '{name}' at {}", dir.display()))?;
    Ok(dir)
}

/// CLI entry point for `wie uninstall <name>`.
pub fn uninstall_command(name: &str) -> Result<()> {
    let root = default_bottle_root();
    let removed = uninstall_from(&root, name)?;
    #[cfg(target_os = "macos")]
    if let Some(applications) = super::launcher::applications_dir() {
        super::launcher::remove(&applications, &removed)?;
    }
    let mut out = std::io::stdout().lock();
    let _ = write_line(
        &mut out,
        &format!("uninstalled '{name}' ({})", removed.display()),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Target resolution for `wie run <target>`
// ---------------------------------------------------------------------------

/// Number of candidates to list in an ambiguity error.
const AMBIGUITY_LIST_LIMIT: usize = 8;

/// Resolved run target: the host path to execute and whether it came from
/// inside the bottle (installed app, guest path, or `drive_c` match).
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub path: PathBuf,
    pub in_bottle: bool,
}

/// Resolve a `wie run <target>` argument against the default bottle.
///
/// Resolution order:
/// 1. Explicit guest path (`C:\…`, `D:\…`, `\\…`) -> mapped into `drive_c`.
/// 2. Installed app name under `drive_c/Program Files/<target>/` (case-insensitive).
/// 3. Existing host path:
///    - Allowed if it already lives inside `{bottle_root}/drive_c`.
///    - Rejected when `require_in_bottle` is true (`--gui`), instructing the
///      user to run `wie install` first.
///    - Allowed as-is for non-GUI runs (micro / console / persistent / screenshot).
/// 4. Unique `.exe` basename or `drive_c`-relative path inside `drive_c`.
pub fn resolve_run_target(
    bottle_root: &Path,
    target: &Path,
    require_in_bottle: bool,
) -> Result<ResolvedTarget> {
    let target_str = target.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "run target is not valid UTF-8 (cannot name a guest path): {}",
            target.display()
        )
    })?;

    // 1. Explicit guest path (C:\..., D:\..., \\...).
    if is_explicit_guest_path(target_str) {
        let host = resolve_guest_path(bottle_root, target_str)?;
        if !host.is_file() {
            bail!("guest exe not found in bottle: '{target_str}'");
        }
        return Ok(ResolvedTarget {
            path: host,
            in_bottle: true,
        });
    }

    // 2. Installed app name under `drive_c/Program Files/<target>/`.
    let has_sep = target_str.contains(['/', '\\']);
    if !has_sep && let Some(app_dir) = find_installed_app_dir(bottle_root, target_str) {
        let exe = resolve_exe_in_app_dir(bottle_root, target_str, &app_dir)?;
        return Ok(ResolvedTarget {
            path: exe,
            in_bottle: true,
        });
    }

    // 3. Existing host path: check whether it is inside the bottle or allowed.
    if target.exists() {
        let drive_c = drive_c_dir(bottle_root);
        let in_bottle = is_under(target, &drive_c);
        if in_bottle || !require_in_bottle {
            return Ok(ResolvedTarget {
                path: target.to_path_buf(),
                in_bottle,
            });
        }
        let install_hint = if target.is_file() {
            target.parent().unwrap_or(target)
        } else {
            target
        };
        let app_hint = target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("<app>");
        bail!(
            "GUI apps must run from inside the bottle (got host path '{}').\n\
             Install it first:\n  \
             wie install {}\n  \
             wie run {}\n\
             Or, if it is a setup program:\n  \
             wie setup {}",
            target.display(),
            install_hint.display(),
            app_hint,
            target.display()
        );
    }

    // 4. Search `drive_c` for a unique case-insensitive basename / relative path.
    let drive_c = drive_c_dir(bottle_root);
    let (is_basename, needle) = normalize_search_target(target_str);
    let mut matches = Vec::new();
    if drive_c.is_dir() {
        collect_drive_c_matches(&drive_c, &drive_c, is_basename, &needle, &mut matches);
    }

    let mut iter = matches.into_iter();
    let Some(first) = iter.next() else {
        if require_in_bottle {
            bail!(
                "app or executable '{target_str}' not found in bottle ({}).\n\
                 Install it first with: wie install <folder>",
                drive_c.display()
            );
        }
        bail!(
            "target '{target_str}' not found as a host file or inside the bottle ({})",
            drive_c.display()
        );
    };
    let Some(second) = iter.next() else {
        return Ok(ResolvedTarget {
            path: first,
            in_bottle: true,
        });
    };
    let first_label = guest_label(bottle_root, &first);
    let mut candidates = vec![first, second];
    candidates.extend(iter);
    let mut listing: Vec<String> = candidates
        .iter()
        .take(AMBIGUITY_LIST_LIMIT)
        .map(|host| format!("    {}", guest_label(bottle_root, host)))
        .collect();
    if candidates.len() > AMBIGUITY_LIST_LIMIT {
        listing.push(format!(
            "    … and {} more",
            candidates.len() - AMBIGUITY_LIST_LIMIT
        ));
    }
    bail!(
        "ambiguous target '{target_str}' in bottle ({} matches):\n{}\n\
         pass a full guest path (e.g. {first_label})",
        candidates.len(),
        listing.join("\n"),
    );
}

/// Find an installed app directory under `drive_c/Program Files/` matching
/// `name` case-insensitively.
fn find_installed_app_dir(bottle_root: &Path, name: &str) -> Option<PathBuf> {
    let pf = program_files_dir(bottle_root);
    let exact = pf.join(name);
    if exact.is_dir() {
        return Some(exact);
    }
    let needle = name.to_ascii_lowercase();
    let entries = fs::read_dir(&pf).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && entry.file_name().to_string_lossy().to_ascii_lowercase() == needle {
            return Some(path);
        }
    }
    None
}

/// Find a single `.exe` whose stem matches `app_name` case-insensitively.
fn find_stem_matching_exe(app_name: &str, exes: &[PathBuf]) -> Option<PathBuf> {
    let needle = app_name.to_ascii_lowercase();
    let matches: Vec<&PathBuf> = exes
        .iter()
        .filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.to_ascii_lowercase() == needle)
        })
        .collect();
    match matches.as_slice() {
        [only] => Some((*only).clone()),
        _ => None,
    }
}

/// Pick the launch executable inside an installed app directory.
///
/// Order: saved `.wie-exe` preference -> single `.exe` -> stem match with
/// `app_name` -> interactive numbered selector (saving the choice to
/// `.wie-exe`) -> ambiguity error with `--exe` hint.
fn resolve_exe_in_app_dir(bottle_root: &Path, app_name: &str, app_dir: &Path) -> Result<PathBuf> {
    if let Some(pref) = read_preferred_exe(app_dir) {
        return Ok(pref);
    }
    let exes = collect_app_exes(app_dir);
    match exes.as_slice() {
        [] => bail!(
            "installed app '{app_name}' ({}) contains no .exe files",
            guest_label(bottle_root, app_dir)
        ),
        [only] => Ok(only.clone()),
        many => {
            if let Some(matched) = find_stem_matching_exe(app_name, many) {
                return Ok(matched);
            }
            if let Some(chosen) = prompt_select_exe(app_name, app_dir, many)? {
                write_preferred_exe(app_dir, &chosen)?;
                return Ok(chosen);
            }
            let listing: Vec<String> = many
                .iter()
                .take(AMBIGUITY_LIST_LIMIT)
                .map(|host| format!("    {}", guest_label(bottle_root, host)))
                .collect();
            bail!(
                "installed app '{app_name}' has multiple executables:\n{}\n\
                 re-install with --exe <file>, or pass the executable name directly",
                listing.join("\n")
            );
        }
    }
}

/// Collect `.exe` files in an app directory: top-level `.exe`s if any exist,
/// otherwise recursive search (sorted deterministically).
fn collect_app_exes(app_dir: &Path) -> Vec<PathBuf> {
    let mut top_level = Vec::new();
    if let Ok(entries) = fs::read_dir(app_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_file() && is_exe_file(&path) {
                top_level.push(path);
            }
        }
    }
    if !top_level.is_empty() {
        top_level.sort();
        return top_level;
    }
    let mut nested = Vec::new();
    collect_exes_recursive(app_dir, &mut nested);
    nested.sort();
    nested
}

fn collect_exes_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_exes_recursive(&path, out);
        } else if meta.is_file() && is_exe_file(&path) {
            out.push(path);
        }
    }
}

fn is_exe_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

fn is_under(path: &Path, ancestor: &Path) -> bool {
    let path_norm = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let anc_norm = fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
    path_norm.starts_with(&anc_norm)
}

fn resolve_guest_path(bottle_root: &Path, guest_path: &str) -> Result<PathBuf> {
    bottle_guest_path_to_host(bottle_root, guest_path)
        .filter(|host| host.starts_with(drive_c_dir(bottle_root)))
        .with_context(|| format!("guest path '{guest_path}' must live under C:\\"))
}

fn is_explicit_guest_path(s: &str) -> bool {
    drive_letter(s).is_some() || s.starts_with(r"\\")
}

fn normalize_search_target(arg: &str) -> (bool, String) {
    let mut normalized = arg.replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix('/') {
        normalized = rest.to_owned();
    }
    let is_basename = !normalized.contains('/');
    (is_basename, normalized.to_ascii_lowercase())
}

fn collect_drive_c_matches(
    drive_c: &Path,
    dir: &Path,
    is_basename: bool,
    target: &str,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_drive_c_matches(drive_c, &path, is_basename, target, out);
        } else if meta.is_file() {
            let candidate = if is_basename {
                entry.file_name().to_string_lossy().to_ascii_lowercase()
            } else {
                let Ok(rel) = path.strip_prefix(drive_c) else {
                    continue;
                };
                rel.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/")
                    .to_ascii_lowercase()
            };
            if candidate == target {
                out.push(path);
            }
        }
    }
}

fn guest_label(bottle_root: &Path, host: &Path) -> String {
    let volumes = VolumeConfig::from_parts(Some(bottle_root.to_path_buf()), None);
    host_path_to_guest(&volumes, host).unwrap_or_else(|| host.display().to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn temp_dir(tag: &str) -> TempDir {
        TempDir::new(&format!("wie-apps-{tag}"))
    }

    #[test]
    fn install_folder_creates_bottle_lazily_and_copies_tree() {
        let root = temp_dir("install-folder");
        let bottle = root.path().join("bottle");
        assert!(!bottle.exists(), "bottle does not exist before install");

        let src = root.path().join("VSCodium");
        fs::create_dir_all(src.join("resources")).unwrap();
        fs::write(src.join("VSCodium.exe"), b"MZ").unwrap();
        fs::write(src.join("resources/icudtl.dat"), b"icu").unwrap();

        let (name, dest) = install_into(&bottle, &src, None, None, false).unwrap();
        assert_eq!(name, "VSCodium");
        assert_eq!(dest, bottle.join("drive_c/Program Files/VSCodium"));
        assert!(bottle.join("drive_c/Windows/System32").is_dir());
        assert!(dest.join("VSCodium.exe").is_file());
        assert_eq!(fs::read(dest.join("resources/icudtl.dat")).unwrap(), b"icu");

        // Re-install without --force errors; with --force replaces cleanly.
        assert!(install_into(&bottle, &src, None, None, false).is_err());
        install_into(&bottle, &src, None, None, true).unwrap();
    }

    #[test]
    fn install_single_exe_uses_stem_as_app_name() {
        let root = temp_dir("install-exe");
        let bottle = root.path().join("bottle");
        let exe = root.path().join("notepad.exe");
        fs::write(&exe, b"MZ").unwrap();

        let (name, dest) = install_into(&bottle, &exe, None, None, false).unwrap();
        assert_eq!(name, "notepad");
        assert!(dest.join("notepad.exe").is_file());
    }

    #[test]
    fn setup_is_staged_outside_program_files_and_only_new_apps_are_found() {
        let root = temp_dir("setup");
        let bottle = root.path().join("bottle");
        let old = program_files_dir(&bottle).join("Old");
        fs::create_dir_all(&old).unwrap();
        let before = list_installed_apps(&bottle).unwrap();

        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../wie-pe/tests/fixtures/no_rsrc.exe");
        let setup = root.path().join("Setup.exe");
        fs::copy(fixture, &setup).unwrap();
        let copy = stage_setup(&bottle, &setup).unwrap();
        assert_eq!(copy.file_name(), setup.file_name());
        assert!(copy.is_file() && copy.starts_with(drive_c_dir(&bottle)));
        assert!(new_apps(&bottle, &before).unwrap().is_empty());

        let added = program_files_dir(&bottle).join("Added");
        fs::create_dir_all(&added).unwrap();
        let new = new_apps(&bottle, &before).unwrap();
        assert_eq!(new.iter().map(|app| &app.dir).collect::<Vec<_>>(), [&added]);
    }

    #[test]
    fn a_32_bit_setup_is_refused_before_it_reaches_the_bottle() {
        let root = temp_dir("setup-32");
        let bottle = root.path().join("bottle");
        let mut pe = vec![0u8; 0x200];
        pe[0..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x84..0x86].copy_from_slice(&0x014Cu16.to_le_bytes());
        pe[0x94..0x96].copy_from_slice(&0xE0u16.to_le_bytes());
        pe[0x98..0x9A].copy_from_slice(&0x010Bu16.to_le_bytes());
        let setup = root.path().join("Setup.exe");
        fs::write(&setup, &pe).unwrap();

        let error = format!("{:#}", stage_setup(&bottle, &setup).unwrap_err());
        assert!(error.contains("not a 64-bit setup"), "{error}");
        assert!(error.contains("got PE32"), "{error}");
        assert!(!bottle.exists());
    }

    #[test]
    fn list_and_uninstall_apps_round_trip() {
        let root = temp_dir("list-uninstall");
        let bottle = root.path().join("bottle");
        assert!(list_installed_apps(&bottle).unwrap().is_empty());
        assert!(!bottle.exists(), "listing must not create the bottle");

        let src = root.path().join("MyApp");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("MyApp.exe"), b"MZ").unwrap();
        install_into(&bottle, &src, None, None, false).unwrap();

        let apps = list_installed_apps(&bottle).unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "MyApp");
        assert_eq!(
            apps[0].exes,
            vec![bottle.join("drive_c/Program Files/MyApp/MyApp.exe")]
        );

        uninstall_from(&bottle, "myapp").unwrap();
        assert!(list_installed_apps(&bottle).unwrap().is_empty());
        assert!(uninstall_from(&bottle, "myapp").is_err());
    }

    #[test]
    fn resolve_run_target_finds_installed_app_by_name_and_prefers_matching_stem() {
        let root = temp_dir("resolve-app");
        let bottle = root.path().join("bottle");
        let src = root.path().join("vscodium");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("VSCodium.exe"), b"MZ").unwrap();
        fs::write(src.join("helper.exe"), b"MZ").unwrap();
        install_into(&bottle, &src, None, None, false).unwrap();

        let resolved = resolve_run_target(&bottle, Path::new("vscodium"), true).unwrap();
        assert!(resolved.in_bottle);
        assert_eq!(
            resolved.path,
            bottle.join("drive_c/Program Files/vscodium/VSCodium.exe")
        );

        // Basename match inside drive_c also works.
        let by_exe = resolve_run_target(&bottle, Path::new("helper.exe"), true).unwrap();
        assert_eq!(
            by_exe.path,
            bottle.join("drive_c/Program Files/vscodium/helper.exe")
        );

        // Explicit guest path works.
        let by_guest = resolve_run_target(
            &bottle,
            Path::new(r"C:\Program Files\vscodium\VSCodium.exe"),
            true,
        )
        .unwrap();
        assert_eq!(by_guest.path, resolved.path);
    }

    #[test]
    fn install_with_explicit_exe_saves_preference_for_subsequent_runs() {
        let root = temp_dir("explicit-exe");
        let bottle = root.path().join("bottle");
        let src = root.path().join("godot");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("Godot_v4.7.2-stable_win64.exe"), b"MZ").unwrap();
        fs::write(src.join("Godot_v4.7.2-stable_win64_console.exe"), b"MZ").unwrap();

        install_into(
            &bottle,
            &src,
            None,
            Some("Godot_v4.7.2-stable_win64.exe"),
            false,
        )
        .unwrap();

        let resolved = resolve_run_target(&bottle, Path::new("godot"), false).unwrap();
        assert!(resolved.in_bottle);
        assert_eq!(
            resolved.path,
            bottle.join("drive_c/Program Files/godot/Godot_v4.7.2-stable_win64.exe")
        );
    }

    #[test]
    fn is_gui_subsystem_pe_distinguishes_gui_from_cui() {
        let root = temp_dir("pe-subsystem");
        let make_pe = |name: &str, subsystem: u16| -> PathBuf {
            let mut buf = vec![0u8; 256];
            buf[0..2].copy_from_slice(b"MZ");
            buf[60..64].copy_from_slice(&0x80u32.to_le_bytes());
            buf[0x80..0x84].copy_from_slice(b"PE\0\0");
            buf[0x80 + 24..0x80 + 26].copy_from_slice(&0x020Bu16.to_le_bytes());
            buf[0x80 + 92..0x80 + 94].copy_from_slice(&subsystem.to_le_bytes());
            let path = root.path().join(name);
            fs::write(&path, &buf).unwrap();
            path
        };
        assert!(is_gui_subsystem_pe(&make_pe("gui.exe", 2)));
        assert!(!is_gui_subsystem_pe(&make_pe("cui.exe", 3)));
    }

    #[test]
    fn resolve_run_target_rejects_host_path_for_gui_and_allows_for_non_gui() {
        let root = temp_dir("gui-in-bottle");
        let bottle = root.path().join("bottle");
        ensure_bottle(&bottle).unwrap();
        let host_exe = root.path().join("app.exe");
        fs::write(&host_exe, b"MZ").unwrap();

        let err = resolve_run_target(&bottle, &host_exe, true)
            .expect_err("GUI run must reject host path outside bottle");
        assert!(err.to_string().contains("wie install"), "hint: {err}");

        let ok = resolve_run_target(&bottle, &host_exe, false).unwrap();
        assert_eq!(ok.path, host_exe);
        assert!(!ok.in_bottle);
    }
}
