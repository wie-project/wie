//! Host / virtual FS backend ops for the guest path namespace.

use super::path::{guest_basename, paths_equal_ci, wildcard_match};
use super::volume::{VolumeConfig, guest_path_to_host};
use foldhash::HashMapExt;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Win32-ish file attributes we surface.
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

// ── Host stat cache ────────────────────────────────────────────────────
//
// A guest file probe typically costs 3-4 real `stat()` syscalls: 7-Zip does
// `GetFileAttributes` → `CreateFile` → `GetFileInformationByHandle` →
// `CloseHandle` per archive member. On a wide directory tree that dominates
// scan time.
//
// Two independent guards keep the cache honest:
//
// 1. **Mutation epoch** — every mutating VFS entry point bumps
//    [`FS_EPOCH`]. A cache entry recorded at an older epoch is discarded,
//    so writes *we* perform are never masked by a stale hit. This is exact,
//    not heuristic.
// 2. **Wall-clock TTL** — bounds staleness w.r.t. mutations made by other
//    host processes, which we cannot observe. Deliberately short: the
//    3-4 stats inside one guest API sequence land microseconds apart, so a
//    small TTL captures the whole win while keeping externally-visible
//    staleness under [`STAT_TTL`].
//
// Prior behaviour also had no cross-process guarantee — each `stat()` was a
// point-in-time snapshot — so this narrows, rather than introduces, a race.

/// Global filesystem mutation counter; bumped by every mutating entry point.
static FS_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Max age of a cached stat before it is re-issued.
const STAT_TTL: std::time::Duration = std::time::Duration::from_millis(50);

/// Cap on cached paths per thread; cleared wholesale on overflow (a scan that
/// touches this many distinct paths gets no reuse from the older entries anyway).
const STAT_CACHE_CAP: usize = 1024;

#[derive(Clone)]
struct StatCacheEntry {
    epoch: u64,
    at: std::time::Instant,
    stat: PathStat,
}

thread_local! {
    static STAT_CACHE: std::cell::RefCell<foldhash::HashMap<PathBuf, StatCacheEntry>> =
        std::cell::RefCell::new(foldhash::HashMap::new());
}

/// Invalidate every cached stat. Called by mutating entry points.
///
/// Uses a global epoch bump rather than a targeted eviction: mutations are
/// rare relative to stats, and a bump is one relaxed atomic add versus
/// having to reason about which derived paths a rename/copy touched.
pub fn bump_fs_epoch() {
    FS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn stat_cache_get(host: &Path) -> Option<PathStat> {
    let epoch_now = FS_EPOCH.load(std::sync::atomic::Ordering::Relaxed);
    STAT_CACHE.with(|c| {
        let cache = c.borrow();
        let entry = cache.get(host)?;
        if entry.epoch != epoch_now || entry.at.elapsed() > STAT_TTL {
            return None;
        }
        Some(entry.stat.clone())
    })
}

fn stat_cache_put(host: &Path, stat: &PathStat) {
    let epoch_now = FS_EPOCH.load(std::sync::atomic::Ordering::Relaxed);
    STAT_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= STAT_CACHE_CAP {
            cache.clear();
        }
        cache.insert(
            host.to_path_buf(),
            StatCacheEntry {
                epoch: epoch_now,
                at: std::time::Instant::now(),
                stat: stat.clone(),
            },
        );
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    NotFound,
    File,
    Directory,
}

/// The three times Windows keeps for a file, as `FILETIME` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTimes {
    pub creation: u64,
    pub access: u64,
    pub write: u64,
}

impl Default for FileTimes {
    /// What a file with no host backing (synthetic directory, virtual file)
    /// reports: a fixed date, so it never looks changed.
    fn default() -> Self {
        let fixed = crate::kernel32::FIXED_SYSTEM_FILETIME;
        Self {
            creation: fixed,
            access: fixed,
            write: fixed,
        }
    }
}

