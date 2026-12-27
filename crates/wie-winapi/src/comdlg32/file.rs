//! Open/save file dialogs: `GetOpenFileNameA/W` and `GetSaveFileNameA/W`.
//!
//! # The Windows contract this reproduces
//!
//! `OPENFILENAME` is an in/out struct (layout: [`OpenFileName`]). In:
//! `lpstrFilter` is a double-NUL multi-string of `name\0pattern\0` pairs,
//! `lpstrFile`/`nMaxFile` name the result buffer (pre-filled with the caller's
//! suggested file, which may be a bare name), `lpstrInitialDir` the starting
//! directory, `lpstrTitle` the caption, `lpstrDefExt` the extension to append,
//! `Flags` the behaviour bits. Out: `lpstrFile` holds the chosen path,
//! `lpstrFileTitle` its basename, `nFileOffset`/`nFileExtension` the offsets of
//! the basename and of its extension, and the return value is TRUE. A cancel is
//! FALSE with `CommDlgExtendedError() == 0`; a real failure is FALSE with the
//! `FNERR_*` code in the same slot.
//!
//! Two corners are states, not accidents:
//!
//! - **`OFN_ALLOWMULTISELECT`** switches `lpstrFile` to Explorer's form when
//!   more than one file is picked: the directory, then one NUL-terminated file
//!   name per pick, then a final empty name (`dir\0a\0b\0\0`). A single pick
//!   stays a plain full path even under the flag — that is what Windows does.
//! - **`nMaxFile` too small** is `FNERR_BUFFERTOOSMALL`, not a cancel: the
//!   buffer keeps the best-effort first name (the caller must be able to show
//!   *something*) and the call returns FALSE.
//!
//! One field is deliberately passed through unchanged: `nFilterIndex`. A native
//! panel reports which file was picked, not which filter group was active, so
//! the handler leaves the caller's value alone rather than guessing it from the
//! pick's extension.
//!
//! # Paths
//!
//! The panel speaks host paths; the guest only understands `C:\…` (the bottle's
//! `drive_c`) and `D:\…` (the `--drive-d` bridge), so every pick and the initial
//! directory are translated through [`crate::vfs`]. A pick outside both volumes
//! is mounted into the guest filesystem as a single-file `HostFileMount` under
//! a synthetic `Z:\` path (the guest's later `CreateFile` on the returned path
//! then opens the real host file, so "pick anything, save in place" works); a
//! pick that cannot be mounted (an Open pick of a file that no longer exists,
//! or a directory) is refused with `FNERR_INVALIDFILENAME` rather than passed
//! off as a cancel — a guest that treats cancel as "user aborted" must see the
//! difference.
//!
//! # Parking
//!
//! The handler runs in two entries around the host bridge, exactly like
//! `MessageBoxA/W`: the first records [`PendingNativeFileDialog`] and returns
//! [`WinApiControlSignal::FileDialogBridgeRequested`]; the runtime drops the
//! shared state lock and runs the bridge on the guest thread; the engine's
//! re-execution of the fake API re-enters the handler, which writes the pick
//! back and returns.

use anyhow::{Context, Result};

use crate::comdlg32::{
    CDERR_NONE, FNERR_BUFFERTOOSMALL, FNERR_INVALIDFILENAME, OFN_ALLOWMULTISELECT,
};
use crate::guest_layout::OpenFileName;
use crate::guest_memory::{read_u32, write_bytes};
use crate::guest_string::{
    encode_cp1252, read_ansi_lossy, read_utf16_lossy, utf16_units_to_le, write_out_string,
};
use crate::state::{FileDialogFilter, FileDialogPick, FileDialogRequest, PendingNativeFileDialog};
use crate::user32::dialog::{ModalResult, NativePanelCtx, NativePanelKind};
use crate::vfs::VolumeConfig;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiControlSignal, WinApiHandlerResult, WinApiState};

/// `size_of::<OPENFILENAME>()` on Win64 — the most a guest struct can declare.
const OPEN_FILE_NAME_SIZE: usize = std::mem::size_of::<OpenFileName>();

/// Cap for one guest `lpstrFilter`-style multi-string scan, in characters or
/// UTF-16 units. Real filters are a few dozen; this bounds a hostile guest.
const OFN_MULTI_STRING_MAX_CHARS: usize = 256;

