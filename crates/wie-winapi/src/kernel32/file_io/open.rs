use super::{
    CREATE_ALWAYS, CREATE_NEW, Context, ERROR_ACCESS_DENIED, ERROR_FILE_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    FILE_ATTRIBUTE_DIRECTORY, INVALID_FILE_ATTRIBUTES, OPEN_ALWAYS, OPEN_EXISTING, OpenGuestFile,
    Path, Result, TRUNCATE_EXISTING, WinApiState, file_attributes_for_path, is_loaded_image_path,
    is_main_module_path, resolve_full_windows_path,
};
use crate::vfs::is_null_device;
use std::path::PathBuf;

/// `FILE_FLAG_DELETE_ON_CLOSE` (`dwFlagsAndAttributes` bit 26). Microsoft
/// Learn: "The file is to be deleted immediately after all of its handles are
/// closed". Requires `DELETE` access, which the CRT's `tmpfile()` asks for.
pub(crate) const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
/// `CreateFileW` flag that lets a directory be opened as a handle.
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

pub(crate) fn guest_basename(path: &str) -> &str {
    crate::vfs::guest_basename(path)
}
pub(crate) fn paths_match_guest(requested: &str, candidate: &str) -> bool {
    crate::vfs::paths_equal_ci(requested, candidate)
}
pub(crate) fn find_open_file(state: &WinApiState, handle: u64) -> Option<&OpenGuestFile> {
    state.file_io.open_files.get(&handle)
}
pub(crate) fn find_open_file_mut(
    state: &mut WinApiState,
    handle: u64,
) -> Option<&mut OpenGuestFile> {
    state.file_io.open_files.get_mut(&handle)
}
pub(crate) fn is_open_file_handle(state: &WinApiState, handle: u64) -> bool {
    state.file_io.open_files.contains_key(&handle)
}
pub fn open_guest_path(state: &mut WinApiState, guest_path: &str) -> Result<u64> {
    match open_or_create_guest_path(state, guest_path, 0, OPEN_EXISTING) {
        Ok(
            OpenFileOutcome::Handle(handle)
            | OpenFileOutcome::HandleExists(handle)
            | OpenFileOutcome::HandleCreated(handle),
        ) => Ok(handle),
        Err(code) => anyhow::bail!("open_guest_path failed: win32 error {code}"),
    }
}
pub(crate) fn open_or_create_guest_path(
    state: &mut WinApiState,
    guest_path: &str,
    desired_access: u64,
    creation_disposition: u64,
) -> std::result::Result<OpenFileOutcome, u32> {
    let request = OpenRequest::new(state, guest_path, desired_access, creation_disposition, 0)?;
    let found = request.open_on_host();
    request.finish(state, found?)
}

/// One `CreateFile` in three steps: [`Self::new`] takes what it needs from the
/// state, [`Self::open_on_host`] does everything that touches the disk and needs
/// no state, and [`Self::finish`] makes the handle.
pub(crate) struct OpenRequest {
    full_path: String,
    disposition: u64,
    must_write: bool,
    /// `FILE_LIST_DIRECTORY`, which a directory opened for its change
    /// notifications is asked for. For a file it is `FILE_READ_DATA`.
    list_directory: bool,
    /// `FILE_FLAG_BACKUP_SEMANTICS`, the way Win32 opens a directory at all.
    backup_semantics: bool,
    /// The path means something without a host file: the main module or a
    /// virtual file.
    in_memory: bool,
    null_device: bool,
    /// A host file bound to exactly this path.
    mount: Option<PathBuf>,
    volumes: crate::vfs::VolumeConfig,
}

/// What [`OpenRequest::open_on_host`] found.
pub(crate) enum OnHost {
    File {
        file: std::fs::File,
        host: PathBuf,
        existed: bool,
    },
    Directory {
        host: PathBuf,
    },
    /// Nothing, and nothing was created: the path is on no volume, or
    /// [`OpenRequest::in_memory`].
    Nowhere,
}