impl From<&fs::Metadata> for FileTimes {
    fn from(meta: &fs::Metadata) -> Self {
        let fixed = Self::default();
        let filetime = |time: std::io::Result<SystemTime>, fallback| {
            time.ok()
                .and_then(system_time_to_filetime)
                .unwrap_or(fallback)
        };
        Self {
            creation: filetime(meta.created(), fixed.creation),
            access: filetime(meta.accessed(), fixed.access),
            write: filetime(meta.modified(), fixed.write),
        }
    }
}

/// 1601-01-01 to 1970-01-01, in the 100 ns units of a `FILETIME`.
const UNIX_EPOCH_FILETIME: i128 = 116_444_736_000_000_000;

fn system_time_to_filetime(time: SystemTime) -> Option<u64> {
    let nanos = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i128::try_from(after.as_nanos()).ok()?,
        Err(before) => -i128::try_from(before.duration().as_nanos()).ok()?,
    };
    u64::try_from(nanos.div_euclid(100) + UNIX_EPOCH_FILETIME).ok()
}

fn filetime_to_system_time(filetime: u64) -> Option<SystemTime> {
    let ticks = i128::from(filetime) - UNIX_EPOCH_FILETIME;
    let magnitude = u64::try_from(ticks.unsigned_abs()).ok()?;
    let offset = Duration::new(
        magnitude / 10_000_000,
        u32::try_from(magnitude % 10_000_000).ok()? * 100,
    );
    if ticks < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(offset)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(offset)
    }
}

/// The times of a host-backed file, through the stat cache.
pub fn host_file_times(host: &Path) -> FileTimes {
    stat_host_path(host).times
}

/// Set the times of a host file; `None` leaves that one as it is.
pub fn set_host_file_times(
    host: &Path,
    creation: Option<u64>,
    access: Option<u64>,
    write: Option<u64>,
) -> std::io::Result<()> {
    use std::os::darwin::fs::FileTimesExt;
    let mut times = fs::FileTimes::new();
    if let Some(time) = creation.and_then(filetime_to_system_time) {
        times = times.set_created(time);
    }
    if let Some(time) = access.and_then(filetime_to_system_time) {
        times = times.set_accessed(time);
    }
    if let Some(time) = write.and_then(filetime_to_system_time) {
        times = times.set_modified(time);
    }
    bump_fs_epoch();
    File::open(host)?.set_times(times)
}

#[derive(Debug, Clone)]
pub struct PathStat {
    pub kind: PathKind,
    pub size: u64,
    pub attributes: u32,
    pub times: FileTimes,
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub attributes: u32,
    pub size: u64,
    pub times: FileTimes,
}

/// What a guest path is resolved against: bottle, D:, mounts, virtual files and
/// the main PE.
///
/// A copy, so that a handler can ask the host about a path without the session's
/// state.
pub struct ResolveCtx {
    pub volumes: VolumeConfig,
    pub main_module_path: String,
    pub main_module_file_name: String,
    pub host_file_mounts: Vec<(String, PathBuf)>,
    pub virtual_files: Vec<(String, usize)>,
    /// Synthetic directories that always exist as dirs (skeleton / known probes).
    pub synthetic_dirs: &'static [&'static str],
}

impl ResolveCtx {
    /// The session's paths as they are now.
    pub fn of(state: &crate::WinApiState) -> Self {
        let files = &state.file_io;
        Self {
            volumes: files.volumes.clone(),
            main_module_path: state.process.main_module_path.clone(),
            main_module_file_name: state.process.main_module_file_name.clone(),
            host_file_mounts: files
                .host_file_mounts
                .iter()
                .map(|mount| (mount.guest_path.clone(), mount.host_path.clone()))
                .collect(),
            virtual_files: files
                .virtual_files
                .iter()
                .map(|file| (file.guest_path.clone(), file.bytes.len()))
                .collect(),
            synthetic_dirs: super::DEFAULT_SYNTHETIC_DIRS,
        }
    }

