//! One file, many windows onto it: keeping handles and mapped views coherent.
//!
//! WIE buffers a non-streaming file per handle (`OpenGuestFile::bytes`) and
//! maps a view as a private guest copy of the file range. On Windows all of
//! them are the same pages, and a guest may rely on it: Chromium's disk cache
//! opens every block file twice (an async and a sync handle), writes blocks
//! through one, reads them back through the other, and keeps the block header
//! in a mapped view. So every mutation is mirrored here:
//!
//! - a write or resize through one handle is copied into every sibling handle
//!   of the same file ([`mirror_to_siblings`]) and into the live views that
//!   overlap it ([`refresh_views`]);
//! - a view's own changes go back to the handles, the other views and the host
//!   file on `FlushViewOfFile` / `UnmapViewOfFile` ([`write_back_view`]).
//!
//! Streaming handles read and write the host file directly, so the host file is
//! their shared copy already; they are skipped as mirror targets.

use super::open::paths_match_guest;
use crate::WinApiState;
use crate::state::FileView;
use anyhow::{Context, Result};
use std::sync::Arc;
use wie_cpu::CpuEngine;

/// Whether `file` buffers its bytes (and so can go stale).
fn is_buffered(file: &crate::OpenGuestFile) -> bool {
    !file.streaming && !file.null_device
}