/// Cap for the `lpstrFile` / `lpstrInitialDir` / `lpstrTitle` / `lpstrDefExt`
/// reads. `nMaxFile` bounds the buffer itself; this only bounds a hostile or
/// corrupt one.
const OFN_STRING_MAX_CHARS: usize = 32_768;

// ── Handlers ─────────────────────────────────────────────────────────────

/// Handles `comdlg32.dll!GetOpenFileNameA`.
pub(crate) fn handle_get_open_file_name_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_get_file_name(ctx, false, false, "GetOpenFileNameA")
}

/// Handles `comdlg32.dll!GetOpenFileNameW`.
pub(crate) fn handle_get_open_file_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_get_file_name(ctx, true, false, "GetOpenFileNameW")
}

/// Handles `comdlg32.dll!GetSaveFileNameA`.
pub(crate) fn handle_get_save_file_name_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_get_file_name(ctx, false, true, "GetSaveFileNameA")
}

/// Handles `comdlg32.dll!GetSaveFileNameW`.
pub(crate) fn handle_get_save_file_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_get_file_name(ctx, true, true, "GetSaveFileNameW")
}

/// Handles `comdlg32.dll!CommDlgExtendedError`.
///
/// Reads the slot the host file-panel handlers write; `0` means "no error",
/// which is also what a cancel reports.
pub(crate) fn handle_comm_dlg_extended_error(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let value = u64::from(ctx.state.window_state().comm_dlg_extended_error);
    ctx.finish(value)
}

/// Shared `GetOpenFileName`/`GetSaveFileName` body: parse the `OPENFILENAME`,
/// park the guest on the host panel, and write the pick back on re-entry.
fn handle_get_file_name(
    ctx: &mut HandlerContext<'_>,
    unicode: bool,
    save: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let ofn_ptr = read_arg(&mut *ctx.engine, ArgReg::Rcx, api_name)?;
    if ofn_ptr == 0 {
        set_extended_error(ctx.state, CDERR_NONE);
        tracing::warn!(
            api = api_name,
            "file dialog called with a NULL OPENFILENAME"
        );
        return ctx.finish(0);
    }

    // Re-entry: the runtime ran the bridge WITHOUT the shared state lock and
    // recorded the pick; write it into the struct and return TRUE/FALSE.
    if let Some(pending) = ctx.state.window_state().pending_native_file_dialog.take() {
        return finish_native_file_dialog(ctx, api_name, pending);
    }

    let ofn = {
        let engine = &mut *ctx.engine;
        read_open_file_name(engine, ofn_ptr)
            .with_context(|| format!("failed to read the OPENFILENAME of {api_name}"))?
    };

    // `lpstrFile`/`nMaxFile` are the result buffer: without them there is
    // nowhere to put a pick, and real Windows fails the call.
    if ofn.lpstr_file == 0 || ofn.n_max_file == 0 {
        set_extended_error(ctx.state, CDERR_NONE);
        tracing::warn!(
            api = api_name,
            "file dialog called without an lpstrFile/nMaxFile result buffer"
        );
        return ctx.finish(0);
    }

    let has_bridge = ctx
        .state
        .try_present()
        .is_some_and(|present| present.file_dialog_bridge.is_some());
    if !has_bridge {
        // No host panel available (headless runs, `trace`, a plain `run`).
        // Answer the way `MessageBoxA/W` answers without a bridge — a
        // well-defined "cancelled", never a hang.
        set_extended_error(ctx.state, CDERR_NONE);
        tracing::info!(
            api = api_name,
            save,
            unicode,
            "file dialog without a host panel bridge (cancelled)"
        );
        return ctx.finish(0);
    }

    let request = {
        let engine = &mut *ctx.engine;
        let state = &*ctx.state;
        build_request(engine, state, &ofn, unicode, save, api_name)?
    };

    let kind = if save {
        NativePanelKind::FileSave
    } else {
        NativePanelKind::FileOpen
    };
    let frame = NativePanelCtx::new(ctx.state, ctx.engine, kind).open()?;
    ctx.state.window_state().pending_native_file_dialog = Some(PendingNativeFileDialog {
        ofn_ptr,
        unicode,
        save,
        pick: None,
        frame: Some(frame),
    });
    Err(WinApiControlSignal::FileDialogBridgeRequested { request }.into())
}

