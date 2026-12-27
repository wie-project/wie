use super::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DIR_NOT_EMPTY, ERROR_FILE_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HandlerContext, Result, WinApiHandlerResult,
    WinApiState, guest_dir_exists, guest_path_exists, paths_match_guest, read_ansi_string_from_cpu,
    read_wide_string_from_cpu, resolve_full_windows_path, resolve_guest_file_bytes,
};

/// Cap for a guest path-argument read (bytes for the A path, UTF-16 units for
/// the W path) — the Win32 max long-path window.
const PATH_ARG_MAX: usize = 32_768;

/// Shared body of `CreateDirectoryA` / `CreateDirectoryW`.
fn create_directory(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let path_va = ctx.engine.read_rcx()?;
    let path = if wide {
        read_wide_string_from_cpu(ctx.engine, path_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(ctx.engine, path_va, PATH_ARG_MAX)?
    };
    let return_value = finish_create_directory(&mut *ctx.state, &path);
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!CreateDirectoryW`.
pub fn handle_create_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_directory(ctx, true)
}
/// Handles `KERNEL32.dll!CreateDirectoryA`.
pub fn handle_create_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_directory(ctx, false)
}
/// Shared body of `DeleteFileA` / `DeleteFileW`.
fn delete_file(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let path_va = ctx.engine.read_rcx()?;
    let path = if wide {
        read_wide_string_from_cpu(ctx.engine, path_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(ctx.engine, path_va, PATH_ARG_MAX)?
    };
    let return_value = finish_delete_file(&mut *ctx.state, &path);
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!DeleteFileW`.
pub fn handle_delete_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    delete_file(ctx, true)
}
/// Handles `KERNEL32.dll!DeleteFileA`.
pub fn handle_delete_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    delete_file(ctx, false)
}
/// Shared body of `RemoveDirectoryA` / `RemoveDirectoryW`.
fn remove_directory(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let path_va = ctx.engine.read_rcx()?;
    let path = if wide {
        read_wide_string_from_cpu(ctx.engine, path_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(ctx.engine, path_va, PATH_ARG_MAX)?
    };
    let return_value = finish_remove_directory(&mut *ctx.state, &path);
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!RemoveDirectoryW`.
pub fn handle_remove_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    remove_directory(ctx, true)
}
/// Handles `KERNEL32.dll!RemoveDirectoryA`.
pub fn handle_remove_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    remove_directory(ctx, false)
}
/// Shared body of the `MoveFile*` family (two path arguments).
fn move_file(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let from_va = ctx.engine.read_rcx()?;
    let to_va = ctx.engine.read_rdx()?;
    let from = if wide {
        read_wide_string_from_cpu(ctx.engine, from_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(ctx.engine, from_va, PATH_ARG_MAX)?
    };
    let to = if wide {
        read_wide_string_from_cpu(ctx.engine, to_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(ctx.engine, to_va, PATH_ARG_MAX)?
    };
    let return_value = finish_move_file(&mut *ctx.state, &from, &to);
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!MoveFileW`.
pub fn handle_move_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    move_file(ctx, true)
}
/// Handles `KERNEL32.dll!MoveFileA`.
pub fn handle_move_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    move_file(ctx, false)
}
pub(crate) fn finish_create_directory(state: &mut WinApiState, path: &str) -> u64 {
    if path.is_empty() {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    }
    state.file_io.sync_volumes();
    let cwd = state.file_io.cwd_utf8();
    let full = resolve_full_windows_path(&cwd, path);
    if guest_dir_exists(state, &full) {
        state.process.last_error = ERROR_ALREADY_EXISTS;
        return 0;
    }
    let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full) else {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    };
    if crate::vfs::mkdir_host(&map.host).is_ok() {
        state.process.last_error = 0;
        1
    } else {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        0
    }
}

pub(crate) fn finish_delete_file(state: &mut WinApiState, path: &str) -> u64 {
    if path.is_empty() {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    }
    state.file_io.sync_volumes();
    let cwd = state.file_io.cwd_utf8();
    let full = resolve_full_windows_path(&cwd, path);
    state
        .file_io
        .virtual_files
        .retain(|v| !paths_match_guest(&full, &v.guest_path));
    if let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full) {
        if crate::vfs::remove_file_host(&map.host).is_ok() {
            state.process.last_error = 0;
            return 1;
        }
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return 0;
    }
    state.process.last_error = ERROR_FILE_NOT_FOUND;
    0
}