    pub fn path_is_main_module(&self, path: &str) -> bool {
        paths_equal_ci(path, &self.main_module_path)
            || guest_basename(path).eq_ignore_ascii_case(&self.main_module_file_name)
    }
}

/// Stat a guest path.
pub fn stat_path(ctx: &ResolveCtx, full_path: &str) -> PathStat {
    if full_path.is_empty() {
        return not_found();
    }

    // Drive root and synthetic dirs.
    let norm = full_path.trim_end_matches('\\');
    if is_drive_root(full_path) || is_synthetic_dir(ctx, full_path) {
        return PathStat {
            kind: PathKind::Directory,
            size: 0,
            attributes: FILE_ATTRIBUTE_DIRECTORY,
            times: mapped_times(ctx, full_path),
        };
    }

    if ctx.path_is_main_module(full_path) {
        return PathStat {
            kind: PathKind::File,
            size: 0, // caller may fill from executable bytes
            attributes: FILE_ATTRIBUTE_ARCHIVE,
            times: mapped_times(ctx, full_path),
        };
    }

    for (guest, host) in &ctx.host_file_mounts {
        if paths_equal_ci(full_path, guest) {
            return stat_host_path(host);
        }
    }

    for (guest, size) in &ctx.virtual_files {
        if paths_equal_ci(full_path, guest) {
            return PathStat {
                kind: PathKind::File,
                size: u64::try_from(*size).unwrap_or(0),
                attributes: FILE_ATTRIBUTE_ARCHIVE,
                times: FileTimes::default(),
            };
        }
    }

    if let Some(map) = guest_path_to_host(&ctx.volumes, full_path) {
        return stat_host_path(&map.host);
    }

    // Without bottle, treat synthetic dirs only; files unknown.
    // Also: trailing slash → directory probe of parent name.
    if full_path.ends_with('\\') || full_path.ends_with('/') {
        let parent = norm;
        if is_synthetic_dir(ctx, parent) {
            return PathStat {
                kind: PathKind::Directory,
                size: 0,
                attributes: FILE_ATTRIBUTE_DIRECTORY,
                times: FileTimes::default(),
            };
        }
    }

    not_found()
}

/// Times for a path answered without a host stat, so a query by path and one
/// by handle agree when the bottle does hold the file.
fn mapped_times(ctx: &ResolveCtx, full_path: &str) -> FileTimes {
    guest_path_to_host(&ctx.volumes, full_path)
        .map_or_else(FileTimes::default, |map| host_file_times(&map.host))
}

fn not_found() -> PathStat {
    PathStat {
        kind: PathKind::NotFound,
        size: 0,
        attributes: 0,
        times: FileTimes::default(),
    }
}

fn is_drive_root(path: &str) -> bool {
    let trimmed = path.trim_end_matches(['\\', '/']);
    let path_bytes = trimmed.as_bytes();
    path_bytes.len() == 2
        && path_bytes.get(1) == Some(&b':')
        && path_bytes.first().is_some_and(u8::is_ascii_alphabetic)
}

fn is_synthetic_dir(ctx: &ResolveCtx, path: &str) -> bool {
    let trimmed = path.trim_end_matches(['\\', '/']);
    for synthetic_dir in ctx.synthetic_dirs {
        if paths_equal_ci(trimmed, synthetic_dir) {
            return true;
        }
    }
    // Prefix of any synthetic path that is a directory component chain.
    // e.g. C:\Users, C:\Users\WIE, C:\Windows
    let lower = trimmed.to_ascii_lowercase();
    for synthetic_dir in ctx.synthetic_dirs {
        let lowered_dir = synthetic_dir.trim_end_matches('\\').to_ascii_lowercase();
        if lowered_dir.starts_with(&lower)
            && (lowered_dir.len() == lower.len()
                || lowered_dir.as_bytes().get(lower.len()) == Some(&b'\\'))
        {
            return true;
        }
    }
    false
}