// ── Request building ─────────────────────────────────────────────────────

/// Turn a guest `OPENFILENAME` into the host panel's plain-data request.
fn build_request(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    ofn: &OpenFileName,
    unicode: bool,
    save: bool,
    api_name: &str,
) -> Result<FileDialogRequest> {
    let initial_file = read_ofn_string(engine, ofn.lpstr_file, unicode, api_name)?;
    let caller_dir = read_ofn_string(engine, ofn.lpstr_initial_dir, unicode, api_name)?;
    let title = read_ofn_string(engine, ofn.lpstr_title, unicode, api_name)?;
    let filters = if ofn.lpstr_filter == 0 {
        Vec::new()
    } else {
        let components = read_multi_string(engine, ofn.lpstr_filter, unicode)?;
        parse_ofn_filter(&components)
    };

    // The panel opens where the guest would: the caller's directory when it is
    // guest-visible, else the initial file's directory, else the guest cwd —
    // mapped through the bottle so the user starts inside the volume.
    let volumes = &state.file_io.volumes;
    let initial_dir = resolve_initial_dir(
        volumes,
        &current_guest_directory(state),
        &caller_dir,
        directory_of(&initial_file),
    );
    let initial_host_dir = crate::vfs::guest_path_to_host(volumes, &initial_dir)
        .map(|mapping| mapping.host)
        .or_else(|| {
            state
                .file_io
                .bottle_root
                .as_ref()
                .map(|root| root.join("drive_c"))
        });

    // Only a bare name can pre-fill the panel: a full path comes from the
    // directory the panel already opened in.
    let basename = basename_of(&initial_file);
    let default_file_name = (!basename.is_empty()).then(|| basename.to_owned());

    Ok(FileDialogRequest {
        initial_host_dir,
        default_file_name,
        title,
        is_save: save,
        pick_folders: false,
        allow_multiple: ofn.flags & OFN_ALLOWMULTISELECT != 0,
        filters,
    })
}

// ── Result write-back ───────────────────────────────────────────────────

/// Write the host panel's pick into the guest `OPENFILENAME` and return the
/// API's TRUE/FALSE together with the `CommDlgExtendedError` value to leave
/// behind.
fn finish_native_file_dialog(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    pending: PendingNativeFileDialog,
) -> Result<WinApiHandlerResult> {
    let (return_value, extended_error) = resolve_pick(ctx, api_name, &pending)?;
    set_extended_error(ctx.state, extended_error);

    let kind = if pending.save {
        NativePanelKind::FileSave
    } else {
        NativePanelKind::FileOpen
    };
    let result = if return_value == 0 {
        ModalResult::Cancel
    } else {
        ModalResult::Ok(return_value)
    };
    let signal = NativePanelCtx::new(ctx.state, ctx.engine, kind).finish(pending.frame, result)?;
    if let Some(signal) = signal {
        return Err(signal.into());
    }
    ctx.finish(return_value)
}

/// Map the pick onto guest paths and write them into the result buffer.
///
/// Returns `(return value, CommDlgExtendedError)`.
fn resolve_pick(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    pending: &PendingNativeFileDialog,
) -> Result<(u64, u32)> {
    let Some(pick) = pending.pick.as_ref() else {
        tracing::info!(api = api_name, "file dialog cancelled");
        return Ok((0, CDERR_NONE));
    };
    if pick.host_paths.is_empty() {
        tracing::info!(api = api_name, "file dialog cancelled");
        return Ok((0, CDERR_NONE));
    }

    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let ofn = read_open_file_name(engine, pending.ofn_ptr)
        .context("failed to re-read the OPENFILENAME for the write-back")?;
    let def_ext = read_ofn_string(engine, ofn.lpstr_def_ext, pending.unicode, api_name)?;

    let Some(guest_paths) = guest_paths_for_pick(state, pick, pending.save) else {
        // Not a cancel: the pick exists but the guest filesystem cannot reach
        // it. Surface it as FNERR_INVALIDFILENAME so a caller that treats
        // FALSE-with-no-error as "the user aborted" reports a real failure.
        tracing::warn!(
            api = api_name,
            hosts = ?pick.host_paths,
            "file dialog pick cannot be served: outside every guest volume and \
             not mountable (an Open pick must name an existing file) — \
             refusing with FNERR_INVALIDFILENAME"
        );
        return Ok((0, FNERR_INVALIDFILENAME));
    };

    let mut final_paths = Vec::with_capacity(guest_paths.len());
    for path in guest_paths {
        final_paths.push(if pending.save {
            apply_default_extension(&path, Some(def_ext.as_str()))
        } else {
            path
        });
    }

    match write_selection(
        engine,
        pending.ofn_ptr,
        &ofn,
        &final_paths,
        pending.unicode,
        pending.save,
    )? {
        WriteOutcome::Written => {
            tracing::info!(
                api = api_name,
                paths = ?final_paths,
                unicode = pending.unicode,
                "file dialog accepted"
            );
            Ok((1, CDERR_NONE))
        }
        WriteOutcome::TooSmall => {
            tracing::warn!(
                api = api_name,
                n_max_file = ofn.n_max_file,
                paths = ?final_paths,
                "file dialog result does not fit lpstrFile (FNERR_BUFFERTOOSMALL)"
            );
            Ok((0, FNERR_BUFFERTOOSMALL))
        }
    }
}

