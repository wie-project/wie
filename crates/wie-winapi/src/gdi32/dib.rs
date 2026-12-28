//! GDI32 DIB round-trip handlers — `GetDIBits` / `SetDIBits` /
//! `SetDIBColorTable`.
//!
//! The `GetDIBits` / `SetDIBits` pair resolves the `HBITMAP` straight to its
//! `DibSection` record (the pixel buffer `CreateDIBSection` allocated on the
//! guest heap), so the HDC parameter is ignored — matching real GDI, which
//! ignores the DC for DIB sections, and the micro-exes, which pass NULL.
//! `SetDIBColorTable` is the exception: its handle is the HDC, and the table it
//! edits belongs to whatever bitmap that DC has selected.

use crate::capability::PresentAccess;
use crate::win64_args::arg;
use crate::win64_args::{ArgReg, read_arg};
use anyhow::{Context, Result};

use crate::gdi32::blit::{IRect, SRCCOPY, resolve_dest_info};
use crate::gdi32::canvas::{self, Image, Source, Span};
use crate::gdi32::state::objects::new_bitmap;
use crate::guest_layout::BitmapInfoHeader;
use crate::guest_memory::{checked_address, read_typed_copy, read_u32, with_typed_write};
use crate::handles::Hbitmap;
use crate::kernel32::low_u32;
use crate::user32::low_i32;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// A DIB pixel surface resolved from an HBITMAP handle.
#[derive(Debug, Clone, Copy)]
struct DibView {
    /// Guest VA of the pixel buffer.
    bits_va: u64,
    /// Row stride in bytes (4-aligned).
    stride: i32,
    /// Pixel width (always positive).
    width: i32,
    /// Signed pixel height: negative = top-down (buffer row 0 is the top).
    height: i32,
    /// Bits per pixel (1, 4, 8, 16, 24, 32).
    bit_count: u16,
    /// See `DibSection::device`.
    device: bool,
}

/// Resolve an HBITMAP to its DIB pixel surface.
///
fn resolve_dib(state: &mut WinApiState, hbm: u64) -> Option<DibView> {
    let dib = state.gdi_state().find_dib(Hbitmap::from(hbm))?;
    Some(DibView {
        bits_va: dib.bits_va,
        stride: dib.stride,
        width: dib.width.max(0),
        height: dib.height,
        bit_count: dib.bit_count,
        device: dib.device,
    })
}

/// Bytes of pixel data per row (width × bytes-per-pixel; the stride may pad).
#[must_use]
fn row_bytes(dib: &DibView) -> usize {
    usize::try_from(dib.width)
        .unwrap_or(0)
        .saturating_mul(usize::from(dib.bit_count.div_ceil(8)))
}

/// Buffer row index for a scanline (scanline 0 = the top of the image).
///
/// Top-down DIBs store scanline 0 in buffer row 0; bottom-up DIBs store it in
/// the LAST buffer row, mirroring the msimg32 lane's row handling. Returns
/// `None` when the scanline lies outside the DIB.
#[must_use]
fn buffer_row_for_scanline(dib: &DibView, scanline: i64) -> Option<usize> {
    let h = i64::from(dib.height.unsigned_abs());
    if scanline < 0 || scanline >= h {
        return None;
    }
    let idx = if dib.height < 0 {
        scanline
    } else {
        h.saturating_sub(1).saturating_sub(scanline)
    };
    usize::try_from(idx).ok()
}

/// The image size in bytes (stride × |height|) — the `biSizeImage` value.
#[must_use]
fn image_byte_len(dib: &DibView) -> u64 {
    let h = u64::from(dib.height.unsigned_abs());
    u64::try_from(dib.stride.max(0))
        .unwrap_or(0)
        .saturating_mul(h)
}

/// Describe the DIB in the caller's `BITMAPINFO` (the `lpvBits == NULL`
/// query mode of `GetDIBits`).
///
/// Writes the fixed 40-byte `BITMAPINFOHEADER`: `biSize` @0, `biWidth` @4
/// (positive), `biHeight` @8 (signed — negative signals top-down),
/// `biPlanes` @12 = 1, `biBitCount` @14, `biCompression` @16 = BI_RGB (0),
/// `biSizeImage` @20. The typed write zero-fills the remaining fields.
fn write_bitmap_info_header(
    engine: &mut dyn wie_cpu::CpuEngine,
    dib: &DibView,
    lpbi: u64,
) -> Result<()> {
    let image_bytes = image_byte_len(dib);
    with_typed_write::<BitmapInfoHeader, _, _>(engine, lpbi, |header| {
        header.bi_size = u32::try_from(std::mem::size_of::<BitmapInfoHeader>()).unwrap_or(0);
        header.bi_width = dib.width;
        header.bi_height = dib.height; // signed: negative = top-down
        header.bi_planes = 1;
        header.bi_bit_count = dib.bit_count;
        header.bi_compression = 0; // BI_RGB
        header.bi_size_image = u32::try_from(image_bytes).unwrap_or(0);
        Ok(())
    })
    .context("failed to write GetDIBits BITMAPINFOHEADER")
}