impl OpenRequest {
    pub(crate) fn new(
        state: &mut WinApiState,
        guest_path: &str,
        desired_access: u64,
        disposition: u64,
        flags_and_attributes: u32,
    ) -> std::result::Result<Self, u32> {
        if guest_path.is_empty() {
            return Err(ERROR_PATH_NOT_FOUND);
        }
        // Keep volumes.bottle_root in sync with legacy field.
        state.file_io.sync_volumes();
        let null_device = is_null_device(guest_path);
        let full_path = if null_device {
            guest_path.to_owned()
        } else {
            resolve_full_windows_path(&state.file_io.cwd_utf8(), guest_path)
        };

        // Windows maps every loaded image as a section whose file the loader holds
        // open with `FILE_SHARE_READ` only, so a write-access open of the running
        // image fails with `ERROR_SHARING_VIOLATION`. WIE loads images into guest
        // memory instead of mapping them, so nothing else stops a truncating open
        // (CREATE_ALWAYS / TRUNCATE_EXISTING) from landing on the real host file —
        // which zeroes a running binary on disk while the guest keeps reading it
        // from memory and never notices.
        let must_write = wants_write_access(desired_access);
        if (must_write || matches!(disposition, CREATE_ALWAYS | TRUNCATE_EXISTING))
            && !null_device
            && is_loaded_image_path(state, &full_path)
        {
            return Err(ERROR_SHARING_VIOLATION);
        }
        let mount = state
            .file_io
            .host_file_mounts
            .iter()
            .find(|mount| paths_match_guest(&full_path, &mount.guest_path))
            .map(|mount| mount.host_path.clone());
        let in_memory = is_main_module_path(state, &full_path)
            || state
                .file_io
                .virtual_files
                .iter()
                .any(|entry| paths_match_guest(&full_path, &entry.guest_path));
        Ok(Self {
            disposition,
            must_write,
            list_directory: desired_access & FILE_LIST_DIRECTORY != 0,
            backup_semantics: flags_and_attributes & FILE_FLAG_BACKUP_SEMANTICS != 0,
            in_memory,
            null_device,
            mount,
            volumes: state.file_io.volumes.clone(),
            full_path,
        })
    }

    /// Find the path on the host and open it, or create it when the request says
    /// so.
    pub(crate) fn open_on_host(&self) -> std::result::Result<OnHost, u32> {
        if self.null_device {
            return Ok(OnHost::Nowhere);
        }
        let Some(host) = self.mount.clone().or_else(|| {
            crate::vfs::guest_path_to_host(&self.volumes, &self.full_path).map(|map| map.host)
        }) else {
            return Ok(OnHost::Nowhere);
        };
        let found = std::fs::metadata(&host).ok();
        if found.as_ref().is_some_and(std::fs::Metadata::is_dir)
            && (self.list_directory
                || (self.backup_semantics
                    && matches!(self.disposition, OPEN_EXISTING | OPEN_ALWAYS)))
        {
            return Ok(OnHost::Directory { host });
        }
        let existed = found.is_some_and(|found| found.is_file());
        if !existed && self.in_memory {
            return Ok(OnHost::Nowhere);
        }
        self.check_disposition(existed)?;
        let file = if existed {
            let refused = |error: std::io::Error| match error.kind() {
                std::io::ErrorKind::NotFound => ERROR_FILE_NOT_FOUND,
                _ => ERROR_ACCESS_DENIED,
            };
            let truncate = self.truncates();
            let file =
                crate::vfs::open_host_file(&host, self.must_write || truncate).map_err(refused)?;
            if truncate {
                crate::vfs::set_file_len(&file, 0).map_err(refused)?;
            }
            file
        } else {
            if let Some(parent) = host.parent() {
                std::fs::create_dir_all(parent).map_err(|_| ERROR_PATH_NOT_FOUND)?;
            }
            crate::vfs::create_open_host_file(&host).map_err(|_| ERROR_PATH_NOT_FOUND)?
        };
        Ok(OnHost::File {
            file,
            host,
            existed,
        })
    }