/// Map every picked host path to a guest path, mounting an out-of-volume pick
/// as a single-file host mount.
///
/// `None` when a pick cannot be served at all (Open of a file that is gone, or
/// a directory).
pub(super) fn guest_paths_for_pick(
    state: &mut WinApiState,
    pick: &FileDialogPick,
    save: bool,
) -> Option<Vec<String>> {
    let mut guest_paths = Vec::with_capacity(pick.host_paths.len());
    for host_path in &pick.host_paths {
        let guest =
            crate::vfs::host_path_to_guest(&state.file_io.volumes, host_path).or_else(|| {
                // The panel's explicit grant to one host file: mount it under a
                // synthetic Z:\ path so the guest's later CreateFile on the
                // returned path opens the real file in place. An Open pick of a
                // file that no longer exists (or a directory) cannot be mounted.
                (save || host_path.is_file())
                    .then(|| mount_pick(state, host_path))
                    .flatten()
            });
        guest_paths.push(guest?);
    }
    Some(guest_paths)
}

/// Register a single-file host mount for `host_path` and return its guest path
/// (`Z:\pick<N>\<name>`).
///
/// `Z:` is not a mapped volume — it exists only as the mount's own guest name,
/// which is enough: the file operations consult the mount table by path before
/// the volume mapping, so the guest can open exactly the file it picked and
/// nothing else under that drive.
fn mount_pick(state: &mut WinApiState, host_path: &std::path::Path) -> Option<String> {
    let name = host_path.file_name()?.to_str()?.to_owned();
    let mut index = state.file_io.host_file_mounts.len();
    let guest_path = loop {
        index = index.saturating_add(1);
        let candidate = format!("Z:\\pick{index}\\{name}");
        if !state
            .file_io
            .host_file_mounts
            .iter()
            .any(|mount| mount.guest_path.eq_ignore_ascii_case(&candidate))
        {
            break candidate;
        }
    };
    state.file_io.host_file_mounts.push(crate::HostFileMount {
        guest_path: guest_path.clone(),
        host_path: host_path.to_path_buf(),
    });
    Some(guest_path)
}

/// The result of filling `lpstrFile`.
enum WriteOutcome {
    /// The whole selection fit and was written.
    Written,
    /// `nMaxFile` cannot hold the selection: the first name was written
    /// truncated and the API reports `FNERR_BUFFERTOOSMALL`.
    TooSmall,
}