fn stat_host_path(host: &Path) -> PathStat {
    if let Some(hit) = stat_cache_get(host) {
        return hit;
    }
    let stat = stat_host_path_uncached(host);
    stat_cache_put(host, &stat);
    stat
}

fn stat_host_path_uncached(host: &Path) -> PathStat {
    match fs::metadata(host) {
        Ok(meta) if meta.is_dir() => PathStat {
            kind: PathKind::Directory,
            size: 0,
            attributes: FILE_ATTRIBUTE_DIRECTORY,
            times: FileTimes::from(&meta),
        },
        Ok(meta) if meta.is_file() => PathStat {
            kind: PathKind::File,
            size: meta.len(),
            attributes: FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_NORMAL,
            times: FileTimes::from(&meta),
        },
        _ => not_found(),
    }
}

/// Directory entries for a guest path. Host files that `mask` rules out are left
/// out unread, the other entries are not filtered.
fn list_dir(ctx: &ResolveCtx, dir_path: &str, mask: &str) -> Vec<DirEntry> {
    let mut entries = Vec::new();

    // Always include . and .. for real/synthetic dirs that exist.
    let dir_stat = stat_path(ctx, dir_path);
    if dir_stat.kind != PathKind::Directory {
        return entries;
    }

    entries.push(DirEntry {
        name: ".".to_owned(),
        attributes: FILE_ATTRIBUTE_DIRECTORY,
        size: 0,
        times: FileTimes::default(),
    });
    entries.push(DirEntry {
        name: "..".to_owned(),
        attributes: FILE_ATTRIBUTE_DIRECTORY,
        size: 0,
        times: FileTimes::default(),
    });

    if let Some(map) = guest_path_to_host(&ctx.volumes, dir_path)
        && map.host.is_dir()
        && let Ok(rd) = fs::read_dir(&map.host)
    {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if !wildcard_match(mask, &name) {
                continue;
            }
            let meta = ent.metadata().ok();
            let is_dir = meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
            let size = meta.as_ref().map_or(0, std::fs::Metadata::len);
            entries.push(DirEntry {
                name,
                attributes: if is_dir {
                    FILE_ATTRIBUTE_DIRECTORY
                } else {
                    FILE_ATTRIBUTE_ARCHIVE
                },
                size,
                times: meta.as_ref().map(FileTimes::from).unwrap_or_default(),
            });
        }
    }

    // Virtual files whose parent is this dir.
    let dir_norm = dir_path.trim_end_matches('\\');
    for (guest, size) in &ctx.virtual_files {
        let parent = super::path::guest_parent(guest);
        if paths_equal_ci(&parent, dir_norm) || paths_equal_ci(&parent, dir_path) {
            entries.push(DirEntry {
                name: guest_basename(guest).to_owned(),
                attributes: FILE_ATTRIBUTE_ARCHIVE,
                size: u64::try_from(*size).unwrap_or(0),
                times: FileTimes::default(),
            });
        }
    }

    // Mounts in this dir.
    for (guest, host) in &ctx.host_file_mounts {
        let parent = super::path::guest_parent(guest);
        if paths_equal_ci(&parent, dir_norm) || paths_equal_ci(&parent, dir_path) {
            let (size, times) = fs::metadata(host).map_or((0, FileTimes::default()), |m| {
                (m.len(), FileTimes::from(&m))
            });
            entries.push(DirEntry {
                name: guest_basename(guest).to_owned(),
                attributes: FILE_ATTRIBUTE_ARCHIVE,
                size,
                times,
            });
        }
    }

    // Main module if under dir.
    if !ctx.main_module_path.is_empty() {
        let parent = super::path::guest_parent(&ctx.main_module_path);
        if paths_equal_ci(&parent, dir_norm) || paths_equal_ci(&parent, dir_path) {
            let name = ctx.main_module_file_name.to_owned();
            if !entries.iter().any(|e| e.name.eq_ignore_ascii_case(&name)) {
                entries.push(DirEntry {
                    name,
                    attributes: FILE_ATTRIBUTE_ARCHIVE,
                    size: 0,
                    times: FileTimes::default(),
                });
            }
        }
    }

    // Child synthetic dirs one level below.
    let dir_lower = dir_norm.to_ascii_lowercase();
    for synthetic_dir in ctx.synthetic_dirs {
        let lowered_dir = synthetic_dir.trim_end_matches('\\').to_ascii_lowercase();
        if let Some(rest) = lowered_dir.strip_prefix(&dir_lower) {
            let rest = rest.trim_start_matches('\\');
            if rest.is_empty() {
                continue;
            }
            if !rest.contains('\\') {
                let name = guest_basename(synthetic_dir).to_owned();
                if !entries.iter().any(|e| e.name.eq_ignore_ascii_case(&name)) {
                    entries.push(DirEntry {
                        name,
                        attributes: FILE_ATTRIBUTE_DIRECTORY,
                        size: 0,
                        times: FileTimes::default(),
                    });
                }
            }
        }
    }

    entries
}