    /// Whether the disposition allows the open, given that the file is there.
    fn check_disposition(&self, existed: bool) -> std::result::Result<(), u32> {
        match self.disposition {
            CREATE_NEW if existed => Err(ERROR_FILE_EXISTS),
            OPEN_EXISTING | TRUNCATE_EXISTING if !existed => Err(ERROR_FILE_NOT_FOUND),
            CREATE_NEW | CREATE_ALWAYS | OPEN_EXISTING | OPEN_ALWAYS | TRUNCATE_EXISTING => Ok(()),
            // Unknown disposition — fail closed.
            _ => Err(ERROR_INVALID_PARAMETER),
        }
    }

    fn truncates(&self) -> bool {
        matches!(self.disposition, CREATE_ALWAYS | TRUNCATE_EXISTING)
    }

    /// Make the handle for what [`Self::open_on_host`] found.
    pub(crate) fn finish(
        self,
        state: &mut WinApiState,
        found: OnHost,
    ) -> std::result::Result<OpenFileOutcome, u32> {
        if self.null_device {
            // The bit bucket always exists and holds nothing, so every disposition
            // but CREATE_NEW opens it — CREATE_NEW is the one that reports the
            // existing "file". The handle carries `null_device`, which is what
            // discards its writes and keeps its size at zero.
            if self.disposition == CREATE_NEW {
                return Err(ERROR_FILE_EXISTS);
            }
            return open_null_device(state, &self.full_path).map(OpenFileOutcome::Handle);
        }
        let (handle, existed) = match found {
            OnHost::File {
                file,
                host,
                existed,
            } => (
                allocate_host_file(state, &self.full_path, &host, file),
                existed,
            ),
            OnHost::Directory { host } => {
                let handle =
                    allocate_open_file(state, &self.full_path, Vec::new(), Some(host.clone()));
                if self.list_directory
                    && let Ok(handle) = handle
                {
                    state.kernel.sync.watch_handles.insert(
                        handle,
                        std::sync::Arc::new(crate::sync_obj::DirectoryWatchObject::new(
                            &self.full_path,
                            host,
                        )),
                    );
                }
                return handle
                    .map(OpenFileOutcome::Handle)
                    .map_err(|_| ERROR_FILE_NOT_FOUND);
            }
            OnHost::Nowhere => {
                self.check_disposition(self.in_memory)?;
                let bytes = if self.truncates() || !self.in_memory {
                    ensure_virtual_file(state, &self.full_path);
                    Vec::new()
                } else {
                    resolve_guest_file_bytes(state, &self.full_path)
                        .map_err(|_| ERROR_FILE_NOT_FOUND)?
                };
                (
                    allocate_open_file(state, &self.full_path, bytes, None),
                    self.in_memory,
                )
            }
        };
        let handle = handle.map_err(|_| ERROR_FILE_NOT_FOUND)?;
        if existed && self.truncates() {
            // The truncation empties the file for every handle on it.
            super::coherence::mirror_to_siblings(state, handle, None);
        }
        Ok(match (self.disposition, existed) {
            (CREATE_ALWAYS | OPEN_ALWAYS, true) => OpenFileOutcome::HandleExists(handle),
            (CREATE_NEW | CREATE_ALWAYS | OPEN_ALWAYS, _) => OpenFileOutcome::HandleCreated(handle),
            _ => OpenFileOutcome::Handle(handle),
        })
    }
}

/// Whether `desired_access` asks for write access to the file's data. Both the
/// generic rights and their file-specific aliases count; `0` (WIE's own
/// internal opens) and read/execute-only masks do not.
fn wants_write_access(desired_access: u64) -> bool {
    desired_access & (WRITE_ANYWHERE | FILE_APPEND_DATA) != 0
}

/// Whether `desired_access` grants appending and nothing more, so that writes
/// ignore the file pointer.
pub(super) fn is_append_only(desired_access: u64) -> bool {
    desired_access & (WRITE_ANYWHERE | FILE_APPEND_DATA) == FILE_APPEND_DATA
}

/// The access rights that let a handle write at any offset: `GENERIC_ALL`,
/// `GENERIC_WRITE` and `FILE_WRITE_DATA`.
const WRITE_ANYWHERE: u64 = 0x1000_0000 | 0x4000_0000 | 0x2;
const FILE_APPEND_DATA: u64 = 0x4;
const FILE_LIST_DIRECTORY: u64 = 0x1;
/// Every right a file handle can carry.
pub(crate) const FILE_ALL_ACCESS: u32 = 0x001F_01FF;

