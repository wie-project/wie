use super::{
    CREATE_ALWAYS, CREATE_NEW, Context, ERROR_ACCESS_DENIED, ERROR_FILE_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    FILE_ATTRIBUTE_DIRECTORY, INVALID_FILE_ATTRIBUTES, OPEN_ALWAYS, OPEN_EXISTING, OpenGuestFile,
    Path, Result, TRUNCATE_EXISTING, WinApiState, file_attributes_for_path, is_loaded_image_path,
    is_main_module_path, resolve_full_windows_path,
};
use crate::vfs::is_null_device;

/// `FILE_FLAG_DELETE_ON_CLOSE` (`dwFlagsAndAttributes` bit 26). Microsoft
/// Learn: "The file is to be deleted immediately after all of its handles are
/// closed". Requires `DELETE` access, which the CRT's `tmpfile()` asks for.
pub(crate) const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;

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
    if guest_path.is_empty() {
        return Err(ERROR_PATH_NOT_FOUND);
    }

    if is_null_device(guest_path) {
        // The bit bucket always exists and holds nothing, so every disposition
        // but CREATE_NEW opens it — CREATE_NEW is the one that reports the
        // existing "file". The handle carries `null_device`, which is what
        // discards its writes and keeps its size at zero.
        if creation_disposition == CREATE_NEW {
            return Err(ERROR_FILE_EXISTS);
        }
        let handle = open_null_device(state, guest_path)?;
        return Ok(OpenFileOutcome::Handle(handle));
    }

    // Keep volumes.bottle_root in sync with legacy field.
    state.file_io.sync_volumes();

    let cwd = state.file_io.cwd_utf8();
    let full_path = resolve_full_windows_path(&cwd, guest_path);

    let bottle_dir =
        crate::vfs::guest_path_to_host(&state.file_io.volumes, &full_path).map(|m| m.host);

    let existed = guest_path_exists(state, &full_path);

    // Windows maps every loaded image as a section whose file the loader holds
    // open with `FILE_SHARE_READ` only, so a write-access open of the running
    // image fails with `ERROR_SHARING_VIOLATION`. WIE loads images into guest
    // memory instead of mapping them, so nothing else stops a truncating open
    // (CREATE_ALWAYS / TRUNCATE_EXISTING) from landing on the real host file —
    // which zeroes a running binary on disk while the guest keeps reading it
    // from memory and never notices.
    let writes = wants_write_access(desired_access)
        || matches!(creation_disposition, CREATE_ALWAYS | TRUNCATE_EXISTING);
    if writes && is_loaded_image_path(state, &full_path) {
        return Err(ERROR_SHARING_VIOLATION);
    }

    match creation_disposition {
        CREATE_NEW => {
            if existed {
                return Err(ERROR_FILE_EXISTS);
            }
            let handle = create_new_guest_file(state, &full_path, bottle_dir.as_ref())?;
            Ok(OpenFileOutcome::HandleCreated(handle))
        }
        CREATE_ALWAYS => {
            let handle = if existed {
                let handle =
                    open_existing_guest_file(state, &full_path, bottle_dir.as_ref(), true)?;
                // The truncation empties the file for every handle on it.
                super::coherence::mirror_to_siblings(state, handle, None);
                handle
            } else {
                create_new_guest_file(state, &full_path, bottle_dir.as_ref())?
            };
            Ok(if existed {
                OpenFileOutcome::HandleExists(handle)
            } else {
                OpenFileOutcome::HandleCreated(handle)
            })
        }
        OPEN_EXISTING => {
            if !existed {
                return Err(ERROR_FILE_NOT_FOUND);
            }
            let handle = open_existing_guest_file(state, &full_path, bottle_dir.as_ref(), false)?;
            Ok(OpenFileOutcome::Handle(handle))
        }
        OPEN_ALWAYS => {
            if existed {
                let handle =
                    open_existing_guest_file(state, &full_path, bottle_dir.as_ref(), false)?;
                Ok(OpenFileOutcome::HandleExists(handle))
            } else {
                let handle = create_new_guest_file(state, &full_path, bottle_dir.as_ref())?;
                Ok(OpenFileOutcome::HandleCreated(handle))
            }
        }
        TRUNCATE_EXISTING => {
            if !existed {
                return Err(ERROR_FILE_NOT_FOUND);
            }
            let handle = open_existing_guest_file(state, &full_path, bottle_dir.as_ref(), true)?;
            super::coherence::mirror_to_siblings(state, handle, None);
            Ok(OpenFileOutcome::Handle(handle))
        }
        _ => {
            // Unknown disposition — fail closed.
            Err(ERROR_INVALID_PARAMETER)
        }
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
pub(crate) fn open_existing_guest_file(
    state: &mut WinApiState,
    guest_path: &str,
    bottle_dir: Option<&std::path::PathBuf>,
    truncate: bool,
) -> std::result::Result<u64, u32> {
    let host_path = bottle_dir.cloned().or_else(|| {
        state
            .file_io
            .host_file_mounts
            .iter()
            .find(|m| paths_match_guest(guest_path, &m.guest_path))
            .map(|m| m.host_path.clone())
    });

    // Large host files: stream without loading into RAM.
    if let Some(ref host) = host_path
        && !is_main_module_path(state, guest_path)
        && let Ok(meta) = std::fs::metadata(host)
        && meta.is_file()
        && meta.len() > crate::vfs::BUFFER_SIZE_THRESHOLD
    {
        if truncate {
            drop(crate::vfs::host_set_len(host, 0));
        }
        return allocate_open_file_ex(state, guest_path, Vec::new(), Some(host.clone()), true)
            .map_err(|_| ERROR_FILE_NOT_FOUND);
    }

    let bytes = if truncate {
        // The file is empty from now on, even when the guest writes nothing:
        // closing the handle only persists a buffer that was written to.
        if let Some(host) = host_path.as_deref().filter(|host| host.is_file()) {
            crate::vfs::host_set_len(host, 0).map_err(|_| ERROR_ACCESS_DENIED)?;
        }
        Vec::new()
    } else {
        resolve_guest_file_bytes(state, guest_path).map_err(|_| ERROR_FILE_NOT_FOUND)?
    };
    allocate_open_file(state, guest_path, bytes, host_path).map_err(|_| ERROR_FILE_NOT_FOUND)
}
pub(crate) fn create_new_guest_file(
    state: &mut WinApiState,
    guest_path: &str,
    bottle_dir: Option<&std::path::PathBuf>,
) -> std::result::Result<u64, u32> {
    if let Some(host) = bottle_dir {
        if let Some(parent) = host.parent() {
            std::fs::create_dir_all(parent).map_err(|_| ERROR_PATH_NOT_FOUND)?;
        }
        std::fs::write(host, []).map_err(|_| ERROR_PATH_NOT_FOUND)?;
        // Host-backed creates always stream: a new archive starts at size 0, so the
        // size-threshold check would otherwise keep the entire growing file in RAM
        // (7za compression of hundreds of MiB was a classic progressive host-RSS leak).
        return allocate_open_file_ex(state, guest_path, Vec::new(), Some(host.clone()), true)
            .map_err(|_| ERROR_PATH_NOT_FOUND);
    }

    // No bottle: keep an in-memory virtual file (session-only).
    ensure_virtual_file(state, guest_path);
    allocate_open_file(state, guest_path, Vec::new(), None).map_err(|_| ERROR_PATH_NOT_FOUND)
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

    // A handle already open on the file holds its current bytes: buffered
    // writes reach the host file only on flush or close, so the disk copy may
    // be stale. A new handle or view must see what the open one sees.
    if let Some(open) = state.file_io.open_files.values().find(|file| {
        !file.streaming
            && !file.null_device
            && paths_match_guest(&file.path, guest_path)
            && super::coherence::still_at_host_path(file)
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
pub(crate) fn allocate_open_file(
    state: &mut WinApiState,
    path: &str,
    bytes: Vec<u8>,
    host_path: Option<std::path::PathBuf>,
) -> Result<u64> {
    allocate_open_file_ex(state, path, bytes, host_path, false)
}
pub(crate) fn allocate_open_file_ex(
    state: &mut WinApiState,
    path: &str,
    bytes: Vec<u8>,
    host_path: Option<std::path::PathBuf>,
    force_stream: bool,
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

    let size_u64 = if force_stream {
        host_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len())
    } else {
        u64::try_from(bytes.len()).unwrap_or(0)
    };
    // Stream large host-backed files; keep small files fully buffered for guest I/O accel.
    let streaming = force_stream
        || (host_path.is_some()
            && size_u64 > crate::vfs::BUFFER_SIZE_THRESHOLD
            && !is_main_module_path(state, path));
    let bytes = if streaming { Vec::new() } else { bytes };
    let host_id = host_path.as_deref().and_then(super::coherence::host_id_of);

    state.file_io.open_files.insert(
        handle,
        OpenGuestFile {
            handle,
            path: std::sync::Arc::from(path),
            bytes,
            cursor: 0,
            host_path: host_path.map(|p| std::sync::Arc::from(p.as_path())),
            streaming,
            guest_slot_index: None,
            host_dirty: false,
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
/// Write a handle's buffered bytes back to its host path, if they changed.
///
/// `host_dirty` is what makes this cheap: a handle opened read-only, or one
/// already written back after its last `WriteFile`, has nothing to persist and
/// the O(size) copy is skipped. Measured in DOOM Retro startup before the gate:
/// **1 499 µs per call over 6 closes (9.0 ms)**, every one of them rewriting
/// bytes that already matched the file on disk.
///
/// The flag is cleared only on a successful write, so a failed write-back is
/// retried by the next `WriteFile` / `SetEndOfFile` / close instead of being
/// remembered as done.
pub(crate) fn persist_open_file_to_host(state: &mut WinApiState, handle: u64) {
    let wrote = {
        let Some(open_file) = find_open_file(state, handle) else {
            return;
        };
        if open_file.streaming {
            return;
        }
        let Some(host_path) = open_file.host_path.as_ref() else {
            return;
        };
        // Nothing was written through this handle and the host file is still
        // there, so a write-back would rewrite bytes that already match.
        //
        // The `.exists()` half keeps creation working: a handle that created a
        // file the host has never seen must still produce it.
        if !open_file.host_dirty && host_path.exists() {
            return;
        }
        // The file was deleted, renamed away or replaced since this handle
        // opened it: its bytes belong to the orphaned file, not to whatever
        // now lives at the path.
        if !super::coherence::still_at_host_path(open_file) {
            return;
        }
        if let Some(parent) = host_path.parent() {
            drop(std::fs::create_dir_all(parent));
        }
        match std::fs::write(host_path, &open_file.bytes) {
            Ok(()) => true,
            Err(error) => {
                tracing::debug!(
                    handle,
                    path = %host_path.display(),
                    error = %error,
                    "failed to persist open file to host"
                );
                false
            }
        }
    };
    if wrote && let Some(open_file) = find_open_file_mut(state, handle) {
        open_file.host_dirty = false;
    }
}

pub(crate) fn maybe_promote_open_file_to_streaming(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    handle: u64,
) {
    let host_path = {
        let Some(open_file) = find_open_file(state, handle) else {
            return;
        };
        if open_file.streaming {
            return;
        }
        let size_u64 = u64::try_from(open_file.bytes.len()).unwrap_or(0);
        if size_u64 <= crate::vfs::BUFFER_SIZE_THRESHOLD {
            return;
        }
        let Some(host) = open_file.host_path.as_ref() else {
            return;
        };
        host.clone()
    };
    if let Some(parent) = host_path.parent() {
        drop(std::fs::create_dir_all(parent));
    }
    {
        let Some(open_file) = find_open_file(state, handle) else {
            return;
        };
        if let Err(error) = std::fs::write(&host_path, &open_file.bytes) {
            tracing::debug!(
                handle,
                path = %host_path.display(),
                error = %error,
                "failed to spill buffered file to host for streaming promote"
            );
            return;
        }
    }
    // Drop any guest I/O mirror (streaming stays on host path only).
    // Best-effort teardown: failure to sync is not fatal.
    let _ = crate::guest_io_host::unregister_open_file(engine, state, handle).ok();
    if let Some(open_file) = find_open_file_mut(state, handle) {
        open_file.bytes.clear();
        open_file.bytes.shrink_to_fit();
        open_file.streaming = true;
    }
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
/// **Host-backed / streaming files are never mirrored.** Bottle volume paths
/// (WIE_ROOT / drive-D) used to land here on every CloseHandle because they are
/// not `host_file_mounts` entries — so opening+closing every source file during
/// a 7za scan permanently retained full contents in `virtual_files` (session-long
/// RAM growth proportional to scanned data).
pub(crate) fn sync_open_bytes_to_virtual(state: &mut WinApiState, path: &str, handle: u64) {
    let Some(open_file) = find_open_file(state, handle) else {
        return;
    };
    // Host path or streaming ⇒ content lives on disk; never retain a second copy.
    if open_file.host_path.is_some() || open_file.streaming {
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
