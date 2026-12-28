//! GDI32 region-object handlers — `CreateRectRgn` / `CreateRectRgnIndirect` /
//! `CreateEllipticRgn` / `CreatePolygonRgn` / `ExtCreateRegion` / `CombineRgn` /
//! `SetRectRgn` / `OffsetRgn` / `GetRgnBox` / `GetRegionData`, plus the two
//! queries `ddraw`'s clipper pairs with them (`GetRandomRgn`, `GetDCOrgEx`).
//!
//! Regions live in a process-global handle table (`0x5400_0000` base —
//! disjoint from the per-session GDI object bases 0x6810–0x6850 and from the
//! fake-VA stop range), mirroring the strtok `SAVE` static in
//! ucrt/string.rs. A region is a KISS axis-aligned rect set; the combine ops
//! do rect-list union / intersection / subtraction.
//!
//! Leak note: the dense `Gdi32DeleteObject` classifier only knows the 0x68xx
//! object bases, so `DeleteObject` on a region handle returns TRUE without
//! freeing the table entry (it lives in gdi32/state/mod.rs, which is outside
//! this milestone's editable files). Regions are a few rects each — the leak
//! is bounded by the session's region churn and is documented, not fixed.

use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::gdi32::blit::{IRect, intersect_rect, subtract_rect};
use crate::gdi32::state::DcKind;
use crate::guest_layout::Rect;
use crate::guest_memory::{
    checked_address, read_i32, read_u32, with_typed_read, with_typed_write, write_i32, write_u32,
};
use crate::handles::Hdc;
use crate::user32::low_i32;
use crate::win64_args::arg;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

/// Region handles start here — disjoint from every other GDI handle range.
const REGION_HANDLE_BASE: u64 = 0x5400_0000;

/// `CombineRgn` region-kind return codes (wingdi.h).
const NULLREGION: i32 = 1;
const SIMPLEREGION: i32 = 2;
const COMPLEXREGION: i32 = 3;
/// `ERROR` is the failure code for both `CombineRgn` and `GetRgnBox`.
const ERROR: u64 = 0;

/// `CombineRgn` `fnMode` codes (wingdi.h).
const RGN_AND: u32 = 1;
const RGN_OR: u32 = 2;
const RGN_XOR: u32 = 3;
const RGN_DIFF: u32 = 4;
const RGN_COPY: u32 = 5;

/// Cap on `CreatePolygonRgn` points / scan-line counts so a hostile guest
/// cannot drive a huge host loop (real regions are small).
const MAX_POLYGON_POINTS: u32 = 4096;

/// One region: a set of axis-aligned rects (exclusive right/bottom edges).
#[derive(Debug, Clone, Default)]
struct RegionData {
    rects: Vec<IRect>,
}

/// The process-global region table: bump handle counter + (handle, region)
/// pairs. Linear scan is fine — real programs hold a handful of regions.
struct RegionTable {
    next_handle: u64,
    regions: Vec<(u64, RegionData)>,
}

static REGIONS: Mutex<RegionTable> = Mutex::new(RegionTable {
    next_handle: REGION_HANDLE_BASE,
    regions: Vec::new(),
});

/// Lock the region table, surviving poisoning (the poison is a panic in
/// another thread, never a corrupt table).
fn lock_regions() -> std::sync::MutexGuard<'static, RegionTable> {
    REGIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The region-kind code for a rect list (what `CombineRgn` returns).
#[must_use]
fn region_kind(rects: &[IRect]) -> i32 {
    match rects.len() {
        0 => NULLREGION,
        1 => SIMPLEREGION,
        _ => COMPLEXREGION,
    }
}

/// The bounding box of a rect list — `(left, top, right, bottom)`, or `None`
/// for an empty region.
#[must_use]
fn bounding_box(rects: &[IRect]) -> Option<(i32, i32, i32, i32)> {
    let mut left = i32::MAX;
    let mut top = i32::MAX;
    let mut right = i32::MIN;
    let mut bottom = i32::MIN;
    for rect in rects {
        left = left.min(rect.left);
        top = top.min(rect.top);
        right = right.max(rect.right);
        bottom = bottom.max(rect.bottom);
    }
    (left < right && top < bottom).then_some((left, top, right, bottom))
}

/// Rect-list AND: the pairwise intersections of A and B (the standard region
/// intersection formula; overlapping pieces may remain, which is fine for the
/// bounding box `GetRgnBox` reports).
#[must_use]
fn and_lists(a_rects: &[IRect], b_rects: &[IRect]) -> Vec<IRect> {
    let mut out = Vec::new();
    for rect_a in a_rects {
        for rect_b in b_rects {
            let hit = intersect_rect(*rect_a, *rect_b);
            if hit.width() > 0 && hit.height() > 0 {
                out.push(hit);
            }
        }
    }
    out
}

/// Rect-list OR: A followed by B (KISS — overlapping pieces are kept; the
/// bounding box stays exact, which is all `GetRgnBox` needs).
#[must_use]
fn or_lists(a_rects: &[IRect], b_rects: &[IRect]) -> Vec<IRect> {
    let mut out = Vec::with_capacity(a_rects.len().saturating_add(b_rects.len()));
    out.extend_from_slice(a_rects);
    out.extend_from_slice(b_rects);
    out
}

/// Rect-list DIFF: A with each B rect subtracted (exact decomposition).
#[must_use]
fn diff_lists(a_rects: &[IRect], b_rects: &[IRect]) -> Vec<IRect> {
    let mut out = a_rects.to_vec();
    for rect_b in b_rects {
        out = subtract_rect(out, *rect_b);
    }
    out
}

/// A single rect (or an empty region when it is degenerate) — the shared body
/// of `CreateRectRgn` / `CreateEllipticRgn` / `SetRectRgn`.
fn single_rect_region(left: i32, top: i32, right: i32, bottom: i32) -> RegionData {
    let rects = if left < right && top < bottom {
        vec![IRect {
            left,
            top,
            right,
            bottom,
        }]
    } else {
        Vec::new()
    };
    RegionData { rects }
}

/// Allocate a handle and insert `region`, returning the handle (0 on
/// counter overflow).
fn insert_region(table: &mut RegionTable, region: RegionData) -> u64 {
    let handle = table.next_handle;
    table.next_handle = table.next_handle.wrapping_add(1);
    if handle == 0 {
        return 0;
    }
    table.regions.push((handle, region));
    handle
}

