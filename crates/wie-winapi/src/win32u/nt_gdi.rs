//! `NtGdi*` — the syscalls behind `gdi32`, routed onto `gdi32`'s handlers.
//!
//! The forwarding rows are the same story as [`super::nt_user`]: `BitBlt` is
//! `NtGdiBitBlt` minus the clip and escape words it appends, `ExtTextOutW` is
//! `NtGdiExtTextOutW` verbatim, `CreatePen` is `NtGdiCreatePen` minus the
//! pattern-brush handle it ignores. The four `NtGdiSelect*` thunks all reduce to
//! `SelectObject` because that is exactly what they are — one per object kind,
//! with the kind carried on the DC side.
//!
//! # The rows with an adapter
//!
//! `NtGdiCreateDIBSection` interposes the swap-chain section and offset between
//! the DC and the `BITMAPINFO*`. `NtGdiGetTextExtentExW` asks for a fit count
//! and a per-character advance array that `GetTextExtentPoint32W` does not
//! take.
//!
//! # Accepted without state
//!
//! `NtGdiSaveDC`, `NtGdiRestoreDC` and `NtGdiSelectClipRgn` have nothing to
//! delegate to: [`crate::gdi32`] keeps no DC save stack and no clip region per
//! DC, so these report the success a caller expects and change nothing. They
//! trace, like the export stub, so the gap is visible in a `WIE_LOG` run.

use anyhow::Result;

use super::{Route, forward_gdi32, set_args};
use crate::guest_memory::write_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The implemented `NtGdi*` surface, and what answers each name.
pub(crate) const DISPATCH: &[(&str, Route)] = &[
    (
        "ntgdicreatecompatibledc",
        Route::Gdi32("createcompatibledc"),
    ),
    ("ntgdideleteobjectapp", Route::Gdi32("deleteobject")),
    // One `SelectObject` behind all four: `NtGdiSelectBitmap` and friends pass
    // the same `(HDC, HGDIOBJ)` pair, and the object's kind decides what gets
    // replaced on the DC.
    ("ntgdiselectbitmap", Route::Gdi32("selectobject")),
    ("ntgdiselectpen", Route::Gdi32("selectobject")),
    ("ntgdiselectbrush", Route::Gdi32("selectobject")),
    ("ntgdiselectfont", Route::Gdi32("selectobject")),
    (
        "ntgdicreatecompatiblebitmap",
        Route::Gdi32("createcompatiblebitmap"),
    ),
    (
        "ntgdicreatedibsection",
        Route::Adapter(handle_create_di_b_section),
    ),
    ("ntgdicreatesolidbrush", Route::Gdi32("createsolidbrush")),
    ("ntgdicreatepen", Route::Gdi32("createpen")),
    ("ntgdibitblt", Route::Gdi32("bitblt")),
    ("ntgdistretchblt", Route::Gdi32("stretchblt")),
    // StretchDIBitsInternal's first eleven arguments are StretchDIBits' eleven:
    // the source-format words and the raster op it appends after the
    // `BITMAPINFO*` are not consulted, because the host blit derives both from
    // the descriptor.
    ("ntgdistretchdibitsinternal", Route::Gdi32("stretchdibits")),
    ("ntgdialphablend", Route::Gdi32("gdialphablend")),
    ("ntgdipatblt", Route::Gdi32("patblt")),
    ("ntgdigetpixel", Route::Gdi32("getpixel")),
    ("ntgdisetpixel", Route::Gdi32("setpixel")),
    ("ntgdiexttextoutw", Route::Gdi32("exttextoutw")),
    ("ntgdigettextmetricsw", Route::Gdi32("gettextmetricsw")),
    (
        "ntgdigettextextentexw",
        Route::Adapter(handle_get_text_extent_ex_w),
    ),
    ("ntgdigetdevicecaps", Route::Gdi32("getdevicecaps")),
    ("ntgdisavedc", Route::Adapter(handle_save_dc)),
    ("ntgdirestoredc", Route::Adapter(handle_restore_dc)),
    ("ntgdicreaterectrgn", Route::Gdi32("createrectrgn")),
    ("ntgdicombinergn", Route::Gdi32("combinergn")),
    ("ntgdiselectcliprgn", Route::Adapter(handle_select_clip_rgn)),
    ("ntgdigetstockobject", Route::Gdi32("getstockobject")),
    ("ntgdigetobjectw", Route::Gdi32("getobjectw")),
];