/// The rights a handle opened with `desired_access` carries: generic rights
/// become the file rights they stand for, and `CreateFile` always adds
/// `SYNCHRONIZE | FILE_READ_ATTRIBUTES`.
pub(crate) fn granted_file_access(desired_access: u32) -> u32 {
    const GENERIC: [(u32, u32); 4] = [
        (0x8000_0000, 0x0012_0089),     // GENERIC_READ → FILE_GENERIC_READ
        (0x4000_0000, 0x0012_0116),     // GENERIC_WRITE → FILE_GENERIC_WRITE
        (0x2000_0000, 0x0012_00A0),     // GENERIC_EXECUTE → FILE_GENERIC_EXECUTE
        (0x1000_0000, FILE_ALL_ACCESS), // GENERIC_ALL
    ];
    let specific = (desired_access & FILE_ALL_ACCESS) | 0x0010_0080;
    GENERIC
        .iter()
        .filter(|(generic, _)| desired_access & generic != 0)
        .fold(specific, |granted, (_, rights)| granted | rights)
}

/// Open the `NUL` device: a real handle over nothing.
fn open_null_device(state: &mut WinApiState, guest_path: &str) -> std::result::Result<u64, u32> {
    let handle = allocate_open_file(state, guest_path, Vec::new(), None)
        .map_err(|_| ERROR_FILE_NOT_FOUND)?;
    if let Some(open_file) = find_open_file_mut(state, handle) {
        open_file.null_device = true;
    }
    Ok(handle)
}
pub(crate) fn ensure_virtual_file(state: &mut WinApiState, guest_path: &str) {
    if state
        .file_io
        .virtual_files
        .iter()
        .any(|entry| paths_match_guest(guest_path, &entry.guest_path))
    {
        return;
    }

    state.file_io.virtual_files.push(crate::VirtualGuestFile {
        guest_path: guest_path.to_owned(),
        bytes: Vec::new(),
    });
}
pub(crate) fn resolve_guest_file_bytes(state: &WinApiState, guest_path: &str) -> Result<Vec<u8>> {
    let resolved = resolve_guest_file_bytes_inner(state, guest_path);
    // One log line per successful resolution (the caller's guest_path already
    // shows which file): the byte count pins whether the read succeeded and
    // how much the guest is about to see.
    if let Ok(bytes) = &resolved {
        tracing::info!(guest_path, bytes = bytes.len(), "resolved guest file bytes");
    }
    resolved
}