/// True when `handle` names a live region — what `GetObjectType` answers
/// `OBJ_REGION` for.
#[must_use]
pub(crate) fn is_region(handle: u64) -> bool {
    lock_regions()
        .regions
        .iter()
        .any(|(existing, _)| *existing == handle)
}

/// Handles `GDI32.dll!CreateRectRgn` — a region holding one rect.
pub fn handle_create_rect_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let left = low_i32(
        read_arg(engine, ArgReg::Rcx, "CreateRectRgn")?,
        "CreateRectRgn left",
    )?;
    let top = low_i32(
        read_arg(engine, ArgReg::Rdx, "CreateRectRgn")?,
        "CreateRectRgn top",
    )?;
    let right = low_i32(
        read_arg(engine, ArgReg::R8, "CreateRectRgn")?,
        "CreateRectRgn right",
    )?;
    let bottom = low_i32(
        read_arg(engine, ArgReg::R9, "CreateRectRgn")?,
        "CreateRectRgn bottom",
    )?;

    let handle = {
        let mut table = lock_regions();
        insert_region(&mut table, single_rect_region(left, top, right, bottom))
    };
    ctx.finish(handle)
}

/// Handles `GDI32.dll!CreateEllipticRgn` — KISS: the bounding rect.
///
/// The ellipse itself is not rasterized (regions only feed `GetRgnBox` /
/// `CombineRgn` for this milestone), so the axis-aligned bounding box is a
/// documented approximation of the true ellipse.
pub fn handle_create_elliptic_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let left = low_i32(
        read_arg(engine, ArgReg::Rcx, "CreateEllipticRgn")?,
        "CreateEllipticRgn left",
    )?;
    let top = low_i32(
        read_arg(engine, ArgReg::Rdx, "CreateEllipticRgn")?,
        "CreateEllipticRgn top",
    )?;
    let right = low_i32(
        read_arg(engine, ArgReg::R8, "CreateEllipticRgn")?,
        "CreateEllipticRgn right",
    )?;
    let bottom = low_i32(
        read_arg(engine, ArgReg::R9, "CreateEllipticRgn")?,
        "CreateEllipticRgn bottom",
    )?;

    let handle = {
        let mut table = lock_regions();
        insert_region(&mut table, single_rect_region(left, top, right, bottom))
    };
    ctx.finish(handle)
}

/// Handles `GDI32.dll!CreatePolygonRgn` — KISS: the points' bounding box.
///
/// `HRGN CreatePolygonRgn(const POINT *ppt, int cPoints, int fnPolyFillMode)`
/// — reads `cPoints` `POINT`s (8 bytes each: `LONG x` @0, `LONG y` @4) and
/// builds the single rect that encloses them (a documented approximation of
/// the true polygon).
pub fn handle_create_polygon_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let ppt = read_arg(engine, ArgReg::Rcx, "CreatePolygonRgn")?;
    let c_points = low_i32(
        read_arg(engine, ArgReg::Rdx, "CreatePolygonRgn")?,
        "CreatePolygonRgn cPoints",
    )?;
    let _fill_mode = read_arg(engine, ArgReg::R8, "CreatePolygonRgn")?;

    if ppt == 0 || c_points <= 0 {
        return ctx.finish(0);
    }
    let point_count = u32::try_from(c_points).unwrap_or(0).min(MAX_POLYGON_POINTS);

    let mut left = i32::MAX;
    let mut top = i32::MAX;
    let mut right = i32::MIN;
    let mut bottom = i32::MIN;
    for i in 0..point_count {
        let point_va = checked_address(
            ppt,
            u64::from(i).saturating_mul(8),
            "CreatePolygonRgn POINT",
        );
        let x = read_i32(engine, checked_address(point_va, 0, "POINT.x"))
            .context("failed to read CreatePolygonRgn POINT.x")?;
        let y = read_i32(engine, checked_address(point_va, 4, "POINT.y"))
            .context("failed to read CreatePolygonRgn POINT.y")?;
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
    }

    let handle = {
        let mut table = lock_regions();
        insert_region(&mut table, single_rect_region(left, top, right, bottom))
    };
    ctx.finish(handle)
}

/// Handles `GDI32.dll!CombineRgn` — compute a region-mode result into the
/// destination region.
///
/// `int CombineRgn(HRGN hrgnDst, HRGN hrgnSrc1, HRGN hrgnSrc2, int fnMode)`.
/// KISS rect-list semantics: `RGN_AND` intersects the lists, `RGN_OR` unions
/// (concatenates), `RGN_DIFF` subtracts src2 from src1, `RGN_XOR` is the
/// union of the two one-way differences, `RGN_COPY` copies src1. Returns
/// NULLREGION / SIMPLEREGION / COMPLEXREGION, or ERROR (0) for an unknown
/// mode or an unknown destination.
pub fn handle_combine_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let hrgn_dst = read_arg(engine, ArgReg::Rcx, "CombineRgn")?;
    let hrgn_src1 = read_arg(engine, ArgReg::Rdx, "CombineRgn")?;
    let hrgn_src2 = read_arg(engine, ArgReg::R8, "CombineRgn")?;
    let fn_mode_raw = read_arg(engine, ArgReg::R9, "CombineRgn")?;
    let fn_mode = u32::try_from(fn_mode_raw & u64::from(u32::MAX)).unwrap_or(0);

    let mut table = lock_regions();
    // Clone both source rect lists so the destination can borrow the table
    // mutably afterwards.
    let Some(src1) = table
        .regions
        .iter()
        .find(|(handle, _)| *handle == hrgn_src1)
        .map(|(_, region)| region.rects.clone())
    else {
        tracing::debug!(hrgn_src1, "CombineRgn: unknown source region");
        return ctx.finish(ERROR);
    };
    let src2 = table
        .regions
        .iter()
        .find(|(handle, _)| *handle == hrgn_src2)
        .map(|(_, region)| region.rects.clone())
        .unwrap_or_default();

    let result = match fn_mode {
        RGN_AND => and_lists(&src1, &src2),
        RGN_OR => or_lists(&src1, &src2),
        RGN_XOR => {
            let mut out = diff_lists(&src1, &src2);
            out.append(&mut diff_lists(&src2, &src1));
            out
        }
        RGN_DIFF => diff_lists(&src1, &src2),
        RGN_COPY => src1,
        _ => {
            tracing::debug!(fn_mode, "CombineRgn: unknown mode");
            return ctx.finish(ERROR);
        }
    };
    let kind = region_kind(&result);
    let Some(dst) = table
        .regions
        .iter_mut()
        .find(|(handle, _)| *handle == hrgn_dst)
        .map(|(_, region)| region)
    else {
        tracing::debug!(hrgn_dst, "CombineRgn: unknown destination region");
        return ctx.finish(ERROR);
    };
    dst.rects = result;
    ctx.finish(u64::try_from(kind).unwrap_or(0))
}

