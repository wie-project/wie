//! Volume table: global/override bottle C: + optional host-bridge D:.
//!
//! # The global bottle (default root)
//!
//! WIE apps behave like native macOS apps: file operations never *require* a
//! configured bottle. When no override is present, guest `C:\…` maps to a
//! per-user app-data bottle — on macOS
//! `~/Library/Application Support/WIE/bottle/` (via [`home_library_dir`], see
//! [`global_bottle_root`]). The bottle is created on demand: file ops create
//! their directories through the VFS backend, so the first write that touches
//! `C:\…` brings the global bottle into existence.
//!
//! `--root` / `WIE_ROOT` become an OPTIONAL override on top of that default
//! (per-session isolation for tests/CI): when `VolumeConfig::bottle_root` is
//! `Some`, it replaces the global bottle for the whole session. The volume
//! layer is the single funnel every filesystem operation passes through
//! (CreateFileW, the file dialogs' listings, GetFullPathName, …), so the
//! default root applies uniformly.
//!
//! # The D: bridge and pick-mounts stay real
//!
//! The `Z:\pickN\` pick-mounts (native file-dialog accepts) and the optional
//! D: bridge (`--drive-d` / `WIE_DRIVE_D`) are second volumes that never
//! resolve through the bottle: `D:\…` maps to the bridge root, pick-mounts
//! bind an exact guest path to its consented host file. Both are unchanged
//! by the default root — picked files are the real macOS files.

use super::path::{
    canonicalize_host_target, collapse_windows_components, drive_letter, guest_path_from_relative,
    normalize_host_path, normalize_windows_path_separators, relative_after_drive,
};
use std::path::{Path, PathBuf};

/// Default Windows folder skeleton seeded under a bottle's `drive_c`
/// (no PE/DLL payloads).
///
/// Mirrors a fresh Windows install's system roots, program-file roots, shared
/// `Public` tree, the `WIE` user profile (the `SHGetFolderPath` `C:\Users\WIE`
/// convention), and the scratch `Temp` root — so the path-returning APIs
/// (`GetWindowsDirectory`, `GetSystemDirectory`, `GetTempPath`,
/// `SHGetFolderPath`) point at directories that exist on the host. `App` is
/// WIE's own install convention (bottle copy target).
pub const BOTTLE_SKELETON_DIRS: &[&str] = &[
    // WIE's own install convention (the `C:\Program Files\{name}` copy target
    // and the micro-suite's `C:\App` scratch).
    "App",
    // System roots.
    "Windows/System32",
    "Windows/SysWOW64",
    "Program Files",
    "Program Files/Common Files", // CSIDL_PROGRAM_FILES_COMMON (SHGetFolderPath 0x2a)
    "Program Files (x86)",
    "ProgramData",
    // Shared user tree.
    "Users/Public",
    "Users/Public/Documents",
    // The WIE user profile (the SHGetFolderPath C:\Users\WIE convention).
    "Users/WIE/Documents",
    "Users/WIE/Desktop",
    "Users/WIE/Downloads",
    "Users/WIE/Pictures",
    "Users/WIE/Music",
    "Users/WIE/Videos",
    "Users/WIE/AppData/Roaming",
    "Users/WIE/AppData/Local",
    "Users/WIE/AppData/Local/Temp",
    "Users/WIE/AppData/LocalLow",
    "Users/WIE/Favorites",
    "Users/WIE/Links",
    "Users/WIE/Saved Games",
    "Users/WIE/Searches",
    "Users/WIE/Templates",
    "Users/WIE/Contacts",
    // Scratch root.
    "Temp",
];

/// Guest TEMP path (env + GetTempPath).
pub const GUEST_TEMP_PATH: &str = r"C:\Users\WIE\AppData\Local\Temp";

/// Guest Windows directory.
pub const GUEST_WINDOWS_DIR: &str = r"C:\Windows";

/// Guest System32 directory.
pub const GUEST_SYSTEM_DIR: &str = r"C:\Windows\System32";

/// Volume / path mapping configuration on `WinApiState`.
///
/// `bottle_root = None` means *use the global app-data bottle* ([`global_bottle_root`]),
/// so a default-constructed config already has a working C: volume.
#[derive(Debug, Clone, Default)]
pub struct VolumeConfig {
    /// Optional per-session bottle override: `C:\…` → `{root}/drive_c/…`.
    /// `None` falls back to the global app-data bottle.
    pub bottle_root: Option<PathBuf>,
    /// Optional host root for `D:\…`.
    pub drive_d_root: Option<PathBuf>,
}

impl VolumeConfig {
    #[must_use]
    pub fn from_parts(bottle_root: Option<PathBuf>, drive_d_root: Option<PathBuf>) -> Self {
        Self {
            bottle_root,
            drive_d_root,
        }
    }

    /// Whether guest drive D: is mounted.
    #[must_use]
    pub fn has_drive_d(&self) -> bool {
        self.drive_d_root.is_some()
    }
}

/// The per-user macOS library dir for `subdir` ("Caches" or
/// "Application Support"): `$HOME/Library/<subdir>`, `None` when `HOME` is
/// unset or empty — the same contract `dirs` gave its callers, whose
/// fallbacks below keep working.
#[must_use]
pub fn home_library_dir(subdir: &str) -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join("Library").join(subdir))
}

/// The default (global) bottle root: the per-user app-data dir.
///
/// On macOS this is `~/Library/Application Support/WIE/bottle/`
/// ([`home_library_dir`] returns `~/Library/Application Support`). It is the
/// `C:` volume when no `--root` / `WIE_ROOT` override is configured, so file
/// operations never *require* a bottle — WIE apps behave like native macOS
/// apps. The bottle is created on demand: the VFS backend's `create_dir_all`
/// brings `drive_c` (and any parent) into existence on the first write.
#[must_use]
pub fn global_bottle_root() -> PathBuf {
    // Last-resort fallback when HOME is unset: the working dir.
    let base = home_library_dir("Application Support").unwrap_or_else(|| PathBuf::from("."));
    base.join("WIE").join("bottle")
}