/// Host identity `(dev, inode)` of the file at `path`, if it exists.
pub(crate) fn host_id_of(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

/// Whether two windows onto files are onto the *same* file. The host identity
/// decides when both have one (a recreated path is a different file); a file
/// with no host backing falls back to its guest path.
fn same_file(
    a_id: Option<(u64, u64)>,
    a_path: &str,
    b_id: Option<(u64, u64)>,
    b_path: &str,
) -> bool {
    match (a_id, b_id) {
        (Some(a), Some(b)) => a == b,
        _ => paths_match_guest(a_path, b_path),
    }
}

/// Whether `file` still is the file its host path names: false once the file
/// was deleted, renamed away or replaced. Writing such a handle's bytes back
/// to that path would resurrect or clobber a different file; on Windows they
/// belong to the orphaned file and vanish with it.
pub(crate) fn still_at_host_path(file: &crate::OpenGuestFile) -> bool {
    match (file.host_id, file.host_path.as_deref()) {
        (Some(id), Some(path)) => host_id_of(path) == Some(id),
        _ => true,
    }
}

/// Follow a file that was just renamed: every open handle and mapped view
/// whose `host_id` names the file now at `new_host_path` takes the file's new
/// guest and host paths, as Windows moves the name, not the open file.
///
/// `host_id` is the `(dev, inode)` the caller captured from the file's host
/// path *before* the rename; a same-volume rename changes no inode, and the
/// stat of the new path confirms it (a file replaced at that path carries a
/// different inode, and the handles of the replaced file are rightly left
/// orphaned). Without this, a dirty handle's later persist finds its host
/// path gone and drops its bytes instead of writing them to the new name, and
/// `FileNameInfo`-style queries report the old file name.
pub(crate) fn repoint_renamed(
    state: &mut WinApiState,
    host_id: (u64, u64),
    new_guest_path: &str,
    new_host_path: &std::path::Path,
) {
    let Some(confirmed) = host_id_of(new_host_path) else {
        return;
    };
    if confirmed != host_id {
        return;
    }
    let guest: Arc<str> = Arc::from(new_guest_path);
    let host: Arc<std::path::Path> = Arc::from(new_host_path);
    for file in state.file_io.open_files.values_mut() {
        if file.host_id == Some(confirmed) {
            file.path = guest.clone();
            file.host_path = Some(host.clone());
        }
    }
    for view in state.file_io.file_views.values_mut() {
        if view.host_id == Some(confirmed) {
            view.path = guest.clone();
            view.host_path = Some(new_host_path.to_path_buf());
        }
    }
}

/// Mirror a change made through `handle` into every other handle open on the
/// same file: each buffered sibling takes the file's new length and the bytes
/// `write` put at its offset. A streaming sibling reads the host file, so when
/// the change came through a buffered handle it is written through to the host
/// as well. `write` is `None` after a length-only change (a resize or a
/// truncating open).
pub(crate) fn mirror_to_siblings(
    state: &mut WinApiState,
    handle: u64,
    write: Option<(u64, &[u8])>,
) {
    let Some(source) = state.file_io.open_files.get(&handle) else {
        return;
    };
    if source.null_device {
        return;
    }
    let path = source.path.clone();
    let source_id = source.host_id;
    let source_streaming = source.streaming;
    let host = source.host_path.clone();
    let total = usize::try_from(source.size()).unwrap_or(0);
    let mut streaming_sibling = false;
    for (other, file) in &mut state.file_io.open_files {
        if *other == handle
            || file.null_device
            || !same_file(file.host_id, &file.path, source_id, &path)
        {
            continue;
        }
        if file.streaming {
            streaming_sibling = true;
            continue;
        }
        file.bytes.resize(total, 0);
        if let Some((offset, data)) = write
            && let Ok(start) = usize::try_from(offset)
            && let Some(dst) = file.bytes.get_mut(start..start.saturating_add(data.len()))
        {
            dst.copy_from_slice(data);
        }
        // The sibling now holds bytes the host file may not have yet; whichever
        // handle closes or flushes first persists them.
        file.host_dirty = true;
    }
    if streaming_sibling
        && !source_streaming
        && let Some(host) = host
    {
        let result = match write {
            Some((offset, data)) => crate::vfs::host_write_at(&host, offset, data),
            None => crate::vfs::host_set_len(&host, u64::try_from(total).unwrap_or(0)),
        };
        if let Err(error) = result {
            tracing::warn!(path = %path, %error, "write-through for a streaming sibling failed");
        }
    }
}

/// Publish the new size of every buffered sibling of `handle` to the guest
/// handle table, so the in-guest `GetFileSize` stub agrees with the bytes
/// [`mirror_to_siblings`] just resized.
pub(crate) fn publish_sibling_sizes(engine: &mut dyn CpuEngine, state: &WinApiState, handle: u64) {
    let Some(source) = state.file_io.open_files.get(&handle) else {
        return;
    };
    for (&other, file) in &state.file_io.open_files {
        if other != handle
            && !file.streaming
            && file.guest_slot_index.is_some()
            && same_file(file.host_id, &file.path, source.host_id, &source.path)
        {
            let _ = crate::guest_io_host::sync_slot_size_from_host(engine, state, other).ok();
        }
    }
}

/// Copy `data`, just written at file `offset` of `path` through a handle, into
/// every live view that overlaps it.
pub(crate) fn refresh_views(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    file: (Option<(u64, u64)>, &str),
    offset: u64,
    data: &[u8],
) -> Result<()> {
    refresh_views_except(engine, state, file, offset, data, None)
}

/// [`refresh_views`] skipping the view at `skip` (the one the bytes came from).
fn refresh_views_except(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    (id, path): (Option<(u64, u64)>, &str),
    offset: u64,
    data: &[u8],
    skip: Option<u64>,
) -> Result<()> {
    if data.is_empty() || state.file_io.file_views.is_empty() {
        return Ok(());
    }
    let write_end = offset.saturating_add(u64::try_from(data.len())?);
    for (va, view) in &mut state.file_io.file_views {
        if Some(*va) == skip || !same_file(view.host_id, &view.path, id, path) {
            continue;
        }
        let view_end = view.offset.saturating_add(view.len);
        let start = offset.max(view.offset);
        let end = write_end.min(view_end);
        if start >= end {
            continue;
        }
        let in_data = usize::try_from(start - offset)?..usize::try_from(end - offset)?;
        let in_view = usize::try_from(start - view.offset)?..usize::try_from(end - view.offset)?;
        let bytes = data.get(in_data).context("view refresh source range")?;
        engine
            .mem_write(va.saturating_add(u64::try_from(in_view.start)?), bytes)
            .context("failed to refresh a mapped view")?;
        if let Some(dst) = view.snapshot.as_mut().and_then(|old| old.get_mut(in_view)) {
            dst.copy_from_slice(bytes);
        }
    }
    Ok(())
}

/// Remember a view just mapped at `va` so it stays coherent with its file.
/// `snapshot` holds its bytes when the guest may write through it.
pub(crate) fn register_view(
    state: &mut WinApiState,
    va: u64,
    path: &str,
    offset: u64,
    len: u64,
    snapshot: Option<Vec<u8>>,
) {
    let host_path = host_path_for(state, path);
    let host_id = host_path.as_deref().and_then(host_id_of);
    state.file_io.file_views.insert(
        va,
        FileView {
            path: Arc::from(path),
            host_path,
            host_id,
            offset,
            len,
            snapshot,
        },
    );
}

/// The host file behind `path`: an open handle's, else the volume mapping's.
fn host_path_for(state: &WinApiState, path: &str) -> Option<std::path::PathBuf> {
    state
        .file_io
        .open_files
        .values()
        .filter(|file| paths_match_guest(&file.path, path) && still_at_host_path(file))
        .find_map(|file| file.host_path.as_deref().map(std::path::Path::to_path_buf))
        .or_else(|| {
            crate::vfs::guest_path_to_host(&state.file_io.volumes, path).map(|map| map.host)
        })
}

/// The base VA of the view containing `address`, if any.
pub(crate) fn view_containing(state: &WinApiState, address: u64) -> Option<u64> {
    state
        .file_io
        .file_views
        .iter()
        .find(|(va, view)| address >= **va && address < va.saturating_add(view.len))
        .map(|(va, _)| *va)
}

/// Process exit: write every live view back, then persist every buffered
/// handle still holding unwritten bytes. Windows keeps both in the cache
/// manager, so they reach the disk however the process ends; WIE keeps them in
/// the session, which this is the last chance to drain.
pub(crate) fn flush_all_at_exit(engine: &mut dyn CpuEngine, state: &mut WinApiState) {
    let views: Vec<u64> = state.file_io.file_views.keys().copied().collect();
    for va in views {
        if let Err(error) = write_back_view(engine, state, va) {
            tracing::warn!(va, %error, "mapped view write-back at exit failed");
        }
    }
    let dirty: Vec<u64> = state
        .file_io
        .open_files
        .iter()
        .filter(|(_, file)| file.host_dirty && !file.streaming)
        .map(|(&handle, _)| handle)
        .collect();
    for handle in dirty {
        super::open::persist_open_file_to_host(state, handle);
    }
}

/// Send the bytes the guest changed in the view at `va` back to the file: the
/// buffered handles, the other views and the host file. Only changed runs are
/// written, so a handle write that landed in the view's range meanwhile (and
/// was mirrored into it) is never overwritten with older bytes.
pub(crate) fn write_back_view(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    va: u64,
) -> Result<()> {
    let Some(view) = state.file_io.file_views.get(&va) else {
        return Ok(());
    };
    let Some(snapshot) = &view.snapshot else {
        return Ok(());
    };
    let mut current = vec![0_u8; snapshot.len()];
    engine
        .mem_read(va, &mut current)
        .context("failed to read a mapped view for write-back")?;
    let runs = changed_runs(snapshot, &current);
    if runs.is_empty() {
        return Ok(());
    }
    let path = view.path.clone();
    let host_path = view.host_path.clone();
    let host_id = view.host_id;
    let view_offset = view.offset;
    // A view of a file since deleted or replaced writes nothing to the path.
    let host_current = host_id.is_none() || host_path.as_deref().and_then(host_id_of) == host_id;

    for (start, end) in runs {
        let data = current.get(start..end).context("view write-back range")?;
        let file_offset = view_offset.saturating_add(u64::try_from(start)?);
        let offset = usize::try_from(file_offset)?;
        let end_offset = offset.saturating_add(data.len());
        for file in state.file_io.open_files.values_mut() {
            if !is_buffered(file) || !same_file(file.host_id, &file.path, host_id, &path) {
                continue;
            }
            if file.bytes.len() < end_offset {
                file.bytes.resize(end_offset, 0);
            }
            if let Some(dst) = file.bytes.get_mut(offset..end_offset) {
                dst.copy_from_slice(data);
            }
        }
        if host_current
            && let Some(host) = &host_path
            && let Err(error) = crate::vfs::host_write_at(host, file_offset, data)
        {
            tracing::warn!(path = %path, %error, "mapped view write-back to host failed");
        }
        refresh_views_except(engine, state, (host_id, &path), file_offset, data, Some(va))?;
    }
    if let Some(view) = state.file_io.file_views.get_mut(&va) {
        view.snapshot = Some(current);
    }
    Ok(())
}

/// Maximal `[start, end)` runs where `old` and `new` differ.
fn changed_runs(old: &[u8], new: &[u8]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut start = None;
    for (index, (a, b)) in old.iter().zip(new).enumerate() {
        match (a != b, start) {
            (true, None) => start = Some(index),
            (false, Some(run)) => {
                runs.push((run, index));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(run) = start {
        runs.push((run, old.len().min(new.len())));
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::changed_runs;

    #[test]
    fn changed_runs_finds_each_differing_span() {
        let old = [0_u8, 1, 2, 3, 4, 5];
        let new = [9_u8, 1, 7, 7, 4, 8];
        assert_eq!(changed_runs(&old, &new), vec![(0, 1), (2, 4), (5, 6)]);
        assert!(changed_runs(&old, &old).is_empty());
    }
}
