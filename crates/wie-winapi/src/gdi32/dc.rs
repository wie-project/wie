//! DC state, clipping, transform and path exports.
//!
//! Chromium resolves these names through `__delayLoadHelper2` while it starts
//! up, so each one has to exist on `gdi32.dll` and answer plausibly. None of
//! them changes what WIE draws: there is no DC state stack, no clip region and
//! no world transform, so the getters report what a DC that was never
//! configured reports (no saved state, the whole surface as the clip box, the
//! identity transform) and the setters accept the change and return the value
//! Windows documents for it.

use anyhow::{Context, Result};

use crate::guest_layout::Rect;
use crate::guest_memory::{read_u32, with_typed_write};
use crate::handles::{Hbitmap, Hbrush, Hdc, Hfont, Hpen};
use crate::user32::low_i32;
use crate::win64_args::{ArgReg, arg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

use super::state::{DcKind, GdiObject, StockSelectKind, stock_select_kind, swap_colorref};
use super::{IRect, finish_after_discarding};

/// `SIMPLEREGION` (wingdi.h) — what every clip operation that reports a region
/// kind answers: WIE keeps no clip region, so a DC's clip is exactly the
/// rectangle its surface covers.
const SIMPLEREGION: u64 = 2;

/// `COLORONCOLOR` — the `SetStretchBltMode` value the screen driver's blits
/// use, and what a guest reads back when no mode has been tracked.
const COLORONCOLOR: u64 = 3;

/// `ALTERNATE` — the `SetPolyFillMode` default a fill has always used.
const ALTERNATE: u64 = 1;

/// `R2_COPYPEN` — the binary raster operation a default DC carries.
const R2_COPYPEN: u64 = 13;

/// `GM_COMPATIBLE` — the graphics-mode value that describes WIE's GDI.
const GM_COMPATIBLE: u64 = 1;

/// `AD_COUNTERCLOCKWISE` — the arc direction GDI starts with.
const AD_COUNTERCLOCKWISE: u64 = 1;

/// The `TRUE` every mutator in this module returns: GDI reports success, not
/// the new value.
const TRUE: u64 = 1;

// `GetObjectType`'s `OBJ_*` kinds (wingdi.h). Only the kinds WIE can answer
// appear here; a metafile or palette handle reports `0`.
const OBJ_PEN: u64 = 1;
const OBJ_BRUSH: u64 = 2;
const OBJ_DC: u64 = 3;
const OBJ_FONT: u64 = 6;
const OBJ_BITMAP: u64 = 7;
const OBJ_REGION: u64 = 8;
const OBJ_MEMDC: u64 = 10;

// ── DC state ────────────────────────────────────────────────────────────

/// Handles `GDI32.dll!SaveDC` — no DC state stack is kept, so the save always
/// reports the state id `1`.
pub fn handle_save_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!RestoreDC` — pairs with [`handle_save_dc`]: nothing was
/// saved, so nothing is restored and the call succeeds.
pub fn handle_restore_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, TRUE)
}

/// Handles `GDI32.dll!CancelDC` — the same "nothing pending" answer as
/// [`handle_restore_dc`].
pub fn handle_cancel_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!SetStretchBltMode` — accepted; reports
/// [`COLORONCOLOR`] in place of the untracked previous mode.
pub fn handle_set_stretch_blt_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, COLORONCOLOR)
}

/// Handles `GDI32.dll!SetPolyFillMode` — accepted; reports [`ALTERNATE`].
pub fn handle_set_poly_fill_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, ALTERNATE)
}

/// Handles `GDI32.dll!SetROP2` — accepted; reports [`R2_COPYPEN`].
pub fn handle_set_rop2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, R2_COPYPEN)
}

/// Handles `GDI32.dll!SetGraphicsMode` — accepted; reports [`GM_COMPATIBLE`].
pub fn handle_set_graphics_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, GM_COMPATIBLE)
}