/// The effective bottle root for a volume config.
///
/// The explicit override wins; `None` means the global app-data bottle.
#[must_use]
pub fn effective_bottle_root(volumes: &VolumeConfig) -> PathBuf {
    volumes
        .bottle_root
        .clone()
        .unwrap_or_else(global_bottle_root)
}

/// Successful guest → host path map.
#[derive(Debug, Clone)]
pub struct HostMap {
    pub host: PathBuf,
    pub drive: char,
}

/// Map guest Windows path to host path under C bottle and/or D bridge.
///
/// Rejects raw `..` components (fail-closed, no bottle escape) and unmapped drives.
/// Case of components preserved.
///
/// # Symlink-escape prevention
///
/// A bottle may contain symlinks planted on the host side (a drop, a user
/// `drive_c`). A direct file op through one pointing outside the bottle would
/// otherwise follow it on the host — `CreateFileW(r"C:\link\file")` where
/// `link` → a host dir outside the root. So the resolved host target is
/// canonicalized (its deepest existing ancestor for create-cases, where the
/// final component may not exist yet) and re-verified to stay within the
/// allowed roots: the bottle `drive_c` and the optional D: bridge. An escaping
/// target resolves to `None` and the file operation fails — real Windows
/// semantics for a symlink/junction resolving outside the volume.
///
/// The canonicalize is a few syscalls per mapping. That is acceptable because
/// file ops are syscall-heavy, and the one hot path — directory listing —
/// maps the directory once per listing (not per entry; the per-entry filter
/// is `host_path_to_guest`, the reverse direction). Hence the re-verify lives
/// at the mapping level, protecting every caller (CreateFile, stat probes,
/// FindFirstFile, dialog listings, DLL search) through one funnel.
///
/// The returned host path stays the joined (non-canonical) form: callers and
/// tests build on the raw `{root}/drive_c/…` layout, and the host resolves
/// symlinks itself on open — the re-verify only gates *which* mappings exist.
#[must_use]
pub fn guest_path_to_host(volumes: &VolumeConfig, guest_path: &str) -> Option<HostMap> {
    let trimmed = guest_path.trim().trim_matches('"');
    // Work on separator-normalized form *without* collapsing `..` so escape
    // probes like `C:\App\..\..\etc\passwd` are rejected (legacy bottle rule).
    let sep_norm = normalize_windows_path_separators(trimmed);

    let drive = drive_letter(&sep_norm)?;
    let relative = relative_after_drive(&sep_norm, drive)?;

    if relative.split('\\').any(|c| c == "..") {
        return None;
    }

    let host_root = match drive {
        // C: always resolves: the override bottle or the global app-data bottle.
        'C' => effective_bottle_root(volumes).join("drive_c"),
        'D' => volumes.drive_d_root.clone()?,
        _ => return None,
    };

    let mut host = host_root.clone();
    for component in relative.split('\\').filter(|c| !c.is_empty() && *c != ".") {
        if component.contains('/') || component.contains('\\') {
            return None;
        }
        host.push(component);
    }

    if !has_no_symlink(&host_root, &host) && !host_resolves_within_roots(volumes, &host) {
        return None;
    }
    Some(HostMap { host, drive })
}

/// Whether no component of `host` below `root` is a symbolic link.
///
/// `host` is `root` and plain names, so without a link it cannot leave `root`,
/// wherever `root` itself resolves to. That settles nearly every path with one
/// call, or with one `lstat` per component where `root` is behind a link itself.
/// The full check resolves both paths from `/`. Anything but a clear answer is
/// left to it.
fn has_no_symlink(root: &Path, host: &Path) -> bool {
    if no_symlink_in(host) {
        return true;
    }
    let Ok(relative) = host.strip_prefix(root) else {
        return false;
    };
    let mut at = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        at.push(name);
        match std::fs::symlink_metadata(&at) {
            Ok(metadata) if metadata.file_type().is_symlink() => return false,
            Ok(_) => {}
            // Nothing below a missing name can be a link.
            Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
        }
    }
    true
}