/// Copy `cLines` scan lines between a DIB buffer and a guest row buffer.
///
/// `is_dib_source` selects the direction: `true` copies DIB → guest (`GetDIBits`),
/// `false` copies guest → DIB (`SetDIBits`). Scan lines are numbered from the
/// top of the image and mapped through [`buffer_row_for_scanline`], so the
/// copy honors the DIB's top-down / bottom-up orientation. Returns the number
/// of scan lines actually moved (fewer than `cLines` when the DIB is shorter
/// than `start + cLines`).
fn copy_scan_lines(
    engine: &mut dyn wie_cpu::CpuEngine,
    dib: &DibView,
    start: u32,
    c_lines: u32,
    buf_va: u64,
    is_dib_source: bool,
) -> Result<u64> {
    let bytes_per_row = row_bytes(dib);
    if bytes_per_row == 0 || buf_va == 0 {
        return Ok(0);
    }
    let stride = usize::try_from(dib.stride.max(0)).unwrap_or(0);
    let mut row_buffer = vec![0_u8; bytes_per_row];
    let mut copied_lines = 0_u64;
    for i in 0..c_lines {
        let scanline = i64::from(start) + i64::from(i);
        let Some(buf_row) = buffer_row_for_scanline(dib, scanline) else {
            break;
        };
        let dib_row_va = dib
            .bits_va
            .saturating_add(u64::try_from(buf_row.saturating_mul(stride)).unwrap_or(0));
        let buf_row_va = buf_va.saturating_add(
            u64::try_from(
                usize::try_from(i)
                    .unwrap_or(0)
                    .saturating_mul(bytes_per_row),
            )
            .unwrap_or(0),
        );
        if is_dib_source {
            if engine.mem_read(dib_row_va, &mut row_buffer).is_err()
                || engine.mem_write(buf_row_va, &row_buffer).is_err()
            {
                break;
            }
        } else if engine.mem_read(buf_row_va, &mut row_buffer).is_err()
            || engine.mem_write(dib_row_va, &row_buffer).is_err()
        {
            break;
        }
        copied_lines = copied_lines.saturating_add(1);
    }
    Ok(copied_lines)
}