/// Fill `lpstrFile` (and, for a single pick, `lpstrFileTitle` plus the two
/// offset fields) with `paths`.
fn write_selection(
    engine: &mut dyn wie_cpu::CpuEngine,
    ofn_ptr: u64,
    ofn: &OpenFileName,
    paths: &[String],
    unicode: bool,
    save: bool,
) -> Result<WriteOutcome> {
    let capacity = usize::try_from(ofn.n_max_file).context("nMaxFile does not fit usize")?;
    let payload = selection_payload(paths, unicode);
    let required = payload.units;
    let overflowed = required > capacity;

    let first = paths.first().map_or("", String::as_str);
    if overflowed {
        // On overflow the guest still gets the first name (best effort) — a
        // caller showing "save failed: <name>" is more useful than an empty
        // buffer, and `write_out_string` truncates to what fits.
        write_out_string(
            engine,
            ofn.lpstr_file,
            ofn.n_max_file.into(),
            first,
            unicode,
        )
        .context("failed to write the truncated file-dialog result")?;
    } else {
        write_bytes(engine, ofn.lpstr_file, &payload.bytes)
            .context("failed to write the file-dialog result into lpstrFile")?;
    }

    // `lpstrFileTitle` and the offset fields describe ONE path; the multi-NUL
    // form leaves them at 0 (Windows documents them as unused then).
    if paths.len() == 1 && !overflowed {
        let path = first;
        let (file_name, file_offset, extension_offset) = split_path_components(path);
        if ofn.lpstr_file_title != 0 && ofn.n_max_file_title != 0 {
            write_out_string(
                engine,
                ofn.lpstr_file_title,
                ofn.n_max_file_title.into(),
                file_name,
                unicode,
            )
            .context("failed to write lpstrFileTitle")?;
        }
        let mut updated = *ofn;
        updated.n_file_offset = file_offset;
        updated.n_file_extension = extension_offset;
        write_open_file_name(engine, ofn_ptr, &updated)
            .context("failed to write the OPENFILENAME offsets back")?;
    }

    tracing::debug!(
        save,
        paths = paths.len(),
        required,
        capacity,
        overflowed,
        "file dialog result buffer"
    );
    Ok(if overflowed {
        WriteOutcome::TooSmall
    } else {
        WriteOutcome::Written
    })
}

/// The bytes a successful write-back puts in `lpstrFile`, and their length in
/// guest units: characters for the A variant (cp1252 is one byte per character)
/// and UTF-16 units for the W variant, which is exactly how `nMaxFile` counts.
struct SelectionPayload {
    bytes: Vec<u8>,
    units: usize,
}

/// Encode the selection into `lpstrFile`'s buffer image.
///
/// One path is a plain NUL-terminated path. Several are Explorer's form: the
/// shared directory, one NUL-terminated name per pick, then the empty name that
/// terminates the list.
fn selection_payload(paths: &[String], unicode: bool) -> SelectionPayload {
    let mut units: Vec<String> = Vec::new();
    if let [single] = paths {
        units.push(single.clone());
    } else if let Some(first) = paths.first() {
        units.push(directory_of(first).to_owned());
        units.extend(paths.iter().map(|path| basename_of(path).to_owned()));
        units.push(String::new());
    } else {
        units.push(String::new());
    }

    let mut bytes = Vec::new();
    let mut unit_count = 0_usize;
    for part in &units {
        if unicode {
            let encoded = utf16_units_to_le(
                &part
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect::<Vec<_>>(),
            );
            unit_count = unit_count
                .saturating_add(part.encode_utf16().count())
                .saturating_add(1);
            bytes.extend_from_slice(&encoded);
        } else {
            let encoded = encode_cp1252(part);
            unit_count = unit_count
                .saturating_add(part.chars().count())
                .saturating_add(1);
            bytes.extend_from_slice(&encoded);
            bytes.push(0);
        }
    }
    SelectionPayload {
        bytes,
        units: unit_count,
    }
}

// ── OPENFILENAME I/O ────────────────────────────────────────────────────