/// Handles `GDI32.dll!SetArcDirection` — accepted; reports
/// [`AD_COUNTERCLOCKWISE`].
pub fn handle_set_arc_direction(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, AD_COUNTERCLOCKWISE)
}

/// Handles `GDI32.dll!SetMiterLimit` — accepted; the caller's `FLOAT*` keeps
/// the previous limit and the call reports success.
pub fn handle_set_miter_limit(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, TRUE)
}

/// Handles `GDI32.dll!SetDCBrushColor(HDC, COLORREF)`: the color of the stock
/// `DC_BRUSH`; answers the previous one.
pub fn handle_set_dc_brush_color(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let color = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetDCBrushColor")?;
    let new = swap_colorref(color);
    let old = std::mem::replace(&mut ctx.state.gdi_state().dc_brush_color, new);
    ctx.finish(u64::from(swap_colorref(old)))
}

/// Handles `GDI32.dll!SetDCPenColor(HDC, COLORREF)`: the color of the stock
/// `DC_PEN`; answers the previous one.
pub fn handle_set_dc_pen_color(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let color = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetDCPenColor")?;
    let new = swap_colorref(color);
    let old = std::mem::replace(&mut ctx.state.gdi_state().dc_pen_color, new);
    ctx.finish(u64::from(swap_colorref(old)))
}

/// Handles `GDI32.dll!SetBrushOrgEx` — writes the untracked origin as the
/// `(0, 0)` `POINT` the caller expects.
pub fn handle_set_brush_org_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _hdc = read_arg(engine, ArgReg::Rcx, "SetBrushOrgEx")?;
    let _x = read_arg(engine, ArgReg::Rdx, "SetBrushOrgEx")?;
    let _y = read_arg(engine, ArgReg::R8, "SetBrushOrgEx")?;
    let point_va = read_arg(engine, ArgReg::R9, "SetBrushOrgEx")?;
    write_point(engine, point_va, 0, 0, "SetBrushOrgEx")?;
    ctx.finish(TRUE)
}

/// Handles `GDI32.dll!GetCurrentObject` — the object of `object_type`
/// currently selected into the DC, or NULL when the DC tracks none.
///
/// Only the four kinds `SelectObject` records are answerable; a palette or a
/// path (also `OBJ_*` kinds) is never tracked, so it reports NULL just like an
/// unselected one.
pub fn handle_get_current_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GetCurrentObject")?;
    let object_type = read_arg(engine, ArgReg::Rdx, "GetCurrentObject")?;
    let selected = state.try_gdi_state().and_then(|gdi| {
        let dc = gdi.find_dc(Hdc::from(hdc))?;
        match object_type {
            OBJ_PEN => dc.selected_pen.map(Hpen::as_u64),
            OBJ_BRUSH => dc.selected_brush.map(Hbrush::as_u64),
            OBJ_BITMAP => dc.selected_bitmap.map(Hbitmap::as_u64),
            OBJ_FONT => dc.selected_font.map(Hfont::as_u64),
            _ => None,
        }
    });
    ctx.finish(selected.unwrap_or(0))
}

/// Handles `GDI32.dll!GetObjectType` — the `OBJ_*` kind of a handle, or `0`
/// for anything WIE does not track (a metafile, a palette, …).
pub fn handle_get_object_type(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = read_arg(engine, ArgReg::Rcx, "GetObjectType")?;
    let object_type = object_type_of(state, handle);
    ctx.finish(object_type)
}