/// Handles `GDI32.dll!SetRectRgn` — replace a region's contents with one
/// rect.
///
/// `BOOL SetRectRgn(HRGN hrgn, int left, int top, int right, int bottom)` —
/// 5 args, `bottom` at `[rsp+0x28]`. Returns TRUE (1), or FALSE (0) for an
/// unknown region.
pub fn handle_set_rect_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let hrgn = read_arg(engine, ArgReg::Rcx, "SetRectRgn")?;
    let left = low_i32(
        read_arg(engine, ArgReg::Rdx, "SetRectRgn")?,
        "SetRectRgn left",
    )?;
    let top = low_i32(
        read_arg(engine, ArgReg::R8, "SetRectRgn")?,
        "SetRectRgn top",
    )?;
    let right = low_i32(
        read_arg(engine, ArgReg::R9, "SetRectRgn")?,
        "SetRectRgn right",
    )?;
    let bottom = low_i32(arg(engine, 4)?, "SetRectRgn bottom")
        .context("failed to read SetRectRgn bottom")?;

    let mut table = lock_regions();
    match table.regions.iter_mut().find(|(handle, _)| *handle == hrgn) {
        Some((_, region)) => {
            region.rects = single_rect_region(left, top, right, bottom).rects;
            ctx.finish(1)
        }
        None => ctx.finish(0),
    }
}

/// Handles `GDI32.dll!GetRgnBox` — the region's bounding rect.
///
/// `int GetRgnBox(HRGN hrgn, LPRECT lprc)` — writes the 16-byte `RECT`
/// (`left` @0, `top` @4, `right` @8, `bottom` @12) and returns 1 on success,
/// 0 for an unknown or empty region. (Real GDI distinguishes the region's
/// complexity class here; KISS collapses it to 1 as the milestone specifies.)
pub fn handle_get_rgn_box(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let hrgn = read_arg(engine, ArgReg::Rcx, "GetRgnBox")?;
    let lprc = read_arg(engine, ArgReg::Rdx, "GetRgnBox")?;
    if lprc == 0 {
        return ctx.finish(ERROR);
    }

    let boxed = {
        let table = lock_regions();
        table
            .regions
            .iter()
            .find(|(handle, _)| *handle == hrgn)
            .and_then(|(_, region)| bounding_box(&region.rects))
    };
    let Some((left, top, right, bottom)) = boxed else {
        return ctx.finish(ERROR);
    };

    with_typed_write::<Rect, _, _>(engine, lprc, |rect| {
        rect.left = left;
        rect.top = top;
        rect.right = right;
        rect.bottom = bottom;
        Ok(())
    })
    .context("failed to write GetRgnBox RECT")?;
    ctx.finish(1)
}

// ── Region round-trips (ddraw's clipper path) ────────────────────────────

/// `GetRandomRgn`'s "the DC's clip region" code (`iNum`), from wingdi.h.
const CLIPRGN: u32 = 1;
/// `GetRandomRgn`'s "the DC's system region" code. Not in wingdi.h: it is the
/// documented-but-unlisted `SYSRGN` value every Win32 header spells 4.
const SYSRGN: u32 = 4;
/// Wine's `NTGDI_RGN_*` extension bits that OR into `iNum`; masked off before
/// the code is compared.
const RGN_CODE_MASK: u32 = 0x3FFF_FFFF;

/// `RGNDATAHEADER` — 32 bytes, with the bounding RECT last.
const RGNDATAHEADER_BYTE_LEN: u32 = 32;
/// `RGNDATAHEADER::dwSize`
const RGNDATAHEADER_SIZE: u64 = 0;
/// `RGNDATAHEADER::iType`
const RGNDATAHEADER_TYPE: u64 = 4;
/// `RGNDATAHEADER::nCount`
const RGNDATAHEADER_COUNT: u64 = 8;
/// `RGNDATAHEADER::nRgnSize`
const RGNDATAHEADER_RGN_SIZE: u64 = 12;
/// `RGNDATAHEADER::rcBound`
const RGNDATAHEADER_BOUNDS: u64 = 16;
/// `RDH_RECTANGLES` — the only region-data format there is.
const RDH_RECTANGLES: u32 = 1;

/// `XFORM` — six `FLOAT`s (`eM11 eM12 eM21 eM22 eDx eDy`), 24 bytes.
const XFORM_BYTE_LEN: u64 = 24;

/// Cap on the rects one `ExtCreateRegion` may describe, so a hostile `nCount`
/// cannot drive a huge host loop. Real clip lists are far smaller.
const MAX_REGION_DATA_RECTS: u32 = 4096;

/// Read the `RECT` at `rect_va` as `(left, top, right, bottom)`.
fn read_rect(
    engine: &mut dyn wie_cpu::CpuEngine,
    rect_va: u64,
    api_name: &str,
) -> Result<(i32, i32, i32, i32)> {
    with_typed_read::<Rect, _, _>(engine, rect_va, |rect| {
        Ok((rect.left, rect.top, rect.right, rect.bottom))
    })
    .with_context(|| format!("failed to read {api_name} RECT"))
}