/// Read the guest's `OPENFILENAME`, honouring its declared `lStructSize`.
///
/// A guest built against an older SDK declares a struct that stops before the
/// Vista+ reserved tail; reading the whole 152 bytes then would read past the
/// caller's object, and writing the whole struct back would write past it. So
/// only the declared prefix is read (the rest stays zero) and only the declared
/// prefix is written back.
fn read_open_file_name(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<OpenFileName> {
    let declared = read_u32(engine, address).context("failed to read lStructSize")?;
    let take = usize::try_from(declared)
        .unwrap_or(OPEN_FILE_NAME_SIZE)
        .min(OPEN_FILE_NAME_SIZE);
    let mut bytes = vec![0_u8; OPEN_FILE_NAME_SIZE];
    if take > 0 {
        let prefix = bytes.get_mut(..take).context("OPENFILENAME prefix slice")?;
        engine
            .mem_read(address, prefix)
            .context("failed to read the OPENFILENAME prefix")?;
    }
    zerocopy::FromBytes::read_from_bytes(&bytes)
        .map_err(|_| anyhow::anyhow!("OPENFILENAME prefix is not a valid struct image"))
}

/// Write `value` back over the guest's `OPENFILENAME`, limited to the prefix
/// the guest declared (see [`read_open_file_name`]).
fn write_open_file_name(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
    value: &OpenFileName,
) -> Result<()> {
    let declared = read_u32(engine, address).context("failed to re-read lStructSize")?;
    let take = usize::try_from(declared)
        .unwrap_or(OPEN_FILE_NAME_SIZE)
        .min(OPEN_FILE_NAME_SIZE);
    let bytes = zerocopy::IntoBytes::as_bytes(value);
    let prefix = bytes.get(..take).unwrap_or(bytes);
    write_bytes(engine, address, prefix).context("failed to write the OPENFILENAME prefix")
}

/// Read one `OPENFILENAME` string field (UTF-16 for the W variant, ANSI for A).
fn read_ofn_string(
    engine: &mut dyn wie_cpu::CpuEngine,
    pointer: u64,
    unicode: bool,
    api_name: &str,
) -> Result<String> {
    if pointer == 0 {
        return Ok(String::new());
    }
    if unicode {
        read_utf16_lossy(engine, pointer, OFN_STRING_MAX_CHARS)
            .with_context(|| format!("failed to read a {api_name} string"))
    } else {
        read_ansi_lossy(engine, pointer, OFN_STRING_MAX_CHARS)
            .with_context(|| format!("failed to read a {api_name} string"))
    }
}

/// Read a double-NUL-terminated guest multi-string (`lpstrFilter`) as its
/// NUL-separated components.
///
/// Page-safe like the `guest_string` readers: each bulk read stops at the 4 KiB
/// page boundary, so an unmapped tail page cannot fail a valid prefix. Two
/// consecutive NULs end the list; a single NUL separates components.
fn read_multi_string(
    engine: &mut dyn wie_cpu::CpuEngine,
    pointer: u64,
    unicode: bool,
) -> Result<Vec<String>> {
    let mut raw: Vec<u8> = Vec::with_capacity(64);
    let mut scratch = [0_u8; 4096];
    let mut cursor = pointer;
    let mut remaining = OFN_MULTI_STRING_MAX_CHARS;
    let mut previous_zero = false;
    let mut end = false;

    while remaining > 0 && !end {
        let byte_budget = if unicode {
            remaining.saturating_mul(2).min(scratch.len() & !1)
        } else {
            remaining.min(scratch.len())
        };
        // Stay inside the current 4 KiB page (`mem_read` needs a valid range),
        // and never split a UTF-16 unit.
        let page_end = (cursor | 4095).wrapping_add(1);
        let in_page = page_end
            .saturating_sub(cursor)
            .min(u64::try_from(byte_budget).unwrap_or(u64::MAX));
        let mut take = usize::try_from(in_page)
            .unwrap_or(byte_budget)
            .min(byte_budget);
        if unicode {
            take &= !1;
        }
        if take == 0 {
            break;
        }
        let slice = scratch.get_mut(..take).context("lpstrFilter read slice")?;
        engine
            .mem_read(cursor, slice)
            .context("failed to read lpstrFilter")?;

        if unicode {
            for pair in slice.as_chunks::<2>().0 {
                let unit =
                    u16::from_le_bytes([*pair.first().unwrap_or(&0), *pair.get(1).unwrap_or(&0)]);
                if unit == 0 {
                    if previous_zero {
                        end = true;
                        break;
                    }
                    previous_zero = true;
                    raw.extend_from_slice(&[0, 0]);
                } else {
                    previous_zero = false;
                    raw.extend_from_slice(pair);
                }
            }
        } else {
            for &byte in slice.iter() {
                if byte == 0 {
                    if previous_zero {
                        end = true;
                        break;
                    }
                    previous_zero = true;
                    raw.push(0);
                } else {
                    previous_zero = false;
                    raw.push(byte);
                }
            }
        }
        let consumed = if unicode { take / 2 } else { take };
        remaining = remaining.saturating_sub(consumed);
        cursor = cursor.wrapping_add(u64::try_from(take).unwrap_or(0));
    }

    let text = if unicode {
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                u16::from_le_bytes([*pair.first().unwrap_or(&0), *pair.get(1).unwrap_or(&0)])
            })
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        crate::guest_string::decode_ansi_lossy(&raw)
    };
    Ok(text
        .split('\0')
        .filter(|component| !component.is_empty())
        .map(str::to_owned)
        .collect())
}