/// The bytes a program may still write to the disk that holds `path`, and that
/// disk's size.
pub(crate) fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut disk = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` ends in a nul, and `disk` has room for what the call writes.
    #[expect(unsafe_code, reason = "std does not tell the free space of a disk")]
    let answer = unsafe { libc::statfs(path.as_ptr(), disk.as_mut_ptr()) };
    if answer != 0 {
        return None;
    }
    // SAFETY: the call succeeded, so it filled `disk` in.
    #[expect(unsafe_code, reason = "see above")]
    let disk = unsafe { disk.assume_init() };
    let block = u64::from(disk.f_bsize);
    Some((
        disk.f_bavail.saturating_mul(block),
        disk.f_blocks.saturating_mul(block),
    ))
}

/// Whether the system finds no symbolic link in all of `path`, as far as the
/// path exists. `false` says nothing.
fn no_symlink_in(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;

        /// `sys/fcntl.h`; libc lacks it. A link on the way is `ELOOP`, and one
        /// at the end is what the answer describes.
        const AT_SYMLINK_NOFOLLOW_ANY: libc::c_int = 0x0800;
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `path` ends in a nul, and `stat` has room for what the call
        // writes.
        #[expect(unsafe_code, reason = "std has no lookup that refuses links")]
        let found = unsafe {
            libc::fstatat(
                libc::AT_FDCWD,
                path.as_ptr(),
                stat.as_mut_ptr(),
                AT_SYMLINK_NOFOLLOW_ANY,
            )
        };
        if found != 0 {
            // The lookup goes component by component, so a link before a missing
            // name would have been the answer.
            return std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound;
        }
        // SAFETY: the call succeeded, so it filled `stat` in.
        #[expect(unsafe_code, reason = "see above")]
        let stat = unsafe { stat.assume_init() };
        stat.st_mode & libc::S_IFMT != libc::S_IFLNK
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

/// Whether the canonical host target stays within the allowed volume roots.
///
/// The allowed roots are the bottle `drive_c` and the optional D: bridge — the
/// two volumes the guest filesystem can legitimately reach. Both the target
/// and each root go through the same pipeline ([`canonicalize_host_target`]
/// then [`normalize_host_path`]) so symlinked roots (e.g. `/tmp` →
/// `/private/tmp`, or a `/System/Volumes/Data` root) compare consistently even
/// when the bottle does not exist yet.
fn host_resolves_within_roots(volumes: &VolumeConfig, host: &Path) -> bool {
    let canonical = normalize_host_path(&canonicalize_host_target(host));
    let mut roots: Vec<PathBuf> = Vec::new();
    roots.push(effective_bottle_root(volumes).join("drive_c"));
    if let Some(drive_d) = volumes.drive_d_root.as_ref() {
        roots.push(drive_d.clone());
    }
    roots.iter().any(|root| {
        let root = normalize_host_path(&canonicalize_host_target(root));
        canonical.starts_with(&root)
    })
}

/// Legacy helper: C: only under bottle root (kept for bottle.rs compatibility).
#[must_use]
pub fn guest_path_to_host_bottle(bottle_root: &Path, guest_path: &str) -> Option<PathBuf> {
    let volumes = VolumeConfig {
        bottle_root: Some(bottle_root.to_path_buf()),
        drive_d_root: None,
    };
    guest_path_to_host(&volumes, guest_path).map(|m| m.host)
}

/// Confine a guest path to a mapped volume, collapsing `.`/`..` components.
///
/// Unlike [`guest_path_to_host`] (which rejects any raw `..` component),
/// within-volume ascent is allowed: `C:\App\..` resolves to `C:\`. A `..`
/// at the volume root (`C:\..`) is rejected, so a path can never leave the
/// bottle or the optional D: bridge. Unmapped drives and host paths return
/// `None`. The result is the canonical guest path (`C:\App\..\file.txt` →
/// `C:\file.txt`) — the file dialog's listing + accept confinement uses it.
#[must_use]
pub fn confine_guest_path(volumes: &VolumeConfig, guest_path: &str) -> Option<String> {
    let trimmed = guest_path.trim().trim_matches('"');
    let sep_norm = normalize_windows_path_separators(trimmed);
    let drive = drive_letter(&sep_norm)?;
    let relative = relative_after_drive(&sep_norm, drive)?;

    // The drive must name a mapped volume. C: always exists (the override
    // bottle or the global app-data bottle); D: needs the bridge.
    match drive {
        'C' => {}
        'D' => {
            volumes.drive_d_root.as_ref()?;
        }
        _ => return None,
    }

    // Strict collapse: a `..` that would ascend above the volume root is an
    // escape and rejects the path (fail-closed) instead of clamping.
    let components = collapse_windows_components(relative, true)?;

    let mut guest_path = String::with_capacity(relative.len() + 3);
    guest_path.push(drive);
    guest_path.push(':');
    guest_path.push('\\');
    for component in components {
        guest_path.push_str(&component);
        guest_path.push('\\');
    }
    // The drive root `C:\` (length 3) keeps its trailing separator.
    if guest_path.len() > 3 && guest_path.ends_with('\\') {
        guest_path.pop();
    }
    Some(guest_path)
}

/// Map a host path to the guest-visible Windows path (`C:\…` / `D:\…`).
///
/// Inverse of [`guest_path_to_host`]: a host path under the bottle's
/// `drive_c` becomes `C:\<rel>`; a host path under the optional D: bridge
/// root becomes `D:\<rel>`. Returns `None` when the host path is outside both
/// volumes — no drive mapping exists, so the guest filesystem cannot see it
/// (used by the winit file-drop path, which must present the dropped file as
/// a guest path).
#[must_use]
pub fn host_path_to_guest(volumes: &VolumeConfig, host_path: &Path) -> Option<String> {
    // macOS firmlinks: AppKit can deliver a drop path through
    // /System/Volumes/Data/Users/… while the bottle root is /Users/….
    // realpath does NOT resolve firmlinks, so canonicalize alone cannot
    // align the two forms — strip the prefix explicitly (see
    // normalize_host_path).
    let host_path = normalize_host_path(host_path);
    let drive_c = normalize_host_path(&effective_bottle_root(volumes).join("drive_c"));
    if let Ok(relative) = host_path.strip_prefix(&drive_c) {
        return Some(guest_path_from_relative('C', relative));
    }
    if let Some(drive_d) = volumes.drive_d_root.as_ref() {
        let drive_d = normalize_host_path(drive_d);
        if let Ok(relative) = host_path.strip_prefix(&drive_d) {
            return Some(guest_path_from_relative('D', relative));
        }
    }
    None
}

/// Resolve bottle root from `WIE_ROOT` (optional override).
///
/// `None` means *no override*: the session uses the global app-data bottle.
#[must_use]
pub fn bottle_root_from_env() -> Option<PathBuf> {
    std::env::var_os("WIE_ROOT").map(PathBuf::from)
}

/// Resolve D: host root from `WIE_DRIVE_D`.
///
/// - unset / empty → None
/// - `auto` → current host working directory
/// - otherwise path
#[must_use]
pub fn drive_d_from_env() -> Option<PathBuf> {
    let setting = std::env::var_os("WIE_DRIVE_D")?;
    if setting.is_empty() {
        return None;
    }
    if setting == "auto" {
        return std::env::current_dir().ok();
    }
    Some(PathBuf::from(setting))
}

/// Seed the default Windows folder skeleton and the guest DLLs under a bottle.
///
/// Runs when a bottle's drive is first materialized (the session start seeds
/// the effective root). Idempotent, so a re-seeded session, or a bottle that
/// file ops already created, is a no-op.
pub fn seed_default_skeleton(bottle_root: &Path) -> std::io::Result<()> {
    let drive_c = bottle_root.join("drive_c");
    for rel in BOTTLE_SKELETON_DIRS {
        let path = drive_c.join(rel);
        std::fs::create_dir_all(&path)?;
    }
    super::guest_dlls::seed(&drive_c.join("Windows/System32"))?;
    seed_web_view_runtime(&drive_c)?;
    seed_gm_dls(&drive_c)
}

/// Mark where the WebView2 runtime is. A program looks for the file and then
/// loads it, which gives it [`crate::webview2`] by name.
fn seed_web_view_runtime(drive_c: &Path) -> std::io::Result<()> {
    let folder = drive_c
        .join("Program Files (x86)/Microsoft/EdgeWebView/Application")
        .join(crate::webview2::EDGE_RUNTIME_VERSION)
        .join("EBWebView/x64");
    let file = folder.join("EmbeddedBrowserWebView.dll");
    if file.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(folder)?;
    std::fs::write(file, [])
}

/// Guest location of the General MIDI DLS bank, as `dmsynth.dll` opens it.
pub const GUEST_GM_DLS_PATH: &str = r"C:\Windows\System32\drivers\gm.dls";

/// Guest path of [`GUEST_GM_DLS_PATH`] relative to `drive_c`.
const GM_DLS_REL: &str = "Windows/System32/drivers/gm.dls";

/// The host's own General MIDI DLS bank, when the host has one.
///
/// macOS ships a complete GM instrument set inside the CoreAudio component, so
/// Wine's `dmsynth.dll` gets a real bank without WIE distributing one.
fn host_gm_dls_path() -> Option<&'static Path> {
    #[cfg(target_os = "macos")]
    {
        Some(Path::new(
            "/System/Library/Components/CoreAudio.component/Contents/Resources/gs_instruments.dls",
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Copy the host bank to `drive_c/Windows/System32/drivers/gm.dls`.
///
/// A copy rather than a hardlink: the source is inside a SIP-protected bundle
/// a bottle must not be able to modify, and the file is small enough that the
/// duplicate costs less than the edge case. An existing `gm.dls` is never
/// overwritten — a guest that replaced its bank keeps it. A missing host bank
/// is not an error: DirectMusic then sounds wrong rather than the session
/// failing to start.
fn seed_gm_dls(drive_c: &Path) -> std::io::Result<()> {
    let Some(source) = host_gm_dls_path() else {
        return Ok(());
    };
    seed_gm_dls_from(source, drive_c)
}

fn seed_gm_dls_from(source: &Path, drive_c: &Path) -> std::io::Result<()> {
    if !source.is_file() {
        return Ok(());
    }
    let target = drive_c.join(GM_DLS_REL);
    if target.is_file() {
        return Ok(());
    }
    let Some(parent) = target.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent)?;
    match std::fs::copy(source, &target) {
        Ok(_) => Ok(()),
        // The bank disappeared between the `is_file` and the copy: seed
        // nothing rather than failing the session.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// GetDriveType values (Microsoft Learn).
pub const DRIVE_NO_ROOT_DIR: u32 = 1;
pub const DRIVE_FIXED: u32 = 3;

/// `GetDriveType` for a root like `C:\` or path.
#[must_use]
pub fn get_drive_type(volumes: &VolumeConfig, root_path: &str) -> u32 {
    let norm = normalize_windows_path_separators(root_path.trim());
    let letter = drive_letter(&norm).or_else(|| {
        // `C:` without slash
        let b = norm.as_bytes();
        if b.len() >= 2 && b.get(1) == Some(&b':') && b.first().is_some_and(u8::is_ascii_alphabetic)
        {
            b.first().map(|c| char::from(*c).to_ascii_uppercase())
        } else {
            None
        }
    });
    match letter {
        Some('C') => {
            // Bottle or pure virtual C: always FIXED for guest probes.
            DRIVE_FIXED
        }
        Some('D') => {
            if volumes.has_drive_d() {
                DRIVE_FIXED
            } else {
                DRIVE_NO_ROOT_DIR
            }
        }
        Some(_) | None => DRIVE_NO_ROOT_DIR,
    }
}

/// Bitmask for `GetLogicalDrives` (bit 0 = A:).
#[must_use]
pub fn logical_drives_mask(volumes: &VolumeConfig) -> u32 {
    let mut mask = 1u32 << 2; // C:
    if volumes.has_drive_d() {
        mask |= 1u32 << 3; // D:
    }
    mask
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn maps_c_and_rejects_escape() {
        let v = VolumeConfig {
            bottle_root: Some(PathBuf::from("/tmp/bottle")),
            drive_d_root: None,
        };
        let m = guest_path_to_host(&v, r"C:\App\out.txt").expect("map");
        assert_eq!(m.host, PathBuf::from("/tmp/bottle/drive_c/App/out.txt"));
        assert!(guest_path_to_host(&v, r"C:\App\..\..\etc\passwd").is_none());
        assert!(guest_path_to_host(&v, r"D:\x").is_none());
    }

    #[test]
    fn maps_d_when_configured() {
        let v = VolumeConfig {
            bottle_root: Some(PathBuf::from("/tmp/bottle")),
            drive_d_root: Some(PathBuf::from("/Users/me/data")),
        };
        let m = guest_path_to_host(&v, r"D:\archive\a.7z").expect("d");
        assert_eq!(m.host, PathBuf::from("/Users/me/data/archive/a.7z"));
        assert_eq!(logical_drives_mask(&v), (1 << 2) | (1 << 3));
        assert_eq!(get_drive_type(&v, r"D:\"), DRIVE_FIXED);
    }

    #[test]
    fn host_path_to_guest_maps_bottle_and_drive_d() {
        let v = VolumeConfig {
            bottle_root: Some(PathBuf::from("/tmp/bottle")),
            drive_d_root: Some(PathBuf::from("/Users/me/data")),
        };
        // Bottle path → C:\.
        assert_eq!(
            host_path_to_guest(&v, Path::new("/tmp/bottle/drive_c/App/out.txt")),
            Some(r"C:\App\out.txt".to_owned())
        );
        // Drive-D bridge → D:\.
        assert_eq!(
            host_path_to_guest(&v, Path::new("/Users/me/data/archive/a.7z")),
            Some(r"D:\archive\a.7z".to_owned())
        );
        // The bottle root itself maps to the drive root.
        assert_eq!(
            host_path_to_guest(&v, Path::new("/tmp/bottle/drive_c")),
            Some(r"C:\".to_owned())
        );
        // Outside both volumes → no drive mapping exists.
        assert_eq!(host_path_to_guest(&v, Path::new("/etc/passwd")), None);
        // A host path under some OTHER bottle is not guest-visible — only the
        // effective root (override or global app-data bottle) maps to C:.
        let no_bottle = VolumeConfig {
            bottle_root: None,
            drive_d_root: None,
        };
        assert_eq!(
            host_path_to_guest(&no_bottle, Path::new("/tmp/bottle/drive_c/x.txt")),
            None
        );
    }

    #[test]
    fn host_path_to_guest_resolves_symlink_prefixes() {
        // A real file under a real temp root: std::fs::canonicalize resolves
        // symlinks (on macOS /var → /private/var, /tmp → /private/tmp), so
        // the drop path AppKit delivers can carry a different prefix than
        // the bottle root — both sides must canonicalize to match (the
        // reported bug: drops under the bottle were skipped as "no guest
        // volume maps the host path").
        let root = std::env::temp_dir().join(format!("wie-firmlink-test-{}", std::process::id()));
        let drive_c = root.join("drive_c");
        std::fs::create_dir_all(&drive_c).expect("create test drive_c");
        let file = drive_c.join("sample.txt");
        std::fs::write(&file, b"x").expect("write test file");

        let volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        let canonical = std::fs::canonicalize(&file).expect("canonicalize test file");
        // The canonicalized form is what winit/AppKit hands the drop handler.
        assert_eq!(
            host_path_to_guest(&volumes, &canonical),
            Some(r"C:\sample.txt".to_owned())
        );
        // The raw form still works too.
        assert_eq!(
            host_path_to_guest(&volumes, &file),
            Some(r"C:\sample.txt".to_owned())
        );

        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn host_path_to_guest_strips_macos_firmlink_prefix() {
        // AppKit can deliver drop paths through the /System/Volumes/Data
        // firmlink prefix while the bottle root is the plain /Users/… form.
        // realpath does NOT resolve firmlinks, so the prefix must be
        // stripped explicitly for the two forms to compare equal.
        let v = VolumeConfig {
            bottle_root: Some(PathBuf::from("/Users/me/wie-bottle")),
            drive_d_root: None,
        };
        assert_eq!(
            host_path_to_guest(
                &v,
                Path::new("/System/Volumes/Data/Users/me/wie-bottle/drive_c/sample.txt")
            ),
            Some(r"C:\sample.txt".to_owned())
        );
        // The plain form still maps.
        assert_eq!(
            host_path_to_guest(&v, Path::new("/Users/me/wie-bottle/drive_c/sample.txt")),
            Some(r"C:\sample.txt".to_owned())
        );
    }

    #[test]
    fn confine_guest_path_collapses_dotdot_within_volume() {
        let v = VolumeConfig {
            bottle_root: Some(PathBuf::from("/tmp/bottle")),
            drive_d_root: None,
        };
        // Within-volume `..` ascent is allowed and collapses to the root.
        assert_eq!(
            confine_guest_path(&v, r"C:\App\.."),
            Some(r"C:\".to_owned())
        );
        assert_eq!(
            confine_guest_path(&v, r"C:\App\..\readme.txt"),
            Some(r"C:\readme.txt".to_owned())
        );
        assert_eq!(
            confine_guest_path(&v, r"C:\Windows\System32\..\win.ini"),
            Some(r"C:\Windows\win.ini".to_owned())
        );
        // `..` at or above the volume root escapes the bottle → rejected.
        assert_eq!(confine_guest_path(&v, r"C:\.."), None);
        assert_eq!(confine_guest_path(&v, r"C:\App\..\..\etc\passwd"), None);
        // Drive roots and bare drive letters confine to the volume root.
        assert_eq!(confine_guest_path(&v, r"C:\"), Some(r"C:\".to_owned()));
        assert_eq!(confine_guest_path(&v, r"C:"), Some(r"C:\".to_owned()));
        // Unmapped drives and host paths are not guest-visible.
        assert_eq!(confine_guest_path(&v, r"D:\x"), None);
        assert_eq!(confine_guest_path(&v, r"E:\x"), None);
        assert_eq!(confine_guest_path(&v, "/Users/me/x.txt"), None);
        assert_eq!(confine_guest_path(&v, r"\\server\share\x"), None);
    }

    #[test]
    fn confine_guest_path_keeps_drive_d_bridge_as_second_root() {
        let v = VolumeConfig {
            bottle_root: Some(PathBuf::from("/tmp/bottle")),
            drive_d_root: Some(PathBuf::from("/Users/me/data")),
        };
        assert_eq!(
            confine_guest_path(&v, r"D:\archive\a.7z"),
            Some(r"D:\archive\a.7z".to_owned())
        );
        assert_eq!(
            confine_guest_path(&v, r"D:\archive\.."),
            Some(r"D:\".to_owned())
        );
        // A D: path cannot ascend above the bridge root either.
        assert_eq!(confine_guest_path(&v, r"D:\archive\..\.."), None);
        assert_eq!(confine_guest_path(&v, r"D:\.."), None);
        // With no bridge configured, D: is not guest-visible.
        let no_bridge = VolumeConfig {
            bottle_root: Some(PathBuf::from("/tmp/bottle")),
            drive_d_root: None,
        };
        assert_eq!(confine_guest_path(&no_bridge, r"D:\archive\a.7z"), None);
    }

    #[test]
    fn confine_guest_path_never_requires_a_bottle() {
        // C: always exists — the default is the global app-data bottle, so
        // confinement never fails for lack of a configured root.
        let no_bottle = VolumeConfig::default();
        assert_eq!(
            confine_guest_path(&no_bottle, r"C:\App"),
            Some(r"C:\App".to_owned())
        );
        assert_eq!(
            confine_guest_path(&no_bottle, r"C:\"),
            Some(r"C:\".to_owned())
        );
        // Unmapped drives still confine to None.
        assert_eq!(confine_guest_path(&no_bottle, r"D:\x"), None);
        assert_eq!(confine_guest_path(&no_bottle, r"E:\x"), None);
    }

    #[test]
    fn default_config_resolves_c_to_the_global_bottle() {
        // No --root and no WIE_ROOT: guest C: maps into the app-data bottle.
        let no_bottle = VolumeConfig::default();
        let m = guest_path_to_host(&no_bottle, r"C:\App\out.txt").expect("default C: maps");
        assert_eq!(
            m.host,
            global_bottle_root()
                .join("drive_c")
                .join("App")
                .join("out.txt")
        );
        // The global root is the OS app-data dir under WIE/bottle.
        assert_eq!(
            global_bottle_root(),
            home_library_dir("Application Support")
                .expect("data dir")
                .join("WIE")
                .join("bottle")
        );
        #[cfg(target_os = "macos")]
        assert!(global_bottle_root().ends_with("Application Support/WIE/bottle"));
        // Host paths under the global drive_c map back to C:\.
        assert_eq!(
            host_path_to_guest(
                &no_bottle,
                &global_bottle_root().join("drive_c").join("x.txt")
            ),
            Some(r"C:\x.txt".to_owned())
        );
        // A host path under some OTHER bottle is not guest-visible.
        assert_eq!(
            host_path_to_guest(&no_bottle, Path::new("/tmp/bottle/drive_c/x.txt")),
            None
        );
    }

    #[test]
    fn explicit_override_replaces_the_global_bottle() {
        // An explicit root wins over the global default (per-session isolation).
        let with_bottle = VolumeConfig {
            bottle_root: Some(PathBuf::from("/tmp/bottle")),
            drive_d_root: None,
        };
        let m = guest_path_to_host(&with_bottle, r"C:\App\out.txt").expect("override maps");
        assert_eq!(m.host, PathBuf::from("/tmp/bottle/drive_c/App/out.txt"));
        assert_eq!(
            effective_bottle_root(&with_bottle),
            PathBuf::from("/tmp/bottle")
        );
        assert_eq!(
            effective_bottle_root(&VolumeConfig::default()),
            global_bottle_root()
        );
    }

    #[test]
    fn d_bridge_without_override_maps_d_through_the_bridge() {
        // D: resolution never needs a configured C: bottle — it maps through
        // the bridge, and C: falls back to the global default.
        let d_only = VolumeConfig {
            bottle_root: None,
            drive_d_root: Some(PathBuf::from("/Users/me/data")),
        };
        let m = guest_path_to_host(&d_only, r"D:\archive\a.7z").expect("d bridge maps");
        assert_eq!(m.host, PathBuf::from("/Users/me/data/archive/a.7z"));
        // C: still resolves through the global bottle alongside the bridge.
        let c = guest_path_to_host(&d_only, r"C:\App\out.txt").expect("C: maps with bridge");
        assert_eq!(
            c.host,
            global_bottle_root()
                .join("drive_c")
                .join("App")
                .join("out.txt")
        );
    }

    #[test]
    fn global_bottle_is_created_on_demand_by_file_ops() {
        // The policy: a file op with no --root and no WIE_ROOT succeeds and
        // creates the global bottle. This exercises the real app-data path
        // (the VFS backend's create_dir_all is what brings it into being).
        let no_bottle = VolumeConfig::default();
        let guest = r"C:\wie-global-bottle-test\probe.txt";
        let map = guest_path_to_host(&no_bottle, guest).expect("default C: maps");
        // Unique per run so a stale file from a crashed earlier run can't
        // masquerade as a fresh creation.
        let file = map
            .host
            .parent()
            .expect("mapped file has a parent dir")
            .join(format!("probe-{}.txt", std::process::id()));
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("create global bottle dirs");
        }
        std::fs::write(&file, b"global-bottle").expect("write through the global bottle");
        assert!(file.is_file(), "global bottle file must exist");
        let back = host_path_to_guest(&no_bottle, &file).expect("host maps back");
        assert!(back.starts_with(r"C:\"), "guest path is C: based: {back}");
        // Clean up only the file; the bottle itself stays (it is the product's
        // own app-data dir, legitimately created by the run).
        let _unused = std::fs::remove_file(&file);
    }

    /// A real bottle on disk with a small `drive_c` layout for mapping tests.
    fn temp_bottle(tag: &str) -> (PathBuf, VolumeConfig) {
        let root = std::env::temp_dir().join(format!("wie-{tag}-{}", std::process::id()));
        // A crashed earlier run (same pid reused) may have left this dir; a
        // stale symlink/`drive_c` would make the fixture setup fail.
        let _unused = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("drive_c").join("App")).expect("create drive_c/App");
        let volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        (root, volumes)
    }

    #[cfg(unix)]
    #[test]
    fn guest_path_to_host_rejects_symlink_escape() {
        // A bottle symlink pointing at a host dir outside the root: the
        // mapping must fail (None) so a direct file op cannot follow it on
        // the host — real Windows semantics for a junction resolving outside
        // the volume.
        let (root, volumes) = temp_bottle("escape");
        let outside = root.join("outside-secret");
        std::fs::create_dir_all(&outside).expect("create outside dir");
        std::os::unix::fs::symlink(&outside, root.join("drive_c").join("App").join("leak"))
            .expect("create escape symlink");

        // An existing file through the symlink → the resolved target escapes.
        assert!(guest_path_to_host(&volumes, r"C:\App\leak\secret.txt").is_none());
        // The symlink itself resolves outside → the op on it fails too.
        assert!(guest_path_to_host(&volumes, r"C:\App\leak").is_none());
        // A normal in-bottle path still maps.
        let m = guest_path_to_host(&volumes, r"C:\App\ok.txt").expect("in-bottle maps");
        assert_eq!(m.host, root.join("drive_c").join("App").join("ok.txt"));

        let _unused = std::fs::remove_dir_all(&root);
    }

    /// The one-call check, which only decides below a root that is not behind a
    /// link itself, like the bottle's.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_link_in_the_path_is_found_in_one_call() {
        let (root, _) = temp_bottle("one-call");
        let root = root.canonicalize().expect("canonical root");
        let app = root.join("drive_c").join("App");
        std::fs::write(app.join("file.txt"), b"x").expect("file");
        std::os::unix::fs::symlink(&app, root.join("drive_c").join("link")).expect("link");
        std::os::unix::fs::symlink("/nowhere", app.join("dangling")).expect("link");
        assert!(no_symlink_in(&app.join("file.txt")));
        assert!(no_symlink_in(&app.join("missing").join("file.txt")));
        for path in ["link", "link/file.txt", "link/missing", "App/dangling"] {
            assert!(!no_symlink_in(&root.join("drive_c").join(path)), "{path}");
        }
        let _unused = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn guest_path_to_host_maps_in_bottle_symlinks_to_in_bottle_targets() {
        // A symlink that stays inside the bottle is not an escape: the
        // resolved target keeps the mapping (the raw path is returned; the
        // host resolves the link on open, landing in-bottle).
        let (root, volumes) = temp_bottle("symlink-ok");
        std::os::unix::fs::symlink(
            root.join("drive_c").join("App"),
            root.join("drive_c").join("alias"),
        )
        .expect("create in-bottle symlink");
        let m = guest_path_to_host(&volumes, r"C:\alias\file.txt").expect("in-bottle link maps");
        assert_eq!(m.host, root.join("drive_c").join("alias").join("file.txt"));

        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn guest_path_to_host_maps_create_case_nonexistent_target() {
        // Create-case: neither the target nor its parent exists yet. The
        // deepest existing ancestor canonicalizes in-bottle and the final
        // components append verbatim, so the mapping succeeds.
        let (root, volumes) = temp_bottle("create-case");
        let m =
            guest_path_to_host(&volumes, r"C:\App\new\deep\file.txt").expect("create-case maps");
        assert_eq!(
            m.host,
            root.join("drive_c")
                .join("App")
                .join("new")
                .join("deep")
                .join("file.txt")
        );

        // A brand-new bottle (nothing under it exists) maps its drive root.
        let fresh = std::env::temp_dir().join(format!("wie-fresh-{}", std::process::id()));
        let _unused = std::fs::remove_dir_all(&fresh);
        let fresh_volumes = VolumeConfig {
            bottle_root: Some(fresh.clone()),
            drive_d_root: None,
        };
        let m = guest_path_to_host(&fresh_volumes, r"C:\x.txt").expect("fresh bottle maps");
        assert_eq!(m.host, fresh.join("drive_c").join("x.txt"));

        let _unused = std::fs::remove_dir_all(&root);
        let _unused = std::fs::remove_dir_all(&fresh);
    }

    #[test]
    fn property_round_trip_guest_host_guest_preserves_path() {
        // guest → host → guest must recover the original guest path for every
        // sampled in-bottle path, whether or not the mapped file exists on the
        // host (create-cases go through the same pipeline).
        let (root, volumes) = temp_bottle("roundtrip");
        for guest in [
            r"C:\App\out.txt",
            r"C:\App\sub\deep\file.bin",
            r"C:\App\new\not-there.txt", // create-case: does not exist on host
            r"C:\root.txt",
            r"C:\",
        ] {
            let Some(map) = guest_path_to_host(&volumes, guest) else {
                panic!("in-bottle path must map: {guest}");
            };
            let back = host_path_to_guest(&volumes, &map.host).unwrap_or_else(|| {
                panic!("host must map back for {guest}: {}", map.host.display())
            });
            assert_eq!(back, guest, "round-trip must preserve the path");
        }
        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn property_confinement_holds_across_case_and_separator_variants() {
        // The confinement is invariant under guest-side case and separator
        // variants: every spelling of an in-bottle path maps to the same
        // host location, and none of them escapes the root.
        let (root, volumes) = temp_bottle("confinement");
        for guest in [
            r"C:\App\out.txt",
            r"c:\app\out.txt",
            r"C:/App/out.txt",
            r"C:\App\.\out.txt",
            r"C:\App\.\.\out.txt",
        ] {
            let Some(map) = guest_path_to_host(&volumes, guest) else {
                panic!("variant must map: {guest}");
            };
            // Component case is preserved verbatim (documented), so compare
            // the normalized target — same underlying in-bottle file.
            let canonical = normalize_host_path(&map.host)
                .to_string_lossy()
                .to_ascii_lowercase();
            let expected = normalize_host_path(&root.join("drive_c").join("App").join("out.txt"))
                .to_string_lossy()
                .to_ascii_lowercase();
            assert_eq!(
                canonical, expected,
                "variant must land on the same host target: {guest}"
            );
        }
        // And no escape probe maps (raw `..` is rejected before mapping).
        for escape in [
            r"C:\..\..\etc\passwd",
            r"C:\App\..\..\..\etc\passwd",
            r"C:\App\sub\..\..\..\etc\passwd",
            r"D:\anything",
        ] {
            assert!(
                guest_path_to_host(&volumes, escape).is_none(),
                "escape must not map: {escape}"
            );
        }
        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_default_skeleton_materializes_the_full_windows_folder_set() {
        // A fresh bottle root: nothing exists yet. Seeding must create every
        // default folder — system roots, Program Files, Public, the WIE
        // profile with its per-user subfolders, Temp — under drive_c.
        let root = std::env::temp_dir().join(format!("wie-seed-{}", std::process::id()));
        let _unused = std::fs::remove_dir_all(&root);
        seed_default_skeleton(&root).expect("seeding a fresh bottle must succeed");

        for rel in BOTTLE_SKELETON_DIRS {
            let dir = root.join("drive_c").join(rel);
            assert!(
                dir.is_dir(),
                "seeded skeleton dir must exist: {}",
                dir.display()
            );
        }

        // Idempotent: re-seeding a materialized bottle is a no-op (re-runs).
        seed_default_skeleton(&root).expect("re-seeding must not error");
        for rel in BOTTLE_SKELETON_DIRS {
            let dir = root.join("drive_c").join(rel);
            assert!(dir.is_dir(), "re-seed keeps every dir: {}", dir.display());
        }

        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seeded_skeleton_paths_map_into_the_bottle() {
        // Every seeded folder is guest-visible as a `C:\` path inside the
        // bottle, and resolves to the same host dir the seed created.
        let root = std::env::temp_dir().join(format!("wie-seed-map-{}", std::process::id()));
        let _unused = std::fs::remove_dir_all(&root);
        seed_default_skeleton(&root).expect("seed");
        let volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        for rel in BOTTLE_SKELETON_DIRS {
            let guest = format!(r"C:\{}", rel.replace('/', r"\"));
            let map = guest_path_to_host(&volumes, &guest)
                .unwrap_or_else(|| panic!("seeded dir must map: {guest}"));
            let expected = root.join("drive_c").join(rel);
            assert_eq!(map.host, expected, "seeded dir maps to its host location");
            assert!(map.host.is_dir(), "mapped dir exists on disk");
        }
        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_default_skeleton_never_requires_a_bottle() {
        // The default-constructed config resolves C: to the global app-data
        // bottle, which seeding materializes on demand — the same no-setup
        // policy as file ops.
        let no_bottle = VolumeConfig::default();
        seed_default_skeleton(&effective_bottle_root(&no_bottle))
            .expect("seeding the global bottle must succeed");
        for rel in BOTTLE_SKELETON_DIRS {
            let dir = effective_bottle_root(&no_bottle).join("drive_c").join(rel);
            assert!(dir.is_dir(), "global bottle seeded: {}", dir.display());
        }
        // Leave only the skeleton dirs in place — the global bottle is the
        // product's own app-data layout and legitimately persists.
    }
    #[test]
    fn gm_dls_seeds_the_guest_bank_from_the_host_file() {
        // `dmsynth.dll` opens C:\Windows\System32\drivers\gm.dls; the bank
        // comes from the host, so a fresh bottle has a real General MIDI set
        // without WIE shipping one.
        let root = std::env::temp_dir().join(format!("wie-gmdls-{}", std::process::id()));
        let source = std::env::temp_dir().join(format!("wie-gmdls-src-{}", std::process::id()));
        let _unused = std::fs::remove_dir_all(&root);
        std::fs::write(&source, b"RIFF....DLS ").expect("host bank fixture");
        let drive_c = root.join("drive_c");

        seed_gm_dls_from(&source, &drive_c).expect("seeding the bank must succeed");

        let target = drive_c.join("Windows/System32/drivers/gm.dls");
        assert!(target.is_file(), "bank seeded at {}", target.display());
        assert_eq!(
            std::fs::read(&target).expect("seeded bank"),
            b"RIFF....DLS "
        );
        std::fs::remove_file(&source).ok();
        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gm_dls_never_overwrites_a_guest_bank() {
        // A bottle that already holds a bank (a guest installed one) keeps it.
        let root = std::env::temp_dir().join(format!("wie-gmdls-keep-{}", std::process::id()));
        let source = std::env::temp_dir().join(format!("wie-gmdls-new-{}", std::process::id()));
        let _unused = std::fs::remove_dir_all(&root);
        std::fs::write(&source, b"host bank").expect("host bank fixture");
        let drive_c = root.join("drive_c");
        let target = drive_c.join("Windows/System32/drivers/gm.dls");
        std::fs::create_dir_all(target.parent().expect("drivers dir")).expect("drivers dir");
        std::fs::write(&target, b"guest bank").expect("existing bank");

        seed_gm_dls_from(&source, &drive_c).expect("re-seeding must not error");

        assert_eq!(std::fs::read(&target).expect("bank"), b"guest bank");
        std::fs::remove_file(&source).ok();
        let _unused = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gm_dls_seeding_is_a_no_op_without_a_host_bank() {
        // Not macOS, or a host without the CoreAudio bank: nothing is created,
        // and the session still starts.
        let root = std::env::temp_dir().join(format!("wie-gmdls-none-{}", std::process::id()));
        let _unused = std::fs::remove_dir_all(&root);
        let drive_c = root.join("drive_c");
        let missing = root.join("no-such-host-bank.dls");

        seed_gm_dls_from(&missing, &drive_c).expect("a missing host bank is not an error");

        assert!(!drive_c.join("Windows/System32/drivers").exists());
        let _unused = std::fs::remove_dir_all(&root);
    }
}