/// Handles `GDI32.dll!CreateRectRgnIndirect` — a region holding the `RECT` at
/// `lprect`.
///
/// `HRGN CreateRectRgnIndirect(const RECT *lprect)` — NULL or degenerate input
/// yields the empty region Windows produces, not a NULL handle.
pub fn handle_create_rect_rgn_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "CreateRectRgnIndirect")?;
    if rect_va == 0 {
        return ctx.finish(0);
    }
    let (left, top, right, bottom) = read_rect(engine, rect_va, "CreateRectRgnIndirect")?;
    let handle = {
        let mut table = lock_regions();
        insert_region(&mut table, single_rect_region(left, top, right, bottom))
    };
    ctx.finish(handle)
}

/// Handles `GDI32.dll!ExtCreateRegion` — a region rebuilt from `RGNDATA`.
///
/// `HRGN ExtCreateRegion(const XFORM *lpx, DWORD nCount, const RGNDATA *lpData)`
/// — `GetRegionData`'s inverse. The header must be a full
/// `RGNDATAHEADER` (`dwSize` 32); a non-NULL `lpx` is applied to each rect's two
/// corners and the axis-aligned span of the result is kept, the same KISS
/// bounding-box treatment `CreateEllipticRgn` gives a shape this rect-list
/// model cannot represent.
pub fn handle_ext_create_region(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let xform_va = read_arg(engine, ArgReg::Rcx, "ExtCreateRegion")?;
    let _count = read_arg(engine, ArgReg::Rdx, "ExtCreateRegion")?;
    let data_va = read_arg(engine, ArgReg::R8, "ExtCreateRegion")?;
    if data_va == 0 {
        return ctx.finish(0);
    }
    let header_size = read_u32(
        engine,
        checked_address(data_va, RGNDATAHEADER_SIZE, "dwSize"),
    )
    .context("failed to read RGNDATAHEADER::dwSize")?;
    if header_size < RGNDATAHEADER_BYTE_LEN {
        return ctx.finish(0);
    }
    let region_type = read_u32(
        engine,
        checked_address(data_va, RGNDATAHEADER_TYPE, "iType"),
    )
    .context("failed to read RGNDATAHEADER::iType")?;
    if region_type != RDH_RECTANGLES {
        tracing::debug!(region_type, "ExtCreateRegion: unsupported RGNDATA type");
        return ctx.finish(0);
    }
    let rect_count = read_u32(
        engine,
        checked_address(data_va, RGNDATAHEADER_COUNT, "nCount"),
    )
    .context("failed to read RGNDATAHEADER::nCount")?
    .min(MAX_REGION_DATA_RECTS);

    let xform = if xform_va == 0 {
        None
    } else {
        Some(read_xform(engine, xform_va)?)
    };

    let mut rects = Vec::new();
    let buffer_va = checked_address(data_va, u64::from(header_size), "RGNDATA::Buffer");
    for index in 0..u64::from(rect_count) {
        let rect_va = checked_address(buffer_va, index.saturating_mul(16), "RGNDATA rect");
        let (left, top, right, bottom) = read_rect(engine, rect_va, "ExtCreateRegion")?;
        let Some(rect) = transform_rect(xform, left, top, right, bottom) else {
            continue;
        };
        if rect.width() > 0 && rect.height() > 0 {
            rects.push(rect);
        }
    }

    let handle = {
        let mut table = lock_regions();
        insert_region(&mut table, RegionData { rects })
    };
    ctx.finish(handle)
}

/// An `XFORM`'s six floats, in wingdi.h field order.
type Xform = [f32; 6];

/// Read the `XFORM` at `xform_va`.
fn read_xform(engine: &mut dyn wie_cpu::CpuEngine, xform_va: u64) -> Result<Xform> {
    let mut bytes = [0_u8; XFORM_BYTE_LEN as usize];
    crate::guest_memory::read_bytes(engine, xform_va, &mut bytes)
        .context("failed to read ExtCreateRegion XFORM")?;
    let mut xform = [0.0_f32; 6];
    for (index, slot) in xform.iter_mut().enumerate() {
        let start = index.saturating_mul(4);
        let mut word = [0_u8; 4];
        word.copy_from_slice(&bytes[start..start + 4]);
        *slot = f32::from_le_bytes(word);
    }
    Ok(xform)
}

/// Map a rect through `xform` (identity when there is none) and return its
/// axis-aligned span, or `None` for a non-finite result.
fn transform_rect(
    xform: Option<Xform>,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<IRect> {
    let Some([m11, m12, m21, m22, dx, dy]) = xform else {
        return Some(IRect {
            left,
            top,
            right,
            bottom,
        });
    };
    let mut corners = [(left, top), (right, bottom)];
    for corner in &mut corners {
        let x = corner.0 as f32;
        let y = corner.1 as f32;
        let mapped_x = x * m11 + y * m21 + dx;
        let mapped_y = x * m12 + y * m22 + dy;
        if !mapped_x.is_finite() || !mapped_y.is_finite() {
            return None;
        }
        // Round half away from zero, the GDI world-transform rule, then clamp:
        // a finite f32 beyond i32's range would saturate anyway.
        let rounded_x = (mapped_x + 0.5 * mapped_x.signum()) as i32;
        let rounded_y = (mapped_y + 0.5 * mapped_y.signum()) as i32;
        *corner = (rounded_x, rounded_y);
    }
    Some(IRect {
        left: corners[0].0.min(corners[1].0),
        top: corners[0].1.min(corners[1].1),
        right: corners[0].0.max(corners[1].0),
        bottom: corners[0].1.max(corners[1].1),
    })
}

/// Handles `GDI32.dll!OffsetRgn` — move every rect of a region.
///
/// `int OffsetRgn(HRGN hrgn, int x, int y)` — returns the region's resulting
/// complexity class (NULLREGION / SIMPLEREGION / COMPLEXREGION), or ERROR (0)
/// for an unknown region.
pub fn handle_offset_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let hrgn = read_arg(engine, ArgReg::Rcx, "OffsetRgn")?;
    let x = low_i32(read_arg(engine, ArgReg::Rdx, "OffsetRgn")?, "OffsetRgn x")?;
    let y = low_i32(read_arg(engine, ArgReg::R8, "OffsetRgn")?, "OffsetRgn y")?;

    let mut table = lock_regions();
    let Some((_, region)) = table.regions.iter_mut().find(|(handle, _)| *handle == hrgn) else {
        return ctx.finish(ERROR);
    };
    for rect in &mut region.rects {
        rect.left = rect.left.saturating_add(x);
        rect.right = rect.right.saturating_add(x);
        rect.top = rect.top.saturating_add(y);
        rect.bottom = rect.bottom.saturating_add(y);
    }
    let kind = region_kind(&region.rects);
    ctx.finish(u64::try_from(kind).unwrap_or(0))
}