// ── Filter parsing ──────────────────────────────────────────────────────

/// Parse `lpstrFilter` components into native filters (best effort).
///
/// A filter group survives only when every pattern in it is a simple `*.ext`
/// glob (`*.*` catch-alls, wildcard names and empty names are dropped) — a
/// wrong native filter greys out every file on macOS, which is worse than
/// showing all files. Semicolon-separated simple globs (`*.rs;*.toml`) stay one
/// group. An empty result means the panel shows everything.
pub(super) fn parse_ofn_filter(components: &[String]) -> Vec<FileDialogFilter> {
    let mut filters = Vec::new();
    for pair in components.chunks(2) {
        let [name, patterns] = pair else {
            // A trailing odd component (the multi-string ended mid-pair).
            break;
        };
        let patterns: Vec<String> = patterns
            .split(';')
            .map(str::trim)
            .filter(|pattern| is_simple_filter_glob(pattern))
            .map(str::to_owned)
            .collect();
        if name.is_empty() || patterns.is_empty() {
            continue;
        }
        filters.push(FileDialogFilter {
            name: name.clone(),
            patterns,
        });
    }
    filters
}

/// Whether `pattern` is a plain `*.ext` glob (`*.txt`): exactly one leading
/// `*.` and a non-empty extension of alphanumerics. Anything else — `*.*`,
/// `*.tar.gz`, bare names, wildcards in the extension — is not a safe native
/// filter and is dropped.
fn is_simple_filter_glob(pattern: &str) -> bool {
    let Some(extension) = pattern.strip_prefix("*.") else {
        return false;
    };
    !extension.is_empty() && extension.chars().all(|c| c.is_ascii_alphanumeric())
}

// ── Path helpers ────────────────────────────────────────────────────────

/// Record `error` as the value `CommDlgExtendedError` reports.
fn set_extended_error(state: &mut WinApiState, error: u32) {
    state.window_state().comm_dlg_extended_error = error;
}

/// The guest's current directory as a Windows path (`C:\` when unset).
fn current_guest_directory(state: &WinApiState) -> String {
    let cwd = String::from_utf16_lossy(&state.file_io.current_directory_wide)
        .trim_end_matches('\0')
        .to_owned();
    if cwd.is_empty() {
        r"C:\".to_owned()
    } else {
        cwd
    }
}

/// The directory part of a Windows path (empty when there is no separator).
fn directory_of(path: &str) -> &str {
    path.rfind(['\\', '/'])
        .map_or("", |index| path.get(..index).unwrap_or(""))
}

/// The basename of a Windows path (the whole path when there is no separator).
fn basename_of(path: &str) -> &str {
    path.rfind(['\\', '/']).map_or(path, |index| {
        path.get(index.saturating_add(1)..).unwrap_or(path)
    })
}

/// The panel's starting directory, always inside a guest volume.
///
/// Resolution order: `lpstrInitialDir` (the caller's own choice) when it is
/// guest-visible, else the `lpstrFile` directory, else the guest cwd, else
/// `C:\`. A candidate outside every volume (an unmapped drive, a host path,
/// `..` above a volume root) falls through, so the panel never opens browsing
/// somewhere the guest filesystem cannot see.
fn resolve_initial_dir(
    volumes: &VolumeConfig,
    guest_cwd: &str,
    caller_dir: &str,
    file_dir: &str,
) -> String {
    for candidate in [caller_dir, file_dir] {
        if !candidate.is_empty() && crate::vfs::confine_guest_path(volumes, candidate).is_some() {
            return candidate.to_owned();
        }
    }
    if crate::vfs::confine_guest_path(volumes, guest_cwd).is_some() {
        return guest_cwd.to_owned();
    }
    r"C:\".to_owned()
}

/// Append `def_ext` when the path's basename has no dot and the path is not a
/// directory (no trailing separator).
pub(super) fn apply_default_extension(path: &str, def_ext: Option<&str>) -> String {
    let Some(def_ext) = def_ext else {
        return path.to_owned();
    };
    let def_ext = def_ext.trim_matches('.');
    if def_ext.is_empty() || path.ends_with(['\\', '/']) {
        return path.to_owned();
    }
    let basename = basename_of(path);
    if basename.contains('.') {
        return path.to_owned();
    }
    format!("{path}.{def_ext}")
}