/// The `OBJ_*` kind of `handle`: a DC (memory or device), a paint object from
/// the GDI record tables, a stock brush/pen, a region, or `0`.
fn object_type_of(state: &WinApiState, handle: u64) -> u64 {
    let Some(gdi) = state.try_gdi_state() else {
        return 0;
    };
    if let Some(dc) = gdi.find_dc(Hdc::from(handle)) {
        return match dc.kind {
            DcKind::Memory => OBJ_MEMDC,
            _ => OBJ_DC,
        };
    }
    // Stock objects live in the `0x6800_500x` FAKE range, which the record
    // tables' classify step decodes to `None`.
    if let Some(kind) = stock_select_kind(handle) {
        return match kind {
            StockSelectKind::Brush => OBJ_BRUSH,
            StockSelectKind::Pen => OBJ_PEN,
        };
    }
    match GdiObject::classify(handle, gdi) {
        Some(GdiObject::Dib(_)) => OBJ_BITMAP,
        Some(GdiObject::Brush(_)) => OBJ_BRUSH,
        Some(GdiObject::Pen(_)) => OBJ_PEN,
        Some(GdiObject::Font(_)) => OBJ_FONT,
        None if super::regions::is_region(handle) => OBJ_REGION,
        None => 0,
    }
}

// ── Clipping ────────────────────────────────────────────────────────────

/// Handles `GDI32.dll!GetClipBox` — writes the DC's surface extent as
/// `(0, 0, width, height)` and reports [`SIMPLEREGION`].
///
/// The surface is the bitmap selected into the DC when one is (a memory DC the
/// caller configured), else the session desktop.
pub fn handle_get_clip_box(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GetClipBox")?;
    let rect_va = read_arg(engine, ArgReg::Rdx, "GetClipBox")?;
    let (width, height) = clip_box_extent(state, Hdc::from(hdc));
    if rect_va != 0 {
        with_typed_write::<Rect, _, _>(engine, rect_va, |rect| {
            rect.left = 0;
            rect.top = 0;
            rect.right = width;
            rect.bottom = height;
            Ok(())
        })
        .context("failed to write the GetClipBox RECT")?;
    }
    ctx.finish(SIMPLEREGION)
}

/// The `(width, height)` of the DC's surface: its selected DIB, else the
/// desktop the session reports through `GetDeviceCaps`.
fn clip_box_extent(state: &WinApiState, hdc: Hdc) -> (i32, i32) {
    let extent = state.try_gdi_state().and_then(|gdi| {
        let dib = gdi.find_dib(gdi.find_dc(hdc)?.selected_bitmap?)?;
        // A negative height only says that the top row comes first.
        Some((dib.width, dib.height.saturating_abs()))
    });
    extent.unwrap_or((state.display.width, state.display.height))
}

/// Handles `GDI32.dll!GetClipRgn` — no clip region is stored, so the caller's
/// region is untouched and the answer is `0`.
pub fn handle_get_clip_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, 0)
}

/// Handles `GDI32.dll!SelectClipRgn` — accepted; the DC's clip stays the whole
/// surface, which is [`SIMPLEREGION`].
pub fn handle_select_clip_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, SIMPLEREGION)
}

/// Handles `GDI32.dll!IntersectClipRect` — accepted; the intersection with the
/// whole surface is still [`SIMPLEREGION`].
pub fn handle_intersect_clip_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 5, SIMPLEREGION)
}

/// Handles `GDI32.dll!EqualRgn` — regions are not compared, so the caller gets
/// the documented failure value `0` rather than a guess.
pub fn handle_equal_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, 0)
}

// ── World transform ─────────────────────────────────────────────────────

/// The `XFORM` of a DC whose transform was never changed: `eM11`, `eM12`,
/// `eM21`, `eM22`, `eDx`, `eDy` (wingdi.h order).
const IDENTITY_XFORM: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Handles `GDI32.dll!GetWorldTransform` — writes the identity `XFORM` and
/// reports success.
pub fn handle_get_world_transform(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _hdc = read_arg(engine, ArgReg::Rcx, "GetWorldTransform")?;
    let xform_va = read_arg(engine, ArgReg::Rdx, "GetWorldTransform")?;
    if xform_va != 0 {
        with_typed_write::<[f32; 6], _, _>(engine, xform_va, |xform| {
            *xform = IDENTITY_XFORM;
            Ok(())
        })
        .context("failed to write the GetWorldTransform XFORM")?;
    }
    ctx.finish(TRUE)
}