pub(crate) fn finish_remove_directory(state: &mut WinApiState, path: &str) -> u64 {
    if path.is_empty() {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    }
    state.file_io.sync_volumes();
    let cwd = state.file_io.cwd_utf8();
    let full = resolve_full_windows_path(&cwd, path);
    let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full) else {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    };
    match crate::vfs::remove_dir_host(&map.host) {
        Ok(()) => {
            state.process.last_error = 0;
            1
        }
        Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
            state.process.last_error = ERROR_DIR_NOT_EMPTY;
            0
        }
        Err(_) => {
            state.process.last_error = ERROR_PATH_NOT_FOUND;
            0
        }
    }
}

pub(crate) fn finish_move_file(state: &mut WinApiState, from: &str, to: &str) -> u64 {
    if from.is_empty() || to.is_empty() {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    }
    state.file_io.sync_volumes();
    let cwd = state.file_io.cwd_utf8();
    let full_from = resolve_full_windows_path(&cwd, from);
    let full_to = resolve_full_windows_path(&cwd, to);
    let Some(src) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full_from) else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return 0;
    };
    let Some(dst) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full_to) else {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    };
    if crate::vfs::rename_host(&src.host, &dst.host).is_ok() {
        state.process.last_error = 0;
        1
    } else {
        state.process.last_error = ERROR_ACCESS_DENIED;
        0
    }
}
/// Handles `KERNEL32.dll!MoveFileExW` — `MoveFileW` semantics; the flags
/// (`MOVEFILE_REPLACE_EXISTING` etc.) are accepted and ignored — plain
/// overwrite is already the behaviour of `finish_move_file`.
pub fn handle_move_file_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    move_file(ctx, true)
}

/// Shared body of `CopyFileA` / `CopyFileW`.
fn copy_file(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let from_va = ctx.engine.read_rcx()?;
    let to_va = ctx.engine.read_rdx()?;
    let fail_if_exists = ctx.engine.read_r8()? != 0;
    let from = if wide {
        read_wide_string_from_cpu(ctx.engine, from_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(ctx.engine, from_va, PATH_ARG_MAX)?
    };
    let to = if wide {
        read_wide_string_from_cpu(ctx.engine, to_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(ctx.engine, to_va, PATH_ARG_MAX)?
    };
    let return_value = finish_copy_file(&mut *ctx.state, &from, &to, fail_if_exists);
    ctx.finish(return_value)
}

/// Handles `KERNEL32.dll!CopyFileW`.
pub fn handle_copy_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    copy_file(ctx, true)
}

/// Handles `KERNEL32.dll!CopyFileA`.
pub fn handle_copy_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    copy_file(ctx, false)
}

/// Copy `from` to `to` through the VFS.
///
/// Unlike `MoveFile`, `CopyFile` keeps the source and rewrites the destination
/// in place, so a virtual (session-only) source lands in the bottle and a
/// bottle source can land in a virtual destination. `bFailIfExists` is the
/// documented refusal to overwrite (`ERROR_FILE_EXISTS`), and it is checked
/// before the read so a doomed call does no work.
pub(crate) fn finish_copy_file(
    state: &mut WinApiState,
    from: &str,
    to: &str,
    fail_if_exists: bool,
) -> u64 {
    if from.is_empty() || to.is_empty() {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return 0;
    }
    state.file_io.sync_volumes();
    let cwd = state.file_io.cwd_utf8();
    let full_from = resolve_full_windows_path(&cwd, from);
    let full_to = resolve_full_windows_path(&cwd, to);

    if fail_if_exists && guest_path_exists(state, &full_to) {
        state.process.last_error = ERROR_FILE_EXISTS;
        return 0;
    }
    let Ok(bytes) = resolve_guest_file_bytes(state, &full_from) else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return 0;
    };

    if write_guest_file_bytes(state, full_to, bytes) {
        state.process.last_error = 0;
        1
    } else {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        0
    }
}