/// Read the shared 7-argument prologue of `GetDIBits` / `SetDIBits`.
///
/// `int GetDIBits(HDC hdc, HBITMAP hbm, UINT start, UINT cLines, LPVOID
/// lpvBits, LPBITMAPINFO lpbi, UINT usage)` — hdc/hbm/start/cLines in the four
/// register slots, then lpvBits @0x28, lpbi @0x30, usage @0x38. `SetDIBits`
/// has the identical signature.
#[allow(clippy::type_complexity)]
fn read_dib_bits_args(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<(u64, u32, u32, u64, u64)> {
    let engine = &mut *ctx.engine;
    let _hdc = read_arg(engine, ArgReg::Rcx, api_name)?;
    let hbm = read_arg(engine, ArgReg::Rdx, api_name)?;
    let start_raw = read_arg(engine, ArgReg::R8, api_name)?;
    let c_lines_raw = read_arg(engine, ArgReg::R9, api_name)?;
    let lpv_bits = arg(engine, 4).with_context(|| format!("failed to read {api_name} lpvBits"))?;
    let lpbi = arg(engine, 5).with_context(|| format!("failed to read {api_name} lpbi"))?;
    let _usage = low_u32(arg(engine, 6)?, "usage")
        .with_context(|| format!("failed to read {api_name} usage"))?;
    // UINT args arrive zero-extended or garbage in the high bits; keep the
    // low 32 bits.
    let start = u32::try_from(start_raw & u64::from(u32::MAX)).unwrap_or(0);
    let c_lines = u32::try_from(c_lines_raw & u64::from(u32::MAX)).unwrap_or(0);
    Ok((hbm, start, c_lines, lpv_bits, lpbi))
}

/// Handles `GDI32.dll!GetDIBits` — copy scan lines out of a DIB into a guest
/// buffer, or describe the DIB when `lpvBits` is NULL.
///
/// Returns the number of scan lines copied (or the row count for a size-only
/// query); 0 on failure (unknown bitmap, no buffer, read error).
pub fn handle_get_dib_bits(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (hbm, start, c_lines, lpv_bits, lpbi) = read_dib_bits_args(ctx, "GetDIBits")?;
    let state = &mut *ctx.state;
    let Some(dib) = resolve_dib(state, hbm) else {
        // A compatible bitmap (`CreateCompatibleBitmap`) has no DIB record.
        // A size-only query still gets a header so callers can detect the
        // pixel format (SDL2's video init probes a 1×1 compatible bitmap);
        // report 32bpp BI_BITFIELDS with the standard RGB888 channel masks.
        if lpv_bits == 0 && lpbi != 0 {
            write_compatible_bitmap_info_header(ctx.engine, lpbi, (1, 1))?;
            let rows = if c_lines > 0 { u64::from(c_lines) } else { 1 };
            return ctx.finish(rows);
        }
        tracing::debug!(hbm, "GetDIBits: unknown DIB");
        return ctx.finish(0);
    };

    if lpv_bits == 0 {
        // Size-only query: describe the DIB, return the requested row count
        // (or the full height when cLines is 0 — the canonical probe).
        if lpbi == 0 {
            return ctx.finish(0);
        }
        if dib.device && dib.bit_count == 32 {
            // Programs read the screen's pixel format from the masks.
            write_compatible_bitmap_info_header(ctx.engine, lpbi, (dib.width, dib.height))?;
        } else {
            write_bitmap_info_header(ctx.engine, &dib, lpbi)?;
        }
        let rows = if c_lines > 0 {
            u64::from(c_lines)
        } else {
            u64::from(dib.height.unsigned_abs())
        };
        return ctx.finish(rows);
    }

    if let Some(copied) = convert_scan_lines(ctx, hbm, (start, c_lines), (lpv_bits, lpbi), true)? {
        return ctx.finish(copied);
    }
    let copied = copy_scan_lines(ctx.engine, &dib, start, c_lines, lpv_bits, true)?;
    ctx.finish(copied)
}

/// Write the 40-byte `BITMAPINFOHEADER` for a 32bpp `BI_BITFIELDS` bitmap
/// plus the three channel masks, then the header for a compatible bitmap.
fn write_compatible_bitmap_info_header(
    engine: &mut dyn wie_cpu::CpuEngine,
    lpbi: u64,
    (width, height): (i32, i32),
) -> Result<()> {
    with_typed_write::<BitmapInfoHeader, _, _>(engine, lpbi, |header| {
        header.bi_size = u32::try_from(std::mem::size_of::<BitmapInfoHeader>()).unwrap_or(0);
        header.bi_width = width;
        header.bi_height = height.saturating_abs();
        header.bi_planes = 1;
        header.bi_bit_count = 32;
        header.bi_compression = 3; // BI_BITFIELDS
        header.bi_size_image = width
            .unsigned_abs()
            .saturating_mul(height.unsigned_abs())
            .saturating_mul(4);
        Ok(())
    })
    .context("failed to write compatible-bitmap BITMAPINFOHEADER")?;
    // The three BI_BITFIELDS masks follow the header: R, G, B (RGB888).
    let masks = [0x00FF0000_u32, 0x0000FF00, 0x000000FF];
    for (i, mask) in masks.iter().enumerate() {
        let off = u64::try_from(std::mem::size_of::<BitmapInfoHeader>())
            .unwrap_or(0)
            .saturating_add(u64::try_from(i * 4).unwrap_or(0));
        crate::guest_memory::write_u32(
            engine,
            crate::guest_memory::checked_address(lpbi, off, "bmiColors"),
            *mask,
        )?;
    }
    Ok(())
}

/// Handles `GDI32.dll!SetDIBits` — copy scan lines from a guest buffer into a
/// DIB (the reverse of `GetDIBits`).
///
/// Returns the number of scan lines written; 0 on failure.
pub fn handle_set_dib_bits(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (hbm, start, c_lines, lpv_bits, lpbi) = read_dib_bits_args(ctx, "SetDIBits")?;
    let state = &mut *ctx.state;
    let Some(dib) = resolve_dib(state, hbm) else {
        tracing::debug!(hbm, "SetDIBits: unknown DIB");
        return ctx.finish(0);
    };
    if lpv_bits == 0 {
        return ctx.finish(0);
    }
    if let Some(copied) = convert_scan_lines(ctx, hbm, (start, c_lines), (lpv_bits, lpbi), false)? {
        return ctx.finish(copied);
    }
    let copied = copy_scan_lines(ctx.engine, &dib, start, c_lines, lpv_bits, false)?;
    ctx.finish(copied)
}

/// Read the destination geometry from a `BITMAPINFO` header.
///
/// Returns `(image_width, image_height, bottom_up, bit_count)`; `None` when the
/// header is absent or has no valid 24/32-bpp image.
fn read_bmi_geometry(
    engine: &mut dyn wie_cpu::CpuEngine,
    lpbi: u64,
) -> Result<Option<(u32, u32, bool, u16)>> {
    if lpbi == 0 {
        return Ok(None);
    }
    // A failed read means the guest buffer is unmapped — same "no usable
    // header" outcome as the validation below (`BitmapInfoHeader` is all
    // scalar fields, so `FromBytes` itself cannot reject a bit pattern).
    let Ok(header) = read_typed_copy::<BitmapInfoHeader>(engine, lpbi) else {
        return Ok(None);
    };
    let w = header.bi_width;
    let h = header.bi_height;
    let bpp = header.bi_bit_count;
    if w <= 0 || h == 0 || (bpp != 24 && bpp != 32) {
        return Ok(None);
    }
    Ok(Some((
        u32::try_from(w).unwrap_or(0),
        h.unsigned_abs(),
        h > 0, // a positive biHeight stores rows bottom-up
        bpp,
    )))
}

/// Copy a DIB source region into a window present surface, nearest-neighbour
/// scaled when the source and dest extents differ (StretchDIBits).
///
/// The guest buffer is laid out with full-image stride (`image_w × bpp`),
/// 4-byte aligned. `bottom_up` mirrors real GDI for positive `biHeight`
/// (buffer row 0 is the image's bottom row, so image row 0 maps to the last
/// buffer row). Sampling clips to the surface; out-of-bounds source pixels are
/// skipped, so an over-large destination simply crops.
///
/// `surface_stride` is the destination row pitch (the 64-padded surface
/// stride, NOT the logical width — rows index `row * surface_stride + x`).
///
/// Zero-copy fast path (Wave 1d): when the whole DIB buffer is contiguous in
/// one arena, `host_slice` borrows every row directly from guest memory — no
/// per-row `mem_read`, no per-call scratch allocation. Non-contiguous buffers
/// fall back to the chunked per-row read.
#[allow(clippy::too_many_arguments)]
fn blit_dib_region(
    engine: &mut dyn wie_cpu::CpuEngine,
    surface_stride: u32,
    surface_h: u32,
    dest: &mut [u32],
    src_va: u64,
    image_w: u32,
    image_h: u32,
    bpp: u16,
    bottom_up: bool,
    surface_x: i32,
    surface_y: i32,
    dst_cx: i32,
    dst_cy: i32,
    src_x: i32,
    src_y: i32,
    src_cx: i32,
    src_cy: i32,
) {
    if dst_cx <= 0 || dst_cy <= 0 || src_cx <= 0 || src_cy <= 0 {
        return;
    }
    let surface_w_i = i32::try_from(surface_stride).unwrap_or(0).max(1);
    let surface_h_i = i32::try_from(surface_h).unwrap_or(0).max(1);
    // Clip the dest rect to the surface; the source origin shifts with it.
    // The clip width is bounded by the LOGICAL width of the surface, which
    // callers track separately — here `surface_w_i` bounds only row indexing, so the
    // caller must pass a dest rect already clipped to the logical width (it
    // does: `dst_cx` comes from the guest call's dest extents).
    let clip_left = surface_x.max(0);
    let clip_top = surface_y.max(0);
    let clip_right = surface_x.saturating_add(dst_cx).min(surface_w_i);
    let clip_bottom = surface_y.saturating_add(dst_cy).min(surface_h_i);
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }

    let bpp_bytes = usize::from(bpp / 8);
    let stride = ((usize::try_from(image_w).unwrap_or(0)).saturating_mul(bpp_bytes) + 3) & !3;
    let src_w_i = i32::try_from(image_w).unwrap_or(0).max(1);
    let src_h_i = i32::try_from(image_h).unwrap_or(0).max(1);
    let surf_stride_us = usize::try_from(surface_stride).unwrap_or(0);
    // The 1:1 32-bpp game-frame case converts whole rows with the SIMD
    // format pass instead of per-pixel math.
    let is_fast_1to1 = bpp == 32 && dst_cx == src_cx && dst_cy == src_cy;
    let fast_src_start = usize::try_from(src_x.max(0)).unwrap_or(0).saturating_mul(4);
    let fast_copy_w = usize::try_from(clip_right - clip_left).unwrap_or(0);
    let fast_left_us = usize::try_from(clip_left).unwrap_or(0);

    // Row→dest writer shared by the zero-copy and fallback loops: samples the
    // source row (nearest neighbour) and writes the clipped dest columns.
    let write_row = |src_row_bytes: &[u8], dy: i32, dest: &mut [u32]| {
        let dst_row_base = usize::try_from(dy)
            .unwrap_or(0)
            .saturating_mul(surf_stride_us);
        if is_fast_1to1 {
            let src_row = src_row_bytes
                .get(fast_src_start..fast_src_start.saturating_add(fast_copy_w.saturating_mul(4)));
            let dst_row = dest.get_mut(
                dst_row_base.saturating_add(fast_left_us)
                    ..dst_row_base
                        .saturating_add(fast_left_us)
                        .saturating_add(fast_copy_w),
            );
            if let (Some(src_row), Some(dst_row)) = (src_row, dst_row) {
                wie_cpu::mask_bgra_to_0rgb(dst_row, src_row);
                return;
            }
        }
        for dx in clip_left..clip_right {
            let in_col = dx - surface_x;
            let sx = if dst_cx == src_cx {
                src_x.saturating_add(in_col)
            } else {
                src_x.saturating_add(in_col.saturating_mul(src_cx) / dst_cx)
            };
            if sx < 0 || sx >= src_w_i {
                continue;
            }
            let byte_offset = usize::try_from(sx).unwrap_or(0).saturating_mul(bpp_bytes);
            let Some(src_slice) =
                src_row_bytes.get(byte_offset..byte_offset.saturating_add(bpp_bytes))
            else {
                continue;
            };
            // 0x00RRGGBB for the present surface (mask_bgra, or manual for 24bpp).
            let pixel_value = if bpp == 32 {
                u32::from_le_bytes(src_slice.try_into().unwrap_or([0, 0, 0, 0])) & 0x00FF_FFFF
            } else {
                let (r, g, b) = (src_slice[2], src_slice[1], src_slice[0]);
                (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
            };
            let dest_index = dst_row_base.saturating_add(usize::try_from(dx).unwrap_or(0));
            if let Some(slot) = dest.get_mut(dest_index) {
                *slot = pixel_value;
            }
        }
    };

    // Zero-copy path (Wave 1d): the whole DIB is contiguous in one arena —
    // one `host_slice` borrow covers every row; no per-row `mem_read`, no
    // per-call scratch allocation.
    let total_bytes = stride.saturating_mul(usize::try_from(image_h).unwrap_or(0));
    if let Some(host) = engine
        .host_slice(src_va, total_bytes)
        .filter(|h| h.len() >= total_bytes)
    {
        for dy in clip_top..clip_bottom {
            let Some(buf_row) =
                dib_buffer_row(src_h_i, bottom_up, dy, surface_y, src_y, src_cy, dst_cy)
            else {
                continue;
            };
            let row_off = buf_row.saturating_mul(stride);
            let Some(row_bytes) = host
                .get(row_off..row_off.saturating_add(stride))
                .filter(|r| !r.is_empty())
            else {
                continue;
            };
            write_row(row_bytes, dy, dest);
        }
        return;
    }
    // Fallback: non-contiguous buffer — one-row scratch, read per row.
    let mut row_buffer = vec![0_u8; stride.max(1)];
    for dy in clip_top..clip_bottom {
        let Some(buf_row) =
            dib_buffer_row(src_h_i, bottom_up, dy, surface_y, src_y, src_cy, dst_cy)
        else {
            continue;
        };
        let row_off = buf_row.saturating_mul(stride);
        let row_va = src_va.saturating_add(u64::try_from(row_off).unwrap_or(0));
        if engine.mem_read(row_va, &mut row_buffer).is_err() {
            continue;
        }
        write_row(&row_buffer, dy, dest);
    }
}

/// The buffer row index (in rows, NOT bytes) of the guest DIB row that dest
/// row `dy` samples (nearest neighbour + bottom-up flip). `None` when
/// off-image. Callers scale by the image's byte stride.
#[allow(clippy::too_many_arguments)]
fn dib_buffer_row(
    src_h_i: i32,
    bottom_up: bool,
    dy: i32,
    surface_y: i32,
    src_y: i32,
    src_cy: i32,
    dst_cy: i32,
) -> Option<usize> {
    let in_row = dy - surface_y;
    let sy = if dst_cy == src_cy {
        src_y.saturating_add(in_row)
    } else {
        src_y.saturating_add(in_row.saturating_mul(src_cy) / dst_cy)
    };
    if sy < 0 || sy >= src_h_i {
        return None;
    }
    // Buffer row index: bottom-up stores the image flipped.
    let buf_row = if bottom_up {
        src_h_i.saturating_sub(1).saturating_sub(sy)
    } else {
        sy
    };
    usize::try_from(buf_row).ok()
}

/// Wire a device-DIB blit (`SetDIBitsToDevice` / `StretchDIBits`) into the
/// present lane.
///
/// Resolves the destination HDC to its top-level window surface, blits the
/// guest pixel buffer into it, marks the region dirty and defers a publish —
/// exactly the `ensure_surface` + `mark_dirty` + `publish_deferred` pattern
/// `BitBlt` uses (`gdi32/blit.rs`). Non-window DCs (memory/screen) have no host
/// surface and publish nothing. Returns `Ok(true)` when a window surface was
/// written.
#[allow(clippy::too_many_arguments)]
fn publish_device_dib_blit(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    hdc: u64,
    bits_va: u64,
    lpbi: u64,
    dest_x: i32,
    dest_y: i32,
    dst_cx: i32,
    dst_cy: i32,
    src_x: i32,
    src_y: i32,
    src_cx: i32,
    src_cy: i32,
) -> Result<bool> {
    let Some(dest_window) = resolve_dest_info(state, hdc) else {
        return Ok(false); // memory/screen DC — no host surface to paint
    };
    let Some((image_w, image_h, bottom_up, bpp)) = read_bmi_geometry(engine, lpbi)? else {
        return Ok(false);
    };
    state.ensure_surface(dest_window.hwnd, dest_window.width, dest_window.height);
    let surface_x = dest_x.saturating_add(dest_window.offset_x);
    let surface_y = dest_y.saturating_add(dest_window.offset_y);
    {
        let Some((dest, surface_stride)) = state
            .surface_mut(dest_window.hwnd)
            .map(|s| (&mut s.pixels[..], s.stride))
        else {
            return Ok(false);
        };
        blit_dib_region(
            engine,
            surface_stride,
            dest_window.height,
            dest,
            bits_va,
            image_w,
            image_h,
            bpp,
            bottom_up,
            surface_x,
            surface_y,
            dst_cx,
            dst_cy,
            src_x,
            src_y,
            src_cx,
            src_cy,
        );
    }
    // Report the clipped blit region as dirty so the deferred publish uploads
    // only the repainted area (under-marking would corrupt the GPU staging).
    let dirty_w = i32::try_from(dest_window.width).unwrap_or(0);
    let dirty_h = i32::try_from(dest_window.height).unwrap_or(0);
    let left = surface_x.clamp(0, dirty_w);
    let top = surface_y.clamp(0, dirty_h);
    let right = surface_x.saturating_add(dst_cx).clamp(0, dirty_w);
    let bottom = surface_y.saturating_add(dst_cy).clamp(0, dirty_h);
    if right > left && bottom > top {
        state.mark_dirty(
            dest_window.hwnd,
            IRect {
                left,
                top,
                right,
                bottom,
            },
        );
    }
    state.publish_deferred(dest_window.hwnd);
    Ok(true)
}

/// Draw a picture in memory with any raster operation, on any DC.
fn draw_dib(
    ctx: &mut HandlerContext<'_>,
    hdc: u64,
    to: Span,
    (bits, info): (u64, u64),
    from: Span,
    rop: u32,
) -> Result<bool> {
    let Some(image) = Image::of_info(ctx.engine, info, Some(bits))? else {
        return Ok(false);
    };
    canvas::raster(ctx, hdc, to, Some((Source::Image(image), from)), rop)
}

/// A new bitmap in the screen's format, `size` large, showing `picture`
/// stretched to that size; `0` when there is no room.
pub(crate) fn bitmap_of(
    ctx: &mut HandlerContext<'_>,
    (width, height): (i32, i32),
    picture: Option<Image>,
) -> Result<u64> {
    let size = (width, height.saturating_abs().saturating_neg());
    let Some(handle) = new_bitmap(ctx.engine, ctx.state, size, 32, true) else {
        return Ok(0);
    };
    let bitmap = Image::of_bitmap(ctx.state, handle);
    if let Some((bitmap, picture)) = bitmap.zip(picture) {
        let nearest =
            |at: i32, from: i32, to: i32| i64::from(at) * i64::from(from) / i64::from(to).max(1);
        for y in 0..bitmap.height {
            let from = nearest(y, picture.height, bitmap.height);
            let mut row = picture.row(ctx.engine, i32::try_from(from)?)?;
            if picture.width != bitmap.width {
                let columns = (0..bitmap.width).map(|x| nearest(x, picture.width, bitmap.width));
                let color = |x| row.get(usize::try_from(x).ok()?).copied();
                row = columns.map(|x| color(x).unwrap_or(0)).collect();
            }
            bitmap.put_row(ctx.engine, (0, y), &row)?;
        }
    }
    Ok(handle)
}

/// Copy the raw rows of a bitmap to or from `bits`, where they lie top row first
/// in whole 16-bit words, `limit` bytes at most. Answers how many were copied,
/// or would be when `bits` is 0.
pub(crate) fn copy_bitmap_bits(
    ctx: &mut HandlerContext<'_>,
    bitmap: u64,
    bits: u64,
    limit: u64,
    set: bool,
) -> Result<u64> {
    let Some(dib) = resolve_dib(ctx.state, bitmap) else {
        return Ok(0);
    };
    let stride = u64::try_from(canvas::row_stride(dib.width, dib.bit_count, 16))?;
    let rows = u64::from(dib.height.unsigned_abs()).min(limit / stride.max(1));
    if bits == 0 {
        return Ok(rows * stride);
    }
    let mut row = vec![0; usize::try_from(stride)?];
    for y in 0..rows {
        let Some(at) = buffer_row_for_scanline(&dib, i64::try_from(y)?) else {
            break;
        };
        let inside = dib.bits_va + u64::try_from(at)? * u64::from(dib.stride.unsigned_abs());
        let outside = bits.saturating_add(y * stride);
        let (from, to) = if set {
            (outside, inside)
        } else {
            (inside, outside)
        };
        ctx.engine.mem_read(from, &mut row)?;
        ctx.engine.mem_write(to, &row)?;
    }
    Ok(rows * stride)
}

/// Copy scan lines between a bitmap and memory laid out as the caller's
/// `BITMAPINFO` says; `None` without a usable one. Lines count from the bottom
/// unless the caller's picture has its top row first.
fn convert_scan_lines(
    ctx: &mut HandlerContext<'_>,
    bitmap: u64,
    (start, count): (u32, u32),
    (bits, info): (u64, u64),
    get: bool,
) -> Result<Option<u64>> {
    let Some(mut outside) = Image::of_info(ctx.engine, info, Some(bits))? else {
        return Ok(None);
    };
    let Some(inside) = Image::of_bitmap(ctx.state, bitmap) else {
        return Ok(None);
    };
    if get {
        outside.write_colors(ctx.engine, info, &inside)?;
    }
    let mut copied = 0;
    for index in 0..count {
        let line = i64::from(start) + i64::from(index);
        let y = if outside.top_down {
            line
        } else {
            i64::from(inside.height) - 1 - line
        };
        let Some(y) = i32::try_from(y)
            .ok()
            .filter(|y| (0..inside.height).contains(y))
        else {
            break;
        };
        // The buffer starts with the first line asked for.
        let lines = outside.lines_at(i32::try_from(index)?);
        let (from, to, from_y, to_y) = if get {
            (&inside, &outside, y, lines)
        } else {
            (&outside, &inside, lines, y)
        };
        let mut row = from.row(ctx.engine, from_y)?;
        row.truncate(usize::try_from(to.width)?);
        to.put_row(ctx.engine, (0, to_y), &row)?;
        copied += 1;
    }
    Ok(Some(copied))
}

/// The part of a `DIBSECTION` behind its `BITMAP`.
pub(super) fn write_dib_section_tail(
    engine: &mut dyn wie_cpu::CpuEngine,
    dib: &super::state::DibSection,
    at: u64,
) -> Result<()> {
    let view = DibView {
        bits_va: dib.bits_va,
        stride: dib.stride,
        width: dib.width,
        height: dib.height,
        bit_count: dib.bit_count,
        device: false,
    };
    write_bitmap_info_header(engine, &view, at)?;
    // No masks, no file behind the pixels.
    crate::guest_memory::write_bytes(engine, at.saturating_add(40), &[0; 32])
}

/// Handles `GDI32.dll!SetDIBitsToDevice` — a top-level DIB blit into the
/// window's present surface.
///
/// `int SetDIBitsToDevice(HDC hdc, int xDest, int yDest, DWORD w, DWORD h,
/// int xSrc, int ySrc, UINT StartScan, UINT cLines, const VOID *lpvBits,
/// const BITMAPINFO *lpbmi, UINT ColorUse)`.
///
/// Pixels are copied 1:1 from `lpvBits` into the destination window surface and
/// a frame is published (the present-lane path). The documented return value —
/// the number of scan lines set (`cLines`) — is preserved so SDL's video-init
/// probe sees success. Returns 0 when the source bit buffer is null.
pub fn handle_set_dib_bits_to_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = engine.read_rcx()?;
    let x_dest = low_i32(engine.read_rdx()?, "SetDIBitsToDevice xDest")?;
    let y_dest = low_i32(engine.read_r8()?, "SetDIBitsToDevice yDest")?;
    let w = low_i32(engine.read_r9()?, "SetDIBitsToDevice w")?;
    let h = low_i32(arg(engine, 4)?, "SetDIBitsToDevice h")?;
    let x_src = low_i32(arg(engine, 5)?, "SetDIBitsToDevice xSrc")?;
    let y_src = low_i32(arg(engine, 6)?, "SetDIBitsToDevice ySrc")?;
    let _start_scan = low_u32(arg(engine, 7)?, "StartScan")?;
    let c_lines = low_u32(arg(engine, 8)?, "cLines")?;
    let lpv_bits = arg(engine, 9).context("failed to read lpvBits")?;
    let lpbmi = arg(engine, 10).context("failed to read lpbmi")?;

    if lpv_bits == 0 {
        return ctx.finish(0); // null source buffer: no scan lines set
    }
    if !publish_device_dib_blit(
        state, engine, hdc, lpv_bits, lpbmi, x_dest, y_dest, w, h, x_src, y_src, w, h,
    )? {
        let to = (x_dest, y_dest, w, h);
        draw_dib(
            ctx,
            hdc,
            to,
            (lpv_bits, lpbmi),
            (x_src, y_src, w, h),
            SRCCOPY,
        )?;
    }
    ctx.finish(u64::from(c_lines))
}