/// Filter list_dir by wildcard mask.
pub fn list_dir_filtered(ctx: &ResolveCtx, dir_path: &str, mask: &str) -> Vec<DirEntry> {
    let mask = if mask.is_empty() || mask == "*.*" {
        "*"
    } else {
        mask
    };
    list_dir(ctx, dir_path, mask)
        .into_iter()
        .filter(|e| wildcard_match(mask, &e.name))
        .collect()
}

/// File length via the shared stat cache (avoids a bare `metadata` syscall).
pub fn host_file_len(path: &Path) -> std::io::Result<u64> {
    let stat = stat_host_path(path);
    if stat.kind == PathKind::NotFound {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    Ok(stat.size)
}

/// Create parent dirs and empty file on host.
pub fn create_host_file(path: &Path) -> std::io::Result<()> {
    bump_fs_epoch();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    File::create(path)?;
    Ok(())
}

pub fn mkdir_host(path: &Path) -> std::io::Result<()> {
    bump_fs_epoch();
    fs::create_dir_all(path)
}

pub fn remove_file_host(path: &Path) -> std::io::Result<()> {
    bump_fs_epoch();
    fs::remove_file(path)
}

pub fn remove_dir_host(path: &Path) -> std::io::Result<()> {
    bump_fs_epoch();
    fs::remove_dir(path)
}

/// Remove a folder and all that is in it. A link in it is removed, not followed.
pub fn remove_tree_host(path: &Path) -> std::io::Result<()> {
    bump_fs_epoch();
    fs::remove_dir_all(path)
}

pub fn rename_host(from: &Path, to: &Path) -> std::io::Result<()> {
    bump_fs_epoch();
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(from, to)
}

pub fn copy_host(from: &Path, to: &Path) -> std::io::Result<u64> {
    bump_fs_epoch();
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(from, to)
}

/// Write `bytes` at `offset` of the host file at `path`, creating it if needed.
pub fn host_write_at(path: &Path, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    write_file_at(&file, offset, bytes)
}

/// Open an existing host file for a guest handle.
///
/// The guest's access rights are kept by the handle, not by the descriptor: it
/// is opened for writing whenever the host allows that. `must_write` refuses a
/// file the host only lets us read.
pub fn open_host_file(path: &Path, must_write: bool) -> std::io::Result<File> {
    match OpenOptions::new().read(true).write(true).open(path) {
        Err(error)
            if !must_write
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
        {
            File::open(path)
        }
        opened => opened,
    }
}

/// Create the host file at `path`, or empty the one that is there.
pub fn create_open_host_file(path: &Path) -> std::io::Result<File> {
    let created = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path);
    bump_fs_epoch();
    created
}