/// Create or overwrite the guest file at the already-resolved `full_path`.
///
/// A path on a mapped volume is written through to the host; anything else
/// becomes (or replaces) a virtual file the session keeps — the same split
/// every whole-file writer (`CopyFile`, `FtpGetFile`) needs. Returns `false`
/// only when a host write fails; the caller owns the last-error code.
pub(crate) fn write_guest_file_bytes(
    state: &mut WinApiState,
    full_path: String,
    bytes: Vec<u8>,
) -> bool {
    if let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full_path) {
        return crate::vfs::create_host_file(&map.host).is_ok()
            && crate::vfs::host_write_at(&map.host, 0, &bytes).is_ok();
    }
    // No volume mapping: the destination is a virtual file the session keeps.
    if let Some(existing) = state
        .file_io
        .virtual_files
        .iter_mut()
        .find(|entry| paths_match_guest(&full_path, &entry.guest_path))
    {
        existing.bytes = bytes;
        return true;
    }
    state.file_io.virtual_files.push(crate::VirtualGuestFile {
        guest_path: full_path,
        bytes,
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::vfs::VolumeConfig;
    use wie_cpu::{CpuEngine, IcedCpu};

    /// Guest addresses for the two path arguments.
    const FROM_VA: u64 = 0x3000;
    const TO_VA: u64 = 0x4000;

    fn temp_bottle(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("wie-copy-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle");
        root
    }

    fn write_wide(engine: &mut IcedCpu, address: u64, text: &str) {
        let mut bytes = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        engine.mem_write(address, &bytes).expect("write path");
    }

    fn write_regs(engine: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64) {
        engine.write_rcx(rcx).ok();
        engine.write_rdx(rdx).ok();
        engine.write_r8(r8).ok();
    }

    #[test]
    fn copy_file_w_copies_within_the_bottle() {
        let root = temp_bottle("within");
        std::fs::write(root.join("drive_c").join("src.dat"), b"copied bytes").expect("seed source");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // `finish_copy_file` calls `sync_volumes`, which copies `bottle_root`
        // over `volumes` — so both have to name the test bottle.
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        write_wide(&mut engine, FROM_VA, r"C:\src.dat");
        write_wide(&mut engine, TO_VA, r"C:\dst.dat");
        write_regs(&mut engine, FROM_VA, TO_VA, 0);

        let result = crate::kernel32::handle_copy_file_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CopyFileW");

        assert_eq!(result.return_value, 1);
        assert_eq!(
            std::fs::read(root.join("drive_c").join("dst.dat")).expect("read copy"),
            b"copied bytes".to_vec()
        );
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn copy_file_w_refuses_to_overwrite_when_asked() {
        let root = temp_bottle("no-overwrite");
        std::fs::write(root.join("drive_c").join("src.dat"), b"new").expect("seed source");
        std::fs::write(root.join("drive_c").join("dst.dat"), b"old").expect("seed target");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // `finish_copy_file` calls `sync_volumes`, which copies `bottle_root`
        // over `volumes` — so both have to name the test bottle.
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        write_wide(&mut engine, FROM_VA, r"C:\src.dat");
        write_wide(&mut engine, TO_VA, r"C:\dst.dat");
        write_regs(&mut engine, FROM_VA, TO_VA, 1);

        let result = crate::kernel32::handle_copy_file_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CopyFileW");

        assert_eq!(result.return_value, 0);
        assert_eq!(state.process.last_error, ERROR_FILE_EXISTS);
        assert_eq!(
            std::fs::read(root.join("drive_c").join("dst.dat")).expect("read target"),
            b"old".to_vec(),
            "the refused copy leaves the target untouched"
        );
    }

    #[test]
    fn copy_file_w_reports_a_missing_source() {
        let root = temp_bottle("missing");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root),
            drive_d_root: None,
        };
        write_wide(&mut engine, FROM_VA, r"C:\absent.dat");
        write_wide(&mut engine, TO_VA, r"C:\dst.dat");
        write_regs(&mut engine, FROM_VA, TO_VA, 0);

        let result = crate::kernel32::handle_copy_file_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CopyFileW");

        assert_eq!(result.return_value, 0);
        assert_eq!(state.process.last_error, ERROR_FILE_NOT_FOUND);
    }

    #[test]
    fn copy_file_a_copies_through_the_ansi_spelling() {
        let root = temp_bottle("ansi");
        std::fs::write(root.join("drive_c").join("src.dat"), b"ansi").expect("seed source");
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // `finish_copy_file` calls `sync_volumes`, which copies `bottle_root`
        // over `volumes` — so both have to name the test bottle.
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        engine
            .mem_write(FROM_VA, b"C:\\src.dat\0")
            .expect("write source path");
        engine
            .mem_write(TO_VA, b"C:\\dst.dat\0")
            .expect("write target path");
        write_regs(&mut engine, FROM_VA, TO_VA, 0);

        let result = crate::kernel32::handle_copy_file_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CopyFileA");

        assert_eq!(result.return_value, 1);
        assert_eq!(
            std::fs::read(root.join("drive_c").join("dst.dat")).expect("read copy"),
            b"ansi".to_vec()
        );
    }
}