/// Handles `GDI32.dll!StretchDIBits` — a scaled top-level DIB blit.
///
/// `int StretchDIBits(HDC hdc, int XDest, int YDest, int nDestWidth, int
/// nDestHeight, int XSrc, int YSrc, int nSrcWidth, int nSrcHeight, const VOID
/// *lpBits, const BITMAPINFO *lpBitsInfo, UINT iUsage, DWORD dwRop)`.
///
/// The source region is nearest-neighbour scaled into the destination window
/// surface and a frame is published. The documented return value — the number
/// of scan lines copied, sized by the source height (`nSrcHeight`) — is
/// preserved. Returns 0 when the source bit buffer is null.
pub fn handle_stretch_dib_bits(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = engine.read_rcx()?;
    let x_dest = low_i32(engine.read_rdx()?, "StretchDIBits XDest")?;
    let y_dest = low_i32(engine.read_r8()?, "StretchDIBits YDest")?;
    let n_dest_width = low_i32(engine.read_r9()?, "StretchDIBits nDestWidth")?;
    let n_dest_height = low_i32(arg(engine, 4)?, "StretchDIBits nDestHeight")?;
    let x_src = low_i32(arg(engine, 5)?, "StretchDIBits XSrc")?;
    let y_src = low_i32(arg(engine, 6)?, "StretchDIBits YSrc")?;
    let n_src_width = low_i32(arg(engine, 7)?, "StretchDIBits nSrcWidth")?;
    let n_src_height = low_i32(arg(engine, 8)?, "StretchDIBits nSrcHeight")?;
    let lp_bits = arg(engine, 9).context("failed to read lpBits")?;
    let lp_bits_info = arg(engine, 10).context("failed to read lpBitsInfo")?;

    if lp_bits == 0 {
        return ctx.finish(0); // null source buffer: no scan lines copied
    }
    let rop = low_u32(arg(engine, 12)?, "StretchDIBits dwRop")?;
    let drawn = rop == SRCCOPY
        && publish_device_dib_blit(
            state,
            engine,
            hdc,
            lp_bits,
            lp_bits_info,
            x_dest,
            y_dest,
            n_dest_width,
            n_dest_height,
            x_src,
            y_src,
            n_src_width,
            n_src_height,
        )?;
    if !drawn {
        let to = (x_dest, y_dest, n_dest_width, n_dest_height);
        let from = (x_src, y_src, n_src_width, n_src_height);
        draw_dib(ctx, hdc, to, (lp_bits, lp_bits_info), from, rop)?;
    }
    ctx.finish(u64::try_from(n_src_height.max(0)).unwrap_or(0))
}