/// Fill `buffer` from `offset` of an open file; short only at the end of it.
pub fn read_file_at(file: &File, offset: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut done = 0;
    while let Some(rest) = buffer.get_mut(done..).filter(|rest| !rest.is_empty()) {
        match file.read_at(rest, offset.saturating_add(done as u64)) {
            Ok(0) => break,
            Ok(count) => done += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(done)
}

/// Write `bytes` at `offset` of an open file, extending it as needed.
pub fn write_file_at(file: &File, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
    let written = file.write_all_at(bytes, offset);
    // After the write: a stat cached while it ran must not outlive it.
    bump_fs_epoch();
    written
}

/// Truncate or extend an open file.
pub fn set_file_len(file: &File, length: u64) -> std::io::Result<()> {
    let resized = file.set_len(length);
    bump_fs_epoch();
    resized
}

/// Default synthetic directory list for Win10 skeleton probes.
///
/// Mirrors [`BOTTLE_SKELETON_DIRS`](super::volume::BOTTLE_SKELETON_DIRS): these
/// paths report as directories even before a bottle is seeded, and their
/// children list in `list_dir`. The seeded skeleton makes them real on the
/// host; this list is the virtual fallback.
pub const DEFAULT_SYNTHETIC_DIRS: &[&str] = &[
    r"C:\",
    r"C:\App",
    r"C:\Windows",
    r"C:\Windows\System32",
    r"C:\Windows\SysWOW64",
    r"C:\Program Files",
    r"C:\Program Files\Common Files",
    r"C:\Program Files (x86)",
    r"C:\ProgramData",
    r"C:\Users",
    r"C:\Users\Public",
    r"C:\Users\Public\Documents",
    r"C:\Users\WIE",
    r"C:\Users\WIE\Desktop",
    r"C:\Users\WIE\Documents",
    r"C:\Users\WIE\Downloads",
    r"C:\Users\WIE\Pictures",
    r"C:\Users\WIE\Music",
    r"C:\Users\WIE\Videos",
    r"C:\Users\WIE\AppData",
    r"C:\Users\WIE\AppData\Roaming",
    r"C:\Users\WIE\AppData\Local",
    r"C:\Users\WIE\AppData\Local\Temp",
    r"C:\Users\WIE\AppData\LocalLow",
    r"C:\Users\WIE\Favorites",
    r"C:\Users\WIE\Links",
    r"C:\Users\WIE\Saved Games",
    r"C:\Users\WIE\Searches",
    r"C:\Users\WIE\Templates",
    r"C:\Users\WIE\Contacts",
    r"C:\Temp",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_finds_what_its_mask_names() {
        let root = std::env::temp_dir().join(format!("wie-find-{}", std::process::id()));
        let dir = root.join("drive_c").join("Find");
        fs::create_dir_all(dir.join("Sub")).expect("create");
        fs::write(dir.join("One.txt"), b"12345").expect("write");
        fs::write(dir.join("two.dat"), b"").expect("write");
        let ctx = ResolveCtx {
            volumes: super::super::volume::VolumeConfig {
                bottle_root: Some(root.clone()),
                drive_d_root: None,
            },
            main_module_path: String::new(),
            main_module_file_name: String::new(),
            host_file_mounts: Vec::new(),
            virtual_files: Vec::new(),
            synthetic_dirs: &[],
        };
        let found = |mask: &str| {
            let mut names: Vec<_> = list_dir_filtered(&ctx, r"C:\Find", mask)
                .into_iter()
                .map(|entry| (entry.name, entry.size, entry.attributes))
                .collect();
            names.sort();
            names
        };
        let one = ("One.txt".to_owned(), 5, FILE_ATTRIBUTE_ARCHIVE);
        assert_eq!(found("ONE.TXT"), [one.clone()], "with its name on disk");
        assert_eq!(found("*.txt"), [one]);
        let sub = found("sub");
        assert_eq!(sub.len(), 1);
        assert_eq!((&*sub[0].0, sub[0].2), ("Sub", FILE_ATTRIBUTE_DIRECTORY));
        assert!(found("three").is_empty());
        assert_eq!(found("*.*").len(), 5, "with the two dot entries");
        fs::remove_dir_all(&root).expect("clean up");
    }
}