/// Handles `GDI32.dll!PtInRegion(HRGN, int x, int y)`.
pub fn handle_pt_in_region(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let region = arg(ctx.engine, 0)?;
    let x = low_i32(arg(ctx.engine, 1)?, "PtInRegion x")?;
    let y = low_i32(arg(ctx.engine, 2)?, "PtInRegion y")?;
    meets(ctx, region, IRect::from_xywh(x, y, 1, 1))
}

/// Handles `GDI32.dll!RectInRegion(HRGN, const RECT *)`: whether any part of the
/// rectangle is in the region.
pub fn handle_rect_in_region(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let region = arg(ctx.engine, 0)?;
    let rect_va = arg(ctx.engine, 1)?;
    let mut side = |offset| read_i32(ctx.engine, checked_address(rect_va, offset, "RECT"));
    let area = IRect {
        left: side(0)?,
        top: side(4)?,
        right: side(8)?,
        bottom: side(12)?,
    };
    meets(ctx, region, area)
}

/// A new region of these rectangles.
pub(super) fn new_region(rects: Vec<IRect>) -> u64 {
    insert_region(&mut lock_regions(), RegionData { rects })
}

/// Fill the part of `(HDC, HRGN, HBRUSH)` that `part` picks of the region.
fn fill_part(
    ctx: &mut HandlerContext<'_>,
    part: impl FnOnce(Vec<IRect>) -> Vec<IRect>,
) -> Result<WinApiHandlerResult> {
    let hdc = arg(ctx.engine, 0)?;
    let region = arg(ctx.engine, 1)?;
    let brush = arg(ctx.engine, 2)?;
    let rects = {
        let table = lock_regions();
        let found = table.regions.iter().find(|(handle, _)| *handle == region);
        found.map(|(_, region)| region.rects.clone())
    };
    let Some(rects) = rects else {
        return ctx.finish(0);
    };
    if let Some(color) = super::state::brush_color(ctx.state, brush.into()) {
        for rect in part(rects) {
            let _drawn = super::blit::fill_area(ctx.engine, ctx.state, hdc, rect, color)?;
        }
    }
    ctx.finish(1)
}

/// Handles `GDI32.dll!FillRgn(HDC, HRGN, HBRUSH)`.
pub(super) fn fill_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    fill_part(ctx, |rects| rects)
}

/// Handles `GDI32.dll!FrameRgn(HDC, HRGN, HBRUSH, int width, int height)`: the
/// points that leave the region when moved that far.
pub(super) fn frame_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let width = low_i32(arg(ctx.engine, 3)?, "FrameRgn width")?;
    let height = low_i32(arg(ctx.engine, 4)?, "FrameRgn height")?;
    fill_part(ctx, |rects| {
        let moved = |x: i32, y: i32| -> Vec<IRect> {
            let moved = rects.iter().map(|rect| {
                let (left, top) = (rect.left.saturating_add(x), rect.top.saturating_add(y));
                IRect::from_xywh(left, top, rect.width(), rect.height())
            });
            moved.collect()
        };
        let sides = [(width, 0), (-width, 0), (0, height), (0, -height)];
        let inside = sides.into_iter().fold(rects.clone(), |inside, (x, y)| {
            and_lists(&inside, &moved(x, y))
        });
        diff_lists(&rects, &inside)
    })
}

/// Make `region` the area of a client this large, and answer its kind.
pub(crate) fn set_region(region: u64, width: i32, height: i32) -> u64 {
    let mut table = lock_regions();
    let found = table
        .regions
        .iter_mut()
        .find(|(handle, _)| *handle == region);
    let Some((_, region)) = found else {
        return ERROR;
    };
    *region = single_rect_region(0, 0, width, height);
    u64::try_from(region_kind(&region.rects)).unwrap_or(ERROR)
}

fn meets(ctx: &mut HandlerContext<'_>, region: u64, area: IRect) -> Result<WinApiHandlerResult> {
    let table = lock_regions();
    let found = table.regions.iter().find(|(handle, _)| *handle == region);
    let meets = found.is_some_and(|(_, region)| !and_lists(&region.rects, &[area]).is_empty());
    drop(table);
    ctx.finish(u64::from(meets))
}

/// Handles `GDI32.dll!GetRegionData` — the region as `RGNDATA`.
///
/// `DWORD GetRegionData(HRGN hrgn, DWORD dwCount, LPRGNDATA lpRgnData)` — with
/// a NULL buffer the answer is the byte count the region needs; with a buffer
/// too small it is 0 (Wine's rule, and Windows' for a non-NULL buffer); with a
/// big enough buffer it is the bytes written: a 32-byte `RGNDATAHEADER` (size,
/// `RDH_RECTANGLES`, the rect count, the rect bytes, the bounding box) followed
/// by that many `RECT`s.
pub fn handle_get_region_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let hrgn = read_arg(engine, ArgReg::Rcx, "GetRegionData")?;
    let capacity = read_arg(engine, ArgReg::Rdx, "GetRegionData")?;
    let buffer_va = read_arg(engine, ArgReg::R8, "GetRegionData")?;

    let (rects, bounds) = {
        let table = lock_regions();
        let Some((_, region)) = table.regions.iter().find(|(handle, _)| *handle == hrgn) else {
            return ctx.finish(0);
        };
        (region.rects.clone(), bounding_box(&region.rects))
    };
    let rect_bytes = u64::try_from(rects.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(16);
    let required = u64::from(RGNDATAHEADER_BYTE_LEN).saturating_add(rect_bytes);
    if buffer_va == 0 {
        return ctx.finish(required);
    }
    if capacity < required {
        return ctx.finish(0);
    }

    write_u32(
        engine,
        checked_address(buffer_va, RGNDATAHEADER_SIZE, "RGNDATAHEADER::dwSize"),
        RGNDATAHEADER_BYTE_LEN,
    )?;
    write_u32(
        engine,
        checked_address(buffer_va, RGNDATAHEADER_TYPE, "RGNDATAHEADER::iType"),
        RDH_RECTANGLES,
    )?;
    write_u32(
        engine,
        checked_address(buffer_va, RGNDATAHEADER_COUNT, "RGNDATAHEADER::nCount"),
        u32::try_from(rects.len()).unwrap_or(u32::MAX),
    )?;
    write_u32(
        engine,
        checked_address(buffer_va, RGNDATAHEADER_RGN_SIZE, "RGNDATAHEADER::nRgnSize"),
        u32::try_from(rect_bytes).unwrap_or(u32::MAX),
    )?;
    let (left, top, right, bottom) = bounds.unwrap_or((0, 0, 0, 0));
    with_typed_write::<Rect, _, _>(
        engine,
        checked_address(buffer_va, RGNDATAHEADER_BOUNDS, "RGNDATAHEADER::rcBound"),
        |rect| {
            rect.left = left;
            rect.top = top;
            rect.right = right;
            rect.bottom = bottom;
            Ok(())
        },
    )
    .context("failed to write GetRegionData rcBound")?;
    for (index, rect) in rects.iter().enumerate() {
        let rect_va = checked_address(
            buffer_va,
            u64::from(RGNDATAHEADER_BYTE_LEN)
                .saturating_add(u64::try_from(index).unwrap_or(u64::MAX).saturating_mul(16)),
            "RGNDATA::Buffer rect",
        );
        with_typed_write::<Rect, _, _>(engine, rect_va, |write| {
            write.left = rect.left;
            write.top = rect.top;
            write.right = rect.right;
            write.bottom = rect.bottom;
            Ok(())
        })
        .context("failed to write GetRegionData RECT")?;
    }
    ctx.finish(required)
}