/// Handles `GDI32.dll!SetDIBColorTable` — replace entries of the color table
/// belonging to the DIB section selected into `hdc`.
///
/// `UINT SetDIBColorTable(HDC hdc, UINT iStart, UINT cEntries, const RGBQUAD *prgbq)`
/// answers the number of entries it replaced: `min(cEntries, biClrUsed -
/// iStart)` when `iStart` is inside the table, and 0 when it is past it or the
/// DC's bitmap has no table at all (a 16-, 24- or 32-bpp surface). That is
/// GDI's rule, and Wine's `set_dib_dc_color_table` implements exactly it.
///
/// A guest `RGBQUAD` is `{ rgbBlue, rgbGreen, rgbRed, rgbReserved }`, so a
/// little-endian `u32` read of one is `0x00RRGGBB` once the reserved byte is
/// dropped — the packing the record keeps.
pub fn handle_set_dib_color_table(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let dc_handle = read_arg(engine, ArgReg::Rcx, "SetDIBColorTable")?;
    let start = read_arg(engine, ArgReg::Rdx, "SetDIBColorTable")?;
    let count = read_arg(engine, ArgReg::R8, "SetDIBColorTable")?;
    let colors = read_arg(engine, ArgReg::R9, "SetDIBColorTable")?;

    let start = u32::try_from(start & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    let count = u32::try_from(count & u64::from(u32::MAX)).unwrap_or(u32::MAX);

    let Some(bitmap) = state
        .gdi_state()
        .find_dc(crate::handles::Hdc::from(dc_handle))
        .and_then(|record| record.selected_bitmap)
    else {
        return ctx.finish(0);
    };
    let Some(table_len) = state
        .gdi_state()
        .find_dib(bitmap)
        .map(|dib| dib.color_table.len())
    else {
        return ctx.finish(0);
    };
    if colors == 0 || count == 0 || usize::try_from(start).unwrap_or(usize::MAX) >= table_len {
        return ctx.finish(0);
    }
    let writable = usize::try_from(count)
        .unwrap_or(usize::MAX)
        .min(table_len.saturating_sub(usize::try_from(start).unwrap_or(0)));

    let mut entries = Vec::with_capacity(writable);
    for index in 0..writable {
        let entry_va = checked_address(
            colors,
            u64::try_from(index).unwrap_or(0).saturating_mul(4),
            "SetDIBColorTable RGBQUAD",
        );
        let packed = read_u32(engine, entry_va)
            .context("failed to read SetDIBColorTable RGBQUAD")?
            & 0x00FF_FFFF;
        entries.push(packed);
    }
    let start = usize::try_from(start).unwrap_or(0);
    if let Some(dib) = state.gdi_state().find_dib_mut(bitmap) {
        for (offset, entry) in entries.iter().enumerate() {
            if let Some(slot) = dib.color_table.get_mut(start.saturating_add(offset)) {
                *slot = *entry;
            }
        }
    }
    tracing::debug!(start, writable, "SetDIBColorTable");
    ctx.finish(u64::try_from(writable).unwrap_or(0))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::gdi32::state::{DibSection, default_dib_color_table};
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{WinApiHandlerResult, WinApiState};
    use wie_cpu::{CpuEngine, IcedCpu};

    const COLORS: u64 = 0x8000;
    const STACK_TOP: u64 = 0x100_FF00;

    fn call(engine: &mut IcedCpu, state: &mut WinApiState, args: &[u64]) -> u64 {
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
        let result: WinApiHandlerResult =
            handle_set_dib_color_table(&mut HandlerContext::new(engine, test_environment(), state))
                .expect("SetDIBColorTable should succeed");
        result.return_value
    }

    /// A memory DC with an `bit_count`-bpp DIB section selected into it.
    fn state_with_dib(bit_count: u16) -> (WinApiState, u64, u64) {
        let mut state = test_state_with_bump_heap();
        let bitmap = state.gdi_state().alloc_bitmap_handle();
        state.gdi_state().dibs.push(DibSection {
            handle: bitmap,
            width: 4,
            height: -4,
            bit_count,
            stride: 16,
            bits_va: 0x10_0000,
            byte_len: 64,
            color_table: default_dib_color_table(bit_count),
            device: false,
            view: 0,
        });
        let dc = state
            .gdi_state()
            .alloc_dc(crate::gdi32::state::DcKind::Memory);
        if let Some(record) = state.gdi_state().find_dc_mut(dc) {
            record.selected_bitmap = Some(bitmap);
        }
        (state, dc.as_u64(), bitmap.as_u64())
    }

    /// Write `count` `RGBQUAD`s (`{ blue, green, red, reserved }`) at `COLORS`.
    fn write_rgb_quads(engine: &mut IcedCpu, count: usize) {
        for index in 0..count {
            let red = u8::try_from(index + 1).expect("red");
            let bytes = [0x11_u8, 0x22, red, 0];
            engine
                .mem_write(COLORS + u64::try_from(index).expect("index") * 4, &bytes)
                .expect("write RGBQUAD");
        }
    }

    #[test]
    fn set_dib_color_table_replaces_the_requested_entries() {
        let mut engine = test_engine();
        let (mut state, dc, bitmap) = state_with_dib(8);
        write_rgb_quads(&mut engine, 2);

        assert_eq!(
            call(&mut engine, &mut state, &[dc, 3, 2, COLORS]),
            2,
            "both entries are inside a 256-entry table"
        );
        let dib = state
            .gdi_state()
            .find_dib(crate::handles::Hbitmap::from(bitmap))
            .expect("the DIB record");
        assert_eq!(dib.color_table.len(), 256);
        // A guest RGBQUAD read little-endian is 0x00RRGGBB after the reserved
        // byte is dropped: { 0x11, 0x22, 0x01, 0 } is 0x00012211.
        assert_eq!(dib.color_table[3], 0x0001_2211);
        assert_eq!(dib.color_table[4], 0x0002_2211);
        assert_ne!(
            dib.color_table[2], 0x0001_2211,
            "the entry before the start is untouched"
        );
    }

    #[test]
    fn set_dib_color_table_clamps_to_the_table_and_rejects_palette_less_dibs() {
        let mut engine = test_engine();
        let (mut state, dc, _bitmap) = state_with_dib(8);
        write_rgb_quads(&mut engine, 4);

        // Starting inside but asking past the end clamps to what is left.
        assert_eq!(call(&mut engine, &mut state, &[dc, 254, 4, COLORS]), 2);
        // Starting at or past the end sets nothing.
        assert_eq!(call(&mut engine, &mut state, &[dc, 256, 1, COLORS]), 0);
        // No entries at all is 0, as is a NULL table.
        assert_eq!(call(&mut engine, &mut state, &[dc, 0, 0, COLORS]), 0);
        assert_eq!(call(&mut engine, &mut state, &[dc, 0, 1, 0]), 0);

        // A 32-bpp surface has no color table for GDI to fill.
        let (mut rgb_state, rgb_dc, _) = state_with_dib(32);
        assert_eq!(
            call(&mut engine, &mut rgb_state, &[rgb_dc, 0, 1, COLORS]),
            0
        );
        // An unknown DC, and a DC with no bitmap selected, are 0 too.
        assert_eq!(call(&mut engine, &mut state, &[0xDEAD, 0, 1, COLORS]), 0);
        let bare = state
            .gdi_state()
            .alloc_dc(crate::gdi32::state::DcKind::Memory);
        assert_eq!(
            call(&mut engine, &mut state, &[bare.as_u64(), 0, 1, COLORS]),
            0
        );
    }
}