/// The resolution itself — split out so the success log lives at ONE tail
/// point instead of at every return site.
fn resolve_guest_file_bytes_inner(state: &WinApiState, guest_path: &str) -> Result<Vec<u8>> {
    if is_main_module_path(state, guest_path) {
        return Ok(state.file_io.executable_file_bytes.to_vec());
    }

    // A handle already open on a virtual file holds its current bytes, which
    // reach the file only when it closes.
    if let Some(open) = state.file_io.open_files.values().find(|file| {
        file.host_path.is_none() && !file.null_device && paths_match_guest(&file.path, guest_path)
    }) {
        return Ok(open.bytes.clone());
    }

    if let Some(mount) = state
        .file_io
        .host_file_mounts
        .iter()
        .find(|mount| paths_match_guest(guest_path, &mount.guest_path))
    {
        return std::fs::read(&mount.host_path).with_context(|| {
            format!(
                "failed to read mounted host file {} for guest path {guest_path}",
                mount.host_path.display()
            )
        });
    }

    if let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, guest_path)
        && map.host.is_file()
    {
        return std::fs::read(&map.host).with_context(|| {
            format!(
                "failed to read volume file {} for guest path {guest_path}",
                map.host.display()
            )
        });
    }

    if let Some(virtual_file) = state
        .file_io
        .virtual_files
        .iter()
        .find(|entry| paths_match_guest(guest_path, &entry.guest_path))
    {
        return Ok(virtual_file.bytes.clone());
    }

    // Allow opening by host absolute path when the guest happens to pass it
    // (useful for ad-hoc testing).
    let as_path = Path::new(guest_path);
    if as_path.is_absolute() && as_path.is_file() {
        return std::fs::read(as_path)
            .with_context(|| format!("failed to read host path {guest_path}"));
    }

    anyhow::bail!("guest file not found: {guest_path}")
}
/// A handle on an open host file.
pub(crate) fn allocate_host_file(
    state: &mut WinApiState,
    path: &str,
    host: &Path,
    file: std::fs::File,
) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let handle = allocate_open_file(state, path, Vec::new(), None)?;
    if let Some(open_file) = find_open_file_mut(state, handle) {
        open_file.host_path = Some(std::sync::Arc::from(host));
        open_file.host_id = file.metadata().ok().map(|meta| (meta.dev(), meta.ino()));
        open_file.file = Some(std::sync::Arc::new(file));
    }
    Ok(handle)
}
/// A handle on something with no open host file: `bytes` of a virtual file, or
/// the directory at `host_path`.
pub(crate) fn allocate_open_file(
    state: &mut WinApiState,
    path: &str,
    bytes: Vec<u8>,
    host_path: Option<PathBuf>,
) -> Result<u64> {
    let handle = state.file_io.next_file_handle.as_u64();

    state.file_io.next_file_handle = crate::FileHandle::from(
        state
            .file_io
            .next_file_handle
            .as_u64()
            .checked_add(1)
            .context("guest file handle allocator overflow")?,
    );
    let host_id = host_path.as_deref().and_then(super::coherence::host_id_of);

    state.file_io.open_files.insert(
        handle,
        OpenGuestFile {
            handle,
            path: std::sync::Arc::from(path),
            file: None,
            bytes,
            cursor: 0,
            host_path: host_path.map(|p| std::sync::Arc::from(p.as_path())),
            guest_slot_index: None,
            delete_on_close: false,
            granted_access: FILE_ALL_ACCESS,
            null_device: false,
            append_only: false,
            host_id,
        },
    );

    // Keep legacy single-handle fields in sync when opening the main executable.
    if is_main_module_path(state, path) {
        state.file_io.executable_file_cursor = 0;
    }

    Ok(handle)
}
pub fn mount_host_file(
    state: &mut WinApiState,
    guest_path: &str,
    host_path: impl AsRef<Path>,
) -> Result<()> {
    let host_path = host_path.as_ref();

    if !host_path.is_file() {
        anyhow::bail!(
            "host file does not exist or is not a regular file: {}",
            host_path.display()
        );
    }

    // Replace existing mount for the same guest path.
    state
        .file_io
        .host_file_mounts
        .retain(|mount| !paths_match_guest(guest_path, &mount.guest_path));

    state.file_io.host_file_mounts.push(crate::HostFileMount {
        guest_path: guest_path.to_owned(),
        host_path: host_path.to_path_buf(),
    });

    Ok(())
}
pub(crate) fn guest_path_exists(state: &WinApiState, path: &str) -> bool {
    if is_main_module_path(state, path) {
        return true;
    }
    if state
        .file_io
        .host_file_mounts
        .iter()
        .any(|mount| paths_match_guest(path, &mount.guest_path))
    {
        return true;
    }
    if state
        .file_io
        .virtual_files
        .iter()
        .any(|entry| paths_match_guest(path, &entry.guest_path))
    {
        return true;
    }
    if let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, path) {
        return map.host.is_file();
    }
    false
}
pub(crate) fn guest_dir_exists(state: &WinApiState, path: &str) -> bool {
    let attrs = file_attributes_for_path(state, path);
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
}
/// Result of a successful `CreateFile` open (handle + existence semantics for last-error).
pub(crate) enum OpenFileOutcome {
    /// Opened or created; last-error should be 0.
    Handle(u64),
    /// Opened a file that already existed (OPEN_ALWAYS / CREATE_ALWAYS overwrite).
    HandleExists(u64),
    /// Created a new file (OPEN_ALWAYS / CREATE_NEW / CREATE_ALWAYS on new path).
    HandleCreated(u64),
}
/// Copies the open handle's buffer into `virtual_files` for the same path.
///
/// **Host-backed files are never mirrored.** Bottle volume paths
/// (WIE_ROOT / drive-D) used to land here on every CloseHandle because they are
/// not `host_file_mounts` entries — so opening+closing every source file during
/// a 7za scan permanently retained full contents in `virtual_files` (session-long
/// RAM growth proportional to scanned data).
pub(crate) fn sync_open_bytes_to_virtual(state: &mut WinApiState, path: &str, handle: u64) {
    let Some(open_file) = find_open_file(state, handle) else {
        return;
    };
    // Host path ⇒ content lives on disk; never retain a second copy.
    if open_file.host_path.is_some() {
        return;
    }
    if is_main_module_path(state, path) {
        return;
    }
    // Volume-mapped paths without an open host_path still must not accumulate.
    if crate::vfs::guest_path_to_host(&state.file_io.volumes, path).is_some() {
        return;
    }
    if state
        .file_io
        .host_file_mounts
        .iter()
        .any(|mount| paths_match_guest(path, &mount.guest_path))
    {
        return;
    }

    let bytes = open_file.bytes.clone();

    if let Some(virtual_file) = state
        .file_io
        .virtual_files
        .iter_mut()
        .find(|entry| paths_match_guest(path, &entry.guest_path))
    {
        virtual_file.bytes = bytes;
        return;
    }

    // Pure in-session virtual files only (no bottle/mount/volume backing).
    state.file_io.virtual_files.push(crate::VirtualGuestFile {
        guest_path: path.to_owned(),
        bytes,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    const BUFFER_VA: u64 = 0x3000;
    const WRITTEN_VA: u64 = 0x4000;

    #[test]
    fn nul_device_opens_and_discards_writes() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        let handle = match open_or_create_guest_path(&mut state, "nul", 0xC000_0000, OPEN_EXISTING)
        {
            Ok(OpenFileOutcome::Handle(handle)) => handle,
            Err(code) => panic!("expected the NUL device to open, got win32 error {code}"),
            Ok(_) => panic!("expected the NUL device to open with a plain handle"),
        };
        assert!(find_open_file(&state, handle).is_some_and(|file| file.null_device));

        // The device swallows the write and still reports it as written.
        engine
            .mem_write(BUFFER_VA, b"discarded")
            .expect("write source");
        engine.write_rcx(handle).ok();
        engine.write_rdx(BUFFER_VA).ok();
        engine.write_r8(9).ok();
        engine.write_r9(WRITTEN_VA).ok();
        let written = crate::kernel32::file_io::handle_write_file(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WriteFile");
        assert_eq!(written.return_value, 1);
        let mut count = [0_u8; 4];
        engine.mem_read(WRITTEN_VA, &mut count).expect("read count");
        assert_eq!(u32::from_le_bytes(count), 9);
        let file = find_open_file(&state, handle).expect("open file");
        assert!(
            file.bytes.is_empty(),
            "the device must not accumulate the write"
        );
        assert_eq!(file.size(), 0);
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn nul_device_always_exists_unless_create_new_is_asked() {
        let mut state = test_state_with_bump_heap();
        assert_eq!(
            open_or_create_guest_path(&mut state, r"C:\Temp\NUL", 0, CREATE_NEW).err(),
            Some(ERROR_FILE_EXISTS),
            "the device is not recreated"
        );
        for disposition in [OPEN_ALWAYS, CREATE_ALWAYS, TRUNCATE_EXISTING] {
            assert!(
                open_or_create_guest_path(&mut state, "nul", 0, disposition).is_ok(),
                "disposition {disposition} must open the device"
            );
        }
    }

    #[test]
    fn null_device_writes_report_the_device_type_and_discard_bytes() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let Ok(OpenFileOutcome::Handle(handle)) =
            open_or_create_guest_path(&mut state, "nul", 0, OPEN_EXISTING)
        else {
            panic!("NUL device must open");
        };
        engine.write_rcx(handle).ok();
        let kind = crate::kernel32::file_io::handle_get_file_type(&mut crate::HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetFileType");
        assert_eq!(
            kind.return_value,
            super::super::FILE_TYPE_CHAR,
            "NUL is a character device"
        );
    }
}