/// Handles `GDI32.dll!SetWorldTransform` — accepted; drawing ignores the
/// transform, so the DC keeps reporting the identity.
pub fn handle_set_world_transform(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, TRUE)
}

/// Handles `GDI32.dll!ModifyWorldTransform` — accepted, see
/// [`handle_set_world_transform`].
pub fn handle_modify_world_transform(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, TRUE)
}

// ── Paths and drawing ───────────────────────────────────────────────────

/// Handles `GDI32.dll!MoveToEx` — sets the current position and reports the
/// previous one.
pub fn handle_move_to_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let hdc = read_arg(engine, ArgReg::Rcx, "MoveToEx")?;
    let x = low_i32(read_arg(engine, ArgReg::Rdx, "MoveToEx")?, "MoveToEx x")?;
    let y = low_i32(read_arg(engine, ArgReg::R8, "MoveToEx")?, "MoveToEx y")?;
    let point_va = read_arg(engine, ArgReg::R9, "MoveToEx")?;
    let (old_x, old_y) = move_position(ctx.state, hdc, (x, y));
    write_point(engine, point_va, old_x, old_y, "MoveToEx")?;
    ctx.finish(TRUE)
}

/// Set the current position of a DC; returns the one it had.
pub(super) fn move_position(state: &mut WinApiState, hdc: u64, to: (i32, i32)) -> (i32, i32) {
    let dc = state.gdi_state().find_dc_mut(Hdc::from(hdc));
    dc.map_or((0, 0), |dc| std::mem::replace(&mut dc.position, to))
}

/// Handles `GDI32.dll!LineTo` on a window or a bitmap.
// shortcut: one pixel wide, solid and not on a printed page, until an installed
// app draws other lines.
pub fn handle_line_to(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "LineTo")?;
    let x = low_i32(read_arg(engine, ArgReg::Rdx, "LineTo")?, "LineTo x")?;
    let y = low_i32(read_arg(engine, ArgReg::R8, "LineTo")?, "LineTo y")?;
    let from = move_position(state, hdc, (x, y));
    let pen = state.gdi_state().find_dc(Hdc::from(hdc));
    let pen = pen.and_then(|dc| dc.selected_pen);
    let pen = pen.unwrap_or(Hpen::from(super::state::STOCK_BLACK_PEN_HANDLE));
    if let Some(color) = super::state::pen_color(state, pen) {
        for run in line_runs(from, (x, y)) {
            super::blit::fill_area(engine, state, hdc, run, color)?;
        }
    }
    ctx.finish(TRUE)
}

/// The pixels of a line as rectangles, without its last point, as GDI draws it.
pub(super) fn line_runs(from: (i32, i32), to: (i32, i32)) -> Vec<IRect> {
    // No surface is larger: a wild coordinate must not take forever.
    let near = |(x, y): (i32, i32)| {
        let limit = 32_767;
        (x.clamp(-limit, limit), y.clamp(-limit, limit))
    };
    let ((x0, y0), (x1, y1)) = (near(from), near(to));
    let (dx, dy) = (x1 - x0, y1 - y0);
    let steps = dx.abs().max(dy.abs());
    let at = |delta: i32, step: i32| {
        let (delta, step, steps) = (i64::from(delta), i64::from(step), i64::from(steps));
        // Rounded half away from zero, so that both directions agree.
        let twice = 2 * delta * step + delta.signum() * steps;
        i32::try_from(twice / (2 * steps)).unwrap_or(0)
    };
    let mut runs: Vec<IRect> = Vec::new();
    for step in 0..steps {
        let pixel = IRect::from_xywh(x0 + at(dx, step), y0 + at(dy, step), 1, 1);
        match runs.last_mut() {
            Some(run) if run.top == pixel.top && run.bottom == pixel.bottom => {
                run.left = run.left.min(pixel.left);
                run.right = run.right.max(pixel.right);
            }
            Some(run) if run.left == pixel.left && run.right == pixel.right => {
                run.top = run.top.min(pixel.top);
                run.bottom = run.bottom.max(pixel.bottom);
            }
            _ => runs.push(pixel),
        }
    }
    runs
}