/// The rects `GetRandomRgn` reports as a DC's system region.
///
/// A window DC's system region is the window's visible area in **screen**
/// coordinates (Wine copies the visible region and offsets it by the window's
/// screen position); every windowless DC has no screen footprint, so its system
/// region is the whole display — the same desktop `GetSystemMetrics` and
/// `GetDeviceCaps` report.
fn system_region_rects(
    state: &mut crate::WinApiState,
    kind: DcKind,
    display: crate::DisplayMetrics,
) -> Vec<IRect> {
    let display_rect = IRect {
        left: 0,
        top: 0,
        right: display.width,
        bottom: display.height,
    };
    let DcKind::Window(window) = kind else {
        return vec![display_rect];
    };
    let Some(record) = crate::user32::window::find_window(state, window.as_u64()) else {
        return Vec::new();
    };
    let (left, top, width, height, visible) = (
        record.x,
        record.y,
        record.width,
        record.height,
        record.visible,
    );
    if !visible {
        // A hidden window exposes nothing, which is what Windows reports for a
        // window that is not on screen.
        return Vec::new();
    }
    let window_rect = IRect {
        left,
        top,
        right: left.saturating_add(width),
        bottom: top.saturating_add(height),
    };
    let clipped = intersect_rect(window_rect, display_rect);
    if clipped.width() > 0 && clipped.height() > 0 {
        vec![clipped]
    } else {
        Vec::new()
    }
}

/// Handles `GDI32.dll!GetRandomRgn` — a copy of one of the DC's regions into
/// `hrgn`.
///
/// `int GetRandomRgn(HDC hdc, HRGN hrgn, INT iNum)`: `SYSRGN` (4) copies the
/// system region and returns 1; `CLIPRGN` (1) would copy the clip region and
/// returns -1 once it did. WIE models no clip region on any DC, so `CLIPRGN`
/// answers 0 ("this DC has none") as Wine does for a DC without one; an unknown
/// DC or code answers -1. `ddraw`'s clipper is the caller that matters: it asks
/// for `SYSRGN` and keeps the region only when the answer is exactly 1.
pub fn handle_get_random_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dc_handle = read_arg(engine, ArgReg::Rcx, "GetRandomRgn")?;
    let hrgn = read_arg(engine, ArgReg::Rdx, "GetRandomRgn")?;
    let code_raw = read_arg(engine, ArgReg::R8, "GetRandomRgn")?;
    let code = u32::try_from(code_raw & u64::from(u32::MAX)).unwrap_or(0) & RGN_CODE_MASK;

    let kind = ctx
        .state
        .gdi_state()
        .find_dc(Hdc::from(dc_handle))
        .map(|record| record.kind);
    let Some(kind) = kind else {
        // -1: no such DC (an all-ones RAX is what Wine returns here).
        return ctx.finish(u64::MAX);
    };
    match code {
        CLIPRGN => ctx.finish(0),
        SYSRGN => {
            let display = ctx.state.display;
            let rects = system_region_rects(&mut *ctx.state, kind, display);
            let mut table = lock_regions();
            let Some((_, region)) = table.regions.iter_mut().find(|(handle, _)| *handle == hrgn)
            else {
                return ctx.finish(0);
            };
            region.rects = rects;
            ctx.finish(1)
        }
        _ => {
            tracing::debug!(code, "GetRandomRgn: unknown region code");
            ctx.finish(u64::MAX)
        }
    }
}