/// `(basename, nFileOffset, nFileExtension)` for an `OPENFILENAME` result.
///
/// `nFileOffset` is the offset of the basename in the returned path and
/// `nFileExtension` the offset just past its dot — what Windows documents, and
/// what a caller uses to rewrite the extension in place.
fn split_path_components(path: &str) -> (&str, u16, u16) {
    let file_start = path
        .rfind(['\\', '/'])
        .map_or(0, |index| index.saturating_add(1));
    let file_name = path.get(file_start..).unwrap_or(path);
    let extension_start_in_file = file_name
        .rfind('.')
        .map_or(file_name.len(), |index| index.saturating_add(1));
    let file_offset = u16::try_from(file_start).unwrap_or(u16::MAX);
    let extension_offset =
        u16::try_from(file_start.saturating_add(extension_start_in_file)).unwrap_or(u16::MAX);
    (file_name, file_offset, extension_offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_parse_keeps_only_simple_glob_groups() {
        let components: Vec<String> = [
            "Text files",
            "*.txt;*.log",
            "Everything",
            "*.*",
            "Mixed",
            "*.tar.gz",
            "Two groups",
            "*.rs",
            "dangling",
        ]
        .iter()
        .map(|part| (*part).to_owned())
        .collect();
        let filters = parse_ofn_filter(&components);
        assert_eq!(filters.len(), 2);
        assert_eq!(filters[0].name, "Text files");
        assert_eq!(filters[0].patterns, vec!["*.txt", "*.log"]);
        // The odd trailing component cannot pair up, so it is dropped.
        assert_eq!(filters[1].name, "Two groups");
        assert_eq!(filters[1].patterns, vec!["*.rs"]);
    }

    #[test]
    fn simple_glob_rejects_catchalls_and_complex_patterns() {
        for ok in ["*.txt", "*.WAD", "*.7z"] {
            assert!(is_simple_filter_glob(ok), "{ok} must be accepted");
        }
        for rejected in ["*.*", "*", "*.tar.gz", "*.t?t", "text.txt", "*.", "*.t t"] {
            assert!(
                !is_simple_filter_glob(rejected),
                "{rejected} must be rejected"
            );
        }
    }

    #[test]
    fn split_path_components_reports_name_and_extension_offsets() {
        let (name, offset, extension) = split_path_components(r"C:\Games\DOOM\doom.wad");
        assert_eq!(name, "doom.wad");
        assert_eq!(offset, 14, "the basename starts right after the separator");
        assert_eq!(extension, 19, "the extension starts just past the dot");
        // Dotless name: the extension offset is the end of the name.
        let (name, offset, extension) = split_path_components(r"C:\Games\README");
        assert_eq!(name, "README");
        assert_eq!(offset, 9);
        assert_eq!(extension, 15);
    }

    #[test]
    fn default_extension_appends_only_for_a_dotless_file_name() {
        assert_eq!(
            apply_default_extension(r"C:\Games\save", Some("sav")),
            r"C:\Games\save.sav"
        );
        assert_eq!(
            apply_default_extension(r"C:\Games\save.sav", Some("sav")),
            r"C:\Games\save.sav"
        );
        // A directory pick keeps its trailing separator.
        assert_eq!(
            apply_default_extension(r"C:\Games\", Some("sav")),
            r"C:\Games\"
        );
        assert_eq!(
            apply_default_extension(r"C:\Games\save", Some("")),
            r"C:\Games\save"
        );
        assert_eq!(
            apply_default_extension(r"C:\Games\save", None),
            r"C:\Games\save"
        );
    }

    #[test]
    fn directory_and_basename_split_on_either_separator() {
        assert_eq!(directory_of(r"C:\Games\doom.wad"), r"C:\Games");
        assert_eq!(basename_of(r"C:\Games\doom.wad"), "doom.wad");
        assert_eq!(directory_of("/Games/doom.wad"), "/Games");
        assert_eq!(basename_of("/Games/doom.wad"), "doom.wad");
        assert_eq!(directory_of("bare.txt"), "");
        assert_eq!(basename_of("bare.txt"), "bare.txt");
    }
}