/// Handles `GDI32.dll!PolyBezierTo` — accepted, see [`handle_line_to`].
pub fn handle_poly_bezier_to(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, TRUE)
}

/// Handles `GDI32.dll!BeginPath` — opens a path that is dropped when it is
/// consumed; reports success so the guest keeps drawing.
pub fn handle_begin_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!EndPath` — closes the (empty) path.
pub fn handle_end_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!CloseFigure` — accepted; no figure is recorded.
pub fn handle_close_figure(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!FillPath` — accepted; nothing is filled and nothing is
/// reported as pending.
pub fn handle_fill_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!StrokePath` — accepted, see [`handle_fill_path`].
pub fn handle_stroke_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!StrokeAndFillPath` — accepted, see [`handle_fill_path`].
pub fn handle_stroke_and_fill_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!WidenPath` — accepted; the path is unchanged.
pub fn handle_widen_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, TRUE)
}

/// Handles `GDI32.dll!SelectClipPath` — the same no-op clip acceptance as
/// [`handle_select_clip_rgn`].
pub fn handle_select_clip_path(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, TRUE)
}

/// Handles `GDI32.dll!ExtCreatePen` — allocates a pen from the `LOGBRUSH`
/// color, exactly like `CreatePen`.
///
/// `LOGBRUSH` (wingdi.h) is `UINT lbStyle` @0, `COLORREF lbColor` @4,
/// `ULONG_PTR lbHatch` @8. The style and the caller's dash array are not
/// retained, because strokes are not rasterised.
pub fn handle_ext_create_pen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _style = read_arg(engine, ArgReg::Rcx, "ExtCreatePen")?;
    let _width = read_arg(engine, ArgReg::Rdx, "ExtCreatePen")?;
    let log_brush_va = read_arg(engine, ArgReg::R8, "ExtCreatePen")?;
    let _dash_count = read_arg(engine, ArgReg::R9, "ExtCreatePen")?;
    let _dash_array = arg(engine, 4)?;
    let color = if log_brush_va == 0 {
        0
    } else {
        read_u32(engine, log_brush_va.saturating_add(4))
            .context("failed to read the ExtCreatePen LOGBRUSH color")?
    };
    let handle = state.gdi_state().alloc_pen(swap_colorref(color));
    tracing::debug!(handle = handle.as_u64(), color, "ExtCreatePen");
    ctx.finish(handle.as_u64())
}