/// `NtGdiCreateDIBSection(HDC hdc, HANDLE section, DWORD offset, BITMAPINFO *bmi,
/// UINT usage, UINT header_size, UINT flags, …, void **bits)`
///
/// `CreateDIBSection(HDC, BITMAPINFO *, UINT usage, void **bits, HANDLE
/// section, DWORD offset)` appends the section and offset after the bits
/// pointer; the adapter moves them back and passes the descriptor and the
/// bits-out the gdi32 handler reads.
fn handle_create_di_b_section(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device_context = ctx.engine.read_rcx()?;
    let section = ctx.engine.read_rdx()?;
    let offset = ctx.engine.read_r8()?;
    let descriptor = ctx.engine.read_r9()?;
    let usage = arg(&mut *ctx.engine, 4)?;
    // `header_size` (5) and `flags` (6) describe the descriptor the host
    // already parses, and bit positions 7 are the `CreateDIBSection` section
    // arguments; the bits pointer is the ninth.
    let bits_out = arg(&mut *ctx.engine, 8)?;
    set_args(
        ctx,
        &[device_context, descriptor, usage, bits_out, section, offset],
    )?;
    forward_gdi32(ctx, "createdibsection")
}

/// `NtGdiGetTextExtentExW(HDC, WCHAR *text, INT count, INT max_extent,
/// INT *fit, INT *advances, SIZE *size, UINT flags)`
///
/// `GetTextExtentPoint32W(HDC, text, count, SIZE *)` measures the same string
/// through the same font engine, so the adapter moves the `SIZE *` into its
/// fourth argument. WIE's text engine has no max-extent truncation: the fit
/// count is reported as "every character fits", which is what the caller then
/// draws instead of ellipsizing. The per-character advance array is left
/// untouched — its callers pass NULL and measure the whole run.
fn handle_get_text_extent_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device_context = ctx.engine.read_rcx()?;
    let text = ctx.engine.read_rdx()?;
    let count = ctx.engine.read_r8()?;
    let fit_out = arg(&mut *ctx.engine, 4)?;
    let size_out = arg(&mut *ctx.engine, 6)?;
    if fit_out != 0 {
        let characters = u32::try_from(count & u64::from(u32::MAX)).unwrap_or(0);
        write_u32(&mut *ctx.engine, fit_out, characters)?;
    }
    set_args(ctx, &[device_context, text, count, size_out])?;
    forward_gdi32(ctx, "gettextextentpoint32w")
}

/// `NtGdiSaveDC(HDC)` — no DC save stack exists to push onto (see the module
/// docs), so this reports the first save level and traces.
fn handle_save_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device_context = ctx.engine.read_rcx()?;
    tracing::debug!(
        target: "wie_win32u",
        dc = format_args!("0x{device_context:#x}"),
        "NtGdiSaveDC accepted without a save stack"
    );
    ctx.finish(1)
}

/// `NtGdiRestoreDC(HDC, INT level)` — matches [`handle_save_dc`]: accepting the
/// restore is what keeps a paired save/restore balanced.
fn handle_restore_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device_context = ctx.engine.read_rcx()?;
    let level = ctx.engine.read_rdx()?;
    tracing::debug!(
        target: "wie_win32u",
        dc = format_args!("0x{device_context:#x}"),
        level,
        "NtGdiRestoreDC accepted without a save stack"
    );
    ctx.finish(1)
}

/// `NtGdiSelectClipRgn(HDC, HRGN)` — a DC has no clip region on this host, so
/// the call reports `NULLREGION` (the region became empty, i.e. nothing was
/// excluded) and leaves the drawing state alone.
fn handle_select_clip_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device_context = ctx.engine.read_rcx()?;
    let region = ctx.engine.read_rdx()?;
    tracing::debug!(
        target: "wie_win32u",
        dc = format_args!("0x{device_context:#x}"),
        region = format_args!("0x{region:#x}"),
        "NtGdiSelectClipRgn accepted without a clip region"
    );
    ctx.finish(1)
}
