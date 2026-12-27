//! Enhanced-metafile and escape exports.
//!
//! None of these is reachable from WIE's own drawing: an enhanced metafile is a
//! recording device, and WIE has no metafile device to record into. They exist
//! because `GetProcAddress` on `gdi32.dll` has to find them — Chromium's
//! `__delayLoadHelper2` resolves the whole delay-load directory before it draws
//! anything — and they answer with the failure value Windows documents, so a
//! guest that probes for metafile support takes its no-metafile path instead of
//! dereferencing NULL.

use anyhow::Result;

use crate::{HandlerContext, WinApiHandlerResult};

use super::finish_after_discarding;

/// Handles `GDI32.dll!ExtEscape` — no printer or display escape is served, so
/// the answer is the documented failure `0` (`< 0` is reserved for errors).
pub fn handle_ext_escape(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 5, 0)
}

/// Handles `GDI32.dll!GdiComment` — accepted; the comment has no metafile to be
/// recorded into and nothing else consumes it.
pub fn handle_gdi_comment(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, 1)
}

/// Handles `GDI32.dll!SetAbortProc` — accepted; a print job that runs no spool
/// can never be aborted.
pub fn handle_set_abort_proc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, 1)
}

/// Handles `GDI32.dll!CreateEnhMetaFileW` — NULL: no metafile device exists.
pub fn handle_create_enh_meta_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 4, 0)
}

/// Handles `GDI32.dll!CloseEnhMetaFile` — NULL for the same reason
/// [`handle_create_enh_meta_file_w`] never produces a handle.
pub fn handle_close_enh_meta_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, 0)
}

/// Handles `GDI32.dll!DeleteEnhMetaFile` — accepted; a handle that was never
/// created is nothing to delete.
pub fn handle_delete_enh_meta_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, 1)
}

/// Handles `GDI32.dll!EnumEnhMetaFile` — `0`: no records to enumerate.
pub fn handle_enum_enh_meta_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 7, 0)
}

/// Handles `GDI32.dll!GetEnhMetaFileBits` — `0` bytes copied.
pub fn handle_get_enh_meta_file_bits(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, 0)
}

/// Handles `GDI32.dll!GetEnhMetaFileHeader` — `0` bytes copied.
pub fn handle_get_enh_meta_file_header(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, 0)
}

/// Handles `GDI32.dll!PlayEnhMetaFile` — FALSE: no metafile to play into the
/// DC.
pub fn handle_play_enh_meta_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, 0)
}

/// Handles `GDI32.dll!PlayEnhMetaFileRecord` — FALSE, as no record is applied.
pub fn handle_play_enh_meta_file_record(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 4, 0)
}

/// Handles `GDI32.dll!SetEnhMetaFileBits` — NULL: no metafile is built from
/// the caller's bits.
pub fn handle_set_enh_meta_file_bits(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, 0)
}