/// Write the `POINT (x, y)` at `point_va`, or nothing for a NULL out-pointer.
fn write_point(
    engine: &mut dyn wie_cpu::CpuEngine,
    point_va: u64,
    x: i32,
    y: i32,
    api: &str,
) -> Result<()> {
    if point_va == 0 {
        return Ok(());
    }
    with_typed_write::<[i32; 2], _, _>(engine, point_va, |point| {
        *point = [x, y];
        Ok(())
    })
    .with_context(|| format!("failed to write the {api} POINT"))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_line_leaves_out_its_last_point() {
        let rect = |x, y, width, height| IRect::from_xywh(x, y, width, height);
        assert_eq!(line_runs((2, 3), (7, 3)), [rect(2, 3, 5, 1)]);
        assert_eq!(line_runs((2, 7), (2, 3)), [rect(2, 4, 1, 4)]);
        let diagonal = line_runs((0, 0), (3, 3));
        assert_eq!(
            diagonal,
            [rect(0, 0, 1, 1), rect(1, 1, 1, 1), rect(2, 2, 1, 1)]
        );
        assert!(line_runs((5, 5), (5, 5)).is_empty());
    }
    use crate::gdi32::state::{DibSection, STOCK_BLACK_PEN_HANDLE, STOCK_WHITE_BRUSH_HANDLE};
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// A guest scratch page inside the mapped test pages.
    const SCRATCH: u64 = 0x8000;
    const STACK_TOP: u64 = 0x100_FF00;

    /// Dispatch `handler` with register arguments `args` and return its RAX.
    fn call(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
        args: &[u64],
    ) -> u64 {
        engine
            .write_rcx(args.first().copied().unwrap_or(0))
            .expect("rcx");
        engine
            .write_rdx(args.get(1).copied().unwrap_or(0))
            .expect("rdx");
        engine
            .write_r8(args.get(2).copied().unwrap_or(0))
            .expect("r8");
        engine
            .write_r9(args.get(3).copied().unwrap_or(0))
            .expect("r9");
        engine.write_rsp(STACK_TOP).expect("rsp");
        handler(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("handler should succeed")
            .return_value
    }

    /// Read the `RECT (left, top, right, bottom)` at `address`.
    fn read_rect(engine: &mut IcedCpu, address: u64) -> (i32, i32, i32, i32) {
        let mut bytes = [0_u8; 16];
        engine.mem_read(address, &mut bytes).expect("read RECT");
        let mut fields = [0_i32; 4];
        for (index, slot) in fields.iter_mut().enumerate() {
            let start = index.saturating_mul(4);
            let mut word = [0_u8; 4];
            word.copy_from_slice(&bytes[start..start.saturating_add(4)]);
            *slot = i32::from_le_bytes(word);
        }
        let [left, top, right, bottom] = fields;
        (left, top, right, bottom)
    }

    /// Read `count` little-endian `f32`s at `address`.
    fn read_f32s(engine: &mut IcedCpu, address: u64, count: usize) -> Vec<f32> {
        let mut bytes = vec![0_u8; count.saturating_mul(4)];
        engine.mem_read(address, &mut bytes).expect("read f32s");
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| f32::from_le_bytes(*word))
            .collect()
    }

    /// `GetWorldTransform` reports the identity matrix — the transform of a DC
    /// whose transform was never changed.
    #[test]
    fn get_world_transform_is_the_identity() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_world_transform,
                &[0x6810_0000, SCRATCH]
            ),
            1,
            "GetWorldTransform succeeds"
        );
        assert_eq!(
            read_f32s(&mut engine, SCRATCH, 6),
            vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            "identity XFORM"
        );
        // A NULL FLOAT* is a legal probe: it must not fault.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_world_transform,
                &[0x6810_0000, 0]
            ),
            1
        );
    }

    /// `GetClipBox` reports the desktop as `(0, 0, width, height)` for a DC
    /// with no bitmap selected, and `SIMPLEREGION` for the kind.
    #[test]
    fn get_clip_box_reports_the_desktop_as_a_simple_region() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let (width, height) = (state.display.width, state.display.height);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_clip_box,
                &[0x6810_0000, SCRATCH]
            ),
            SIMPLEREGION,
            "GetClipBox reports a simple region"
        );
        assert_eq!(
            read_rect(&mut engine, SCRATCH),
            (0, 0, width, height),
            "clip box covers the desktop"
        );
    }

    /// `GetClipBox` with a bitmap selected reports that bitmap's extent, and a
    /// NULL `RECT*` is a legal probe.
    #[test]
    fn get_clip_box_prefers_the_selected_bitmap() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let bitmap = state.gdi_state().alloc_bitmap_handle();
        state.gdi_state().dibs.push(DibSection {
            handle: bitmap,
            width: 320,
            height: 200,
            bit_count: 32,
            stride: 1280,
            bits_va: 0,
            byte_len: 0,
            color_table: Vec::new(),
            device: false,
            view: 0,
        });
        let dc = state.gdi_state().alloc_dc(DcKind::Memory);
        if let Some(record) = state.gdi_state().find_dc_mut(dc) {
            record.selected_bitmap = Some(bitmap);
        }
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_clip_box,
                &[dc.as_u64(), SCRATCH]
            ),
            SIMPLEREGION
        );
        assert_eq!(
            read_rect(&mut engine, SCRATCH),
            (0, 0, 320, 200),
            "clip box is the selected bitmap"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_clip_box,
                &[dc.as_u64(), 0]
            ),
            SIMPLEREGION
        );
    }

    /// `SaveDC` / `RestoreDC` answer the fixed success pair a DC state stack
    /// would report, so a guest's save/restore bracket stays balanced.
    #[test]
    fn save_dc_and_restore_dc_report_success() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let hdc = 0x6810_0000;
        let saved = call(&mut engine, &mut state, handle_save_dc, &[hdc]);
        assert_eq!(saved, 1, "SaveDC reports the state id 1");
        assert_eq!(
            call(&mut engine, &mut state, handle_restore_dc, &[hdc, saved]),
            1,
            "RestoreDC accepts the id SaveDC handed out"
        );
        assert_eq!(
            call(&mut engine, &mut state, handle_cancel_dc, &[hdc]),
            1,
            "CancelDC has nothing pending and still succeeds"
        );
    }

    /// `GetObjectType` names the kind of every handle WIE tracks.
    #[test]
    fn get_object_type_names_tracked_handles() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let bitmap = state.gdi_state().alloc_bitmap_handle();
        let brush = state.gdi_state().alloc_brush(0);
        let pen = state.gdi_state().alloc_pen(0);
        let font = state
            .gdi_state()
            .alloc_font("Segoe UI".to_owned(), -16, 400, false, 0)
            .as_u64();
        let memory_dc = state.gdi_state().alloc_dc(DcKind::Memory);
        let screen_dc = state.gdi_state().alloc_dc(DcKind::Screen);
        for (handle, expected) in [
            (bitmap.as_u64(), OBJ_BITMAP),
            (brush.as_u64(), OBJ_BRUSH),
            (pen.as_u64(), OBJ_PEN),
            (font, OBJ_FONT),
            (memory_dc.as_u64(), OBJ_MEMDC),
            (screen_dc.as_u64(), OBJ_DC),
            (STOCK_WHITE_BRUSH_HANDLE, OBJ_BRUSH),
            (STOCK_BLACK_PEN_HANDLE, OBJ_PEN),
            (0xdead_0000, 0),
        ] {
            assert_eq!(
                call(&mut engine, &mut state, handle_get_object_type, &[handle]),
                expected,
                "GetObjectType({handle:#x})"
            );
        }
    }

    /// `GetCurrentObject` answers the object `SelectObject` recorded, and NULL
    /// for a kind the DC does not track.
    #[test]
    fn get_current_object_reports_the_selection() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let dc = state.gdi_state().alloc_dc(DcKind::Memory);
        let brush = state.gdi_state().alloc_brush(0);
        if let Some(record) = state.gdi_state().find_dc_mut(dc) {
            record.selected_brush = Some(brush);
        }
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_current_object,
                &[dc.as_u64(), OBJ_BRUSH]
            ),
            brush.as_u64(),
            "the recorded brush"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_current_object,
                &[dc.as_u64(), OBJ_FONT]
            ),
            0,
            "no font is selected"
        );
    }

    #[test]
    fn the_clip_box_of_a_top_down_bitmap_is_its_size() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let size = (30, -20);
        let bitmap =
            crate::gdi32::state::objects::new_bitmap(&mut engine, &mut state, size, 32, true)
                .expect("the heap has room");
        let gdi = state.gdi_state();
        let dc = gdi.alloc_dc(crate::gdi32::state::DcKind::Memory);
        gdi.find_dc_mut(dc).expect("DC").selected_bitmap = Some(bitmap.into());
        assert_eq!(clip_box_extent(&state, dc), (30, 20));
    }
}