/// Handles `GDI32.dll!GetDCOrgEx` — the DC's device-space origin.
///
/// `BOOL GetDCOrgEx(HDC hdc, LPPOINT lppt)` writes the origin of the device
/// coordinate system: the window's screen position for a window DC (which is
/// what `ddraw`'s clipper offset uses it for, on the Win9x path), and (0, 0) for
/// a DC that is not tied to a window. An unknown DC or a NULL output answers
/// FALSE.
pub fn handle_get_dc_org_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dc_handle = ctx.engine.read_rcx()?;
    let point_va = ctx.engine.read_rdx()?;

    let kind = ctx
        .state
        .gdi_state()
        .find_dc(Hdc::from(dc_handle))
        .map(|record| record.kind);
    let Some(kind) = kind else {
        return ctx.finish(0);
    };
    if point_va == 0 {
        return ctx.finish(0);
    }
    let origin = match kind {
        DcKind::Window(window) => {
            crate::user32::window::find_window(&mut *ctx.state, window.as_u64())
                .map(|record| (record.x, record.y))
                .unwrap_or((0, 0))
        }
        DcKind::Memory | DcKind::Screen | DcKind::Print(_) => (0, 0),
    };

    let engine = &mut *ctx.engine;
    write_i32(engine, checked_address(point_va, 0, "POINT.x"), origin.0)?;
    write_i32(engine, checked_address(point_va, 4, "POINT.y"), origin.1)?;
    ctx.finish(1)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{WinApiHandlerResult, WinApiState, WindowRecord};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// A guest scratch page inside the mapped test pages.
    const SCRATCH: u64 = 0x8000;
    /// A second scratch page for the buffers that must not overlap `SCRATCH`.
    const OUTPUT: u64 = 0x9000;
    const STACK_TOP: u64 = 0x100_FF00;
    const HWND: u64 = 0x6610_0001;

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

    fn write_rect(
        engine: &mut IcedCpu,
        address: u64,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    ) {
        with_typed_write::<Rect, _, _>(engine, address, |rect| {
            rect.left = left;
            rect.top = top;
            rect.right = right;
            rect.bottom = bottom;
            Ok(())
        })
        .expect("write RECT");
    }

    fn read_rect_at(engine: &mut IcedCpu, address: u64) -> (i32, i32, i32, i32) {
        read_rect(engine, address, "test").expect("read RECT")
    }

    /// The region's bounding box through the module's own `GetRgnBox`.
    fn rgn_box(engine: &mut IcedCpu, state: &mut WinApiState, hrgn: u64) -> (i32, i32, i32, i32) {
        assert_eq!(
            call(engine, state, handle_get_rgn_box, &[hrgn, OUTPUT]),
            1,
            "GetRgnBox reports a box for a live region"
        );
        read_rect_at(engine, OUTPUT)
    }

    fn state_with_window(visible: bool) -> WinApiState {
        let mut state = test_state_with_bump_heap();
        state.window_state().windows.push(WindowRecord {
            handle: crate::handles::Hwnd::from(HWND),
            title: "Clipper".to_owned(),
            x: 20,
            y: 30,
            width: 200,
            height: 100,
            visible,
            ..Default::default()
        });
        state
    }

    #[test]
    fn create_rect_rgn_indirect_builds_the_caller_rect() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_rect(&mut engine, SCRATCH, 10, 20, 40, 60);

        let hrgn = call(
            &mut engine,
            &mut state,
            handle_create_rect_rgn_indirect,
            &[SCRATCH],
        );

        assert!(hrgn != 0, "a live region handle");
        assert_eq!(rgn_box(&mut engine, &mut state, hrgn), (10, 20, 40, 60));

        // A NULL pointer is a NULL handle, and a degenerate rect is the empty
        // region (NULLREGION on the next combine), not a failed call.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_create_rect_rgn_indirect,
                &[0]
            ),
            0
        );
        write_rect(&mut engine, SCRATCH, 5, 5, 5, 5);
        let empty = call(
            &mut engine,
            &mut state,
            handle_create_rect_rgn_indirect,
            &[SCRATCH],
        );
        assert!(empty != 0);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_rgn_box,
                &[empty, OUTPUT]
            ),
            0,
            "an empty region has no bounding box"
        );
    }

    #[test]
    fn offset_rgn_moves_every_rect() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let hrgn = call(
            &mut engine,
            &mut state,
            handle_create_rect_rgn,
            &[0, 0, 10, 10],
        );

        assert_eq!(
            call(&mut engine, &mut state, handle_offset_rgn, &[hrgn, 5, 7]),
            u64::try_from(SIMPLEREGION).expect("kind fits"),
            "one rect stays simple"
        );
        assert_eq!(rgn_box(&mut engine, &mut state, hrgn), (5, 7, 15, 17));

        assert_eq!(
            call(&mut engine, &mut state, handle_offset_rgn, &[0xDEAD, 1, 1]),
            ERROR,
            "an unknown region is CombineRgn's ERROR code"
        );
    }

    #[test]
    fn get_region_data_reports_the_bytes_and_the_header() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let hrgn = call(
            &mut engine,
            &mut state,
            handle_create_rect_rgn,
            &[10, 20, 40, 60],
        );

        // A NULL buffer asks for the size: one 32-byte header + one RECT.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_region_data,
                &[hrgn, 0, 0]
            ),
            48
        );
        // A buffer one byte short is refused.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_region_data,
                &[hrgn, 47, SCRATCH]
            ),
            0
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_region_data,
                &[hrgn, 48, SCRATCH]
            ),
            48
        );

        assert_eq!(
            read_u32(&mut engine, SCRATCH + RGNDATAHEADER_SIZE).expect("dwSize"),
            RGNDATAHEADER_BYTE_LEN
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH + RGNDATAHEADER_TYPE).expect("iType"),
            RDH_RECTANGLES
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH + RGNDATAHEADER_COUNT).expect("nCount"),
            1
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH + RGNDATAHEADER_RGN_SIZE).expect("nRgnSize"),
            16
        );
        assert_eq!(
            read_rect_at(&mut engine, SCRATCH + RGNDATAHEADER_BOUNDS),
            (10, 20, 40, 60),
            "rcBound is the region's bounding box"
        );
        assert_eq!(
            read_rect_at(&mut engine, SCRATCH + u64::from(RGNDATAHEADER_BYTE_LEN)),
            (10, 20, 40, 60),
            "the first RGNDATA rect"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_region_data,
                &[0xDEAD, 48, SCRATCH]
            ),
            0,
            "an unknown region has no data"
        );
    }

    #[test]
    fn ext_create_region_rebuilds_a_region_from_region_data() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // A hand-built RGNDATA with two rects, which is exactly what
        // GetRegionData would have produced for a two-part region.
        write_u32(
            &mut engine,
            SCRATCH + RGNDATAHEADER_SIZE,
            RGNDATAHEADER_BYTE_LEN,
        )
        .expect("dwSize");
        write_u32(&mut engine, SCRATCH + RGNDATAHEADER_TYPE, RDH_RECTANGLES).expect("iType");
        write_u32(&mut engine, SCRATCH + RGNDATAHEADER_COUNT, 2).expect("nCount");
        write_u32(&mut engine, SCRATCH + RGNDATAHEADER_RGN_SIZE, 32).expect("nRgnSize");
        let buffer = SCRATCH + u64::from(RGNDATAHEADER_BYTE_LEN);
        write_rect(&mut engine, buffer, 10, 10, 20, 20);
        write_rect(&mut engine, buffer + 16, 30, 40, 50, 60);

        let hrgn = call(
            &mut engine,
            &mut state,
            handle_ext_create_region,
            &[0, 80, SCRATCH],
        );

        assert!(hrgn != 0, "a live region handle");
        assert_eq!(
            rgn_box(&mut engine, &mut state, hrgn),
            (10, 10, 50, 60),
            "the bounding box spans both rects"
        );

        // A header that is not a full RGNDATAHEADER is refused, and a NULL
        // descriptor is a NULL handle.
        write_u32(&mut engine, SCRATCH + RGNDATAHEADER_SIZE, 16).expect("short dwSize");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_ext_create_region,
                &[0, 80, SCRATCH]
            ),
            0
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_ext_create_region,
                &[0, 80, 0]
            ),
            0
        );
    }

    #[test]
    fn ext_create_region_applies_an_xform_to_each_rect() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_u32(
            &mut engine,
            SCRATCH + RGNDATAHEADER_SIZE,
            RGNDATAHEADER_BYTE_LEN,
        )
        .expect("dwSize");
        write_u32(&mut engine, SCRATCH + RGNDATAHEADER_TYPE, RDH_RECTANGLES).expect("iType");
        write_u32(&mut engine, SCRATCH + RGNDATAHEADER_COUNT, 1).expect("nCount");
        write_rect(
            &mut engine,
            SCRATCH + u64::from(RGNDATAHEADER_BYTE_LEN),
            1,
            2,
            3,
            4,
        );
        // XFORM { eM11 2, eM12 0, eM21 0, eM22 3, eDx 10, eDy 20 }: scale then
        // translate, so (1,2)-(3,4) becomes (12,26)-(16,32).
        let xform = OUTPUT;
        for (index, value) in [2.0_f32, 0.0, 0.0, 3.0, 10.0, 20.0].iter().enumerate() {
            let offset = u64::try_from(index).expect("index") * 4;
            engine
                .mem_write(xform + offset, &value.to_le_bytes())
                .expect("write XFORM");
        }

        let hrgn = call(
            &mut engine,
            &mut state,
            handle_ext_create_region,
            &[xform, 48, SCRATCH],
        );

        assert_eq!(rgn_box(&mut engine, &mut state, hrgn), (12, 26, 16, 32));
    }

    #[test]
    fn get_random_rgn_copies_a_window_dcs_system_region() {
        let mut engine = test_engine();
        let mut state = state_with_window(true);
        let dc = state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(HWND)));
        let hrgn = call(
            &mut engine,
            &mut state,
            handle_create_rect_rgn,
            &[0, 0, 1, 1],
        );

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_random_rgn,
                &[dc.as_u64(), hrgn, u64::from(SYSRGN)]
            ),
            1,
            "SYSRGN succeeds with exactly 1"
        );
        assert_eq!(
            rgn_box(&mut engine, &mut state, hrgn),
            (20, 30, 220, 130),
            "the window's rect in screen coordinates"
        );

        // A hidden window exposes nothing, and a memory DC exposes the desktop.
        let mut hidden = state_with_window(false);
        let hidden_dc = hidden
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(HWND)));
        assert_eq!(
            call(
                &mut engine,
                &mut hidden,
                handle_get_random_rgn,
                &[hidden_dc.as_u64(), hrgn, u64::from(SYSRGN)]
            ),
            1
        );
        assert_eq!(
            call(
                &mut engine,
                &mut hidden,
                handle_get_rgn_box,
                &[hrgn, OUTPUT]
            ),
            0,
            "a hidden window's system region is empty"
        );
        let mut others = test_state_with_bump_heap();
        let memory_dc = others.gdi_state().alloc_dc(DcKind::Memory);
        assert_eq!(
            call(
                &mut engine,
                &mut others,
                handle_get_random_rgn,
                &[memory_dc.as_u64(), hrgn, u64::from(SYSRGN)]
            ),
            1
        );
        let (left, top, right, bottom) = rgn_box(&mut engine, &mut others, hrgn);
        let display = others.display;
        assert_eq!((left, top), (0, 0));
        assert_eq!((right, bottom), (display.width, display.height));
    }

    #[test]
    fn get_random_rgn_answers_for_absent_clip_regions_and_unknown_dcs() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let dc = state.gdi_state().alloc_dc(DcKind::Memory);
        let hrgn = call(
            &mut engine,
            &mut state,
            handle_create_rect_rgn,
            &[0, 0, 1, 1],
        );

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_random_rgn,
                &[dc.as_u64(), hrgn, u64::from(CLIPRGN)]
            ),
            0,
            "no DC in WIE carries a clip region"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_random_rgn,
                &[0xDEAD_BEEF, hrgn, u64::from(SYSRGN)]
            ),
            u64::MAX,
            "-1 for a DC that does not exist"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_random_rgn,
                &[dc.as_u64(), hrgn, 9]
            ),
            u64::MAX,
            "-1 for an unknown region code"
        );
    }

    #[test]
    fn get_dc_org_ex_reports_the_window_origin() {
        let mut engine = test_engine();
        let mut state = state_with_window(true);
        let window_dc = state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(HWND)));

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_dc_org_ex,
                &[window_dc.as_u64(), OUTPUT]
            ),
            1
        );
        assert_eq!(
            read_i32(&mut engine, OUTPUT).expect("POINT.x"),
            20,
            "the window's screen x"
        );
        assert_eq!(
            read_i32(&mut engine, OUTPUT + 4).expect("POINT.y"),
            30,
            "the window's screen y"
        );

        let memory_dc = state.gdi_state().alloc_dc(DcKind::Memory);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_dc_org_ex,
                &[memory_dc.as_u64(), OUTPUT]
            ),
            1
        );
        assert_eq!(read_i32(&mut engine, OUTPUT).expect("POINT.x"), 0);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_dc_org_ex,
                &[0xDEAD, OUTPUT]
            ),
            0,
            "an unknown DC has no origin"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_dc_org_ex,
                &[memory_dc.as_u64(), 0]
            ),
            0,
            "a NULL output fails"
        );
    }
}
