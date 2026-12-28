//! Putting an icon's pixels on a window or a bitmap.

use anyhow::Result;
use wie_pe::resources::{IconData, RgbaImage};

use super::icons::Icon;
use crate::capability::PresentAccess as _;
use crate::gdi32::{IRect, ResolvedWindow, resolve_32bpp_dib, resolve_dest_info};
use crate::guest_memory::{read_u32, write_u32};
use crate::msimg32::blend_pixel;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

impl Icon {
    /// The pixels, decoded if they are still compressed.
    #[must_use]
    pub fn pixels(&self) -> Option<RgbaImage> {
        match &self.image {
            IconData::Rgba(image) => Some(image.clone()),
            IconData::Png(bytes) => decode_png(bytes),
        }
    }
}

/// Decode a PNG stream to non-premultiplied RGBA8.
///
/// `EXPAND` turns palette and sub-byte grayscale images into plain RGB(A)
/// samples, `STRIP_16` narrows 16-bit samples to 8, and the remaining colour
/// types are widened here — so the caller always gets the one layout AppKit's
/// `NSBitmapImageRep` is told to expect.
#[must_use]
pub fn decode_png(bytes: &[u8]) -> Option<RgbaImage> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0_u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let data = buffer.get(..info.buffer_size())?;
    let pixels = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => rgb_to_rgba(data)?,
        png::ColorType::Grayscale => gray_to_rgba(data, 1)?,
        png::ColorType::GrayscaleAlpha => gray_to_rgba(data, 2)?,
        // `EXPAND` removes the palette; an indexed output here means the
        // transform did not run, so refuse rather than emit garbage.
        png::ColorType::Indexed => return None,
    };
    Some(RgbaImage {
        width: info.width,
        height: info.height,
        pixels,
    })
}

/// Widen RGB8 to RGBA8 with an opaque alpha.
fn rgb_to_rgba(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / 3 * 4);
    let (pixels, _) = data.as_chunks::<3>();
    for pixel in pixels {
        let [red, green, blue] = *pixel;
        out.extend_from_slice(&[red, green, blue, 0xFF]);
    }
    Some(out)
}

/// Widen grayscale (one or two channels) to RGBA8.
fn gray_to_rgba(data: &[u8], channels: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / channels * 4);
    for pixel in data.chunks_exact(channels) {
        let level = *pixel.first()?;
        let alpha = if channels == 2 { *pixel.get(1)? } else { 0xFF };
        out.extend_from_slice(&[level, level, level, alpha]);
    }
    Some(out)
}

/// Average `image` down (or repeat its pixels up) to `width` x `height`.
#[must_use]
pub fn resized(image: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    let span = |at: u32, from: u32, to: u32| {
        let start = u64::from(at) * u64::from(from) / u64::from(to);
        let end = (u64::from(at) + 1) * u64::from(from) / u64::from(to);
        start..end.max(start + 1)
    };
    let mut pixels = Vec::new();
    for y in 0..height {
        for x in 0..width {
            // Weighted by alpha, so that clear pixels do not darken the edge.
            let (mut color, mut alpha, mut count) = ([0_u64; 3], 0_u64, 0_u64);
            for from_y in span(y, image.height, height) {
                for from_x in span(x, image.width, width) {
                    let at = (from_y * u64::from(image.width) + from_x) * 4;
                    let pixel = usize::try_from(at)
                        .ok()
                        .and_then(|at| image.pixels.get(at..)?.first_chunk::<4>());
                    let &[r, g, b, a] = pixel.unwrap_or(&[0; 4]);
                    for (sum, part) in color.iter_mut().zip([r, g, b]) {
                        *sum += u64::from(part) * u64::from(a);
                    }
                    alpha += u64::from(a);
                    count += 1;
                }
            }
            let byte = |value: u64| u8::try_from(value).unwrap_or(u8::MAX);
            pixels.extend(color.map(|sum| byte(sum.checked_div(alpha).unwrap_or(0))));
            pixels.push(byte(alpha / count.max(1)));
        }
    }
    RgbaImage {
        width,
        height,
        pixels,
    }
}

/// The picture of `icon` at `width` x `height` (0 for its own size), as rows of
/// `0xAARRGGBB`.
fn sized(state: &mut WinApiState, icon: u64, (width, height): (u32, u32)) -> Option<Picture> {
    let icon = state.window_state().icons.get(icon)?;
    let side = |asked: u32| if asked == 0 { icon.side } else { asked };
    let (width, height) = (side(width).min(1024), side(height).min(1024));
    let image = resized(&icon.pixels()?, width, height);
    let (pixels, _) = image.pixels.as_chunks::<4>();
    let pixels = pixels
        .iter()
        .map(|&[red, green, blue, alpha]| u32::from_be_bytes([alpha, red, green, blue]))
        .collect();
    Some(Picture { width, pixels })
}

/// Rows of `0xAARRGGBB` pixels.
struct Picture {
    width: u32,
    pixels: Vec<u32>,
}

impl Picture {
    /// The pixels that show, each with its place when the corner is at `x`, `y`.
    fn placed(&self, x: i32, y: i32) -> impl Iterator<Item = (i32, i32, u32)> {
        let rows = self.pixels.chunks_exact(self.width.max(1) as usize);
        (y..).zip(rows).flat_map(move |(y, row)| {
            let visible = (x..).zip(row).filter(|&(_, pixel)| pixel >> 24 != 0);
            visible.map(move |(x, &pixel)| (x, y, pixel))
        })
    }
}

/// Draw `icon` with its corner at `x`, `y` of the client area of `info`.
pub(crate) fn draw_on_window(
    state: &mut WinApiState,
    info: &ResolvedWindow,
    icon: u64,
    (x, y): (i32, i32),
    size: (u32, u32),
) {
    let Some(picture) = sized(state, icon, size) else {
        return;
    };
    state.ensure_surface(info.hwnd, info.width, info.height);
    let bounds = |length: u32| i32::try_from(length).unwrap_or(i32::MAX);
    let (dc_w, dc_h) = (bounds(info.dc_w), bounds(info.dc_h));
    let Some(surface) = state.surface_mut(info.hwnd) else {
        return;
    };
    let (width, height) = (bounds(surface.width), bounds(surface.height));
    for (x, y, pixel) in picture.placed(x, y) {
        let (left, top) = (
            x.saturating_add(info.offset_x),
            y.saturating_add(info.offset_y),
        );
        let inside = (0..dc_w).contains(&x)
            && (0..dc_h).contains(&y)
            && (0..width).contains(&left)
            && (0..height).contains(&top);
        let at = i64::from(top) * i64::from(surface.stride) + i64::from(left);
        if inside
            && let Some(old) = usize::try_from(at)
                .ok()
                .and_then(|at| surface.pixels.get_mut(at))
        {
            *old = blend_pixel(pixel, *old, 0xFF, true) & 0x00FF_FFFF;
        }
    }
    let whole = IRect::from_xywh(0, 0, width, height);
    let rows = picture.pixels.len() / picture.width.max(1) as usize;
    let drawn = IRect::from_xywh(
        x.saturating_add(info.offset_x),
        y.saturating_add(info.offset_y),
        bounds(picture.width),
        i32::try_from(rows).unwrap_or(i32::MAX),
    );
    let drawn = crate::gdi32::intersect_rect(drawn, whole);
    if drawn.width() > 0 && drawn.height() > 0 {
        state.mark_dirty(info.hwnd, drawn);
    }
    state.publish_deferred(info.hwnd);
}

/// Draw `icon` on the window or 32-bit bitmap behind `dc`.
///
/// shortcut: a printed page gets no icon; draw on its canvas when a program
/// prints one.
pub(super) fn draw(
    ctx: &mut HandlerContext<'_>,
    dc: u64,
    icon: u64,
    (x, y): (i32, i32),
    size: (u32, u32),
) -> Result<()> {
    if let Some(info) = resolve_dest_info(ctx.state, dc) {
        draw_on_window(ctx.state, &info, icon, (x, y), size);
        return Ok(());
    }
    let Some(dib) = resolve_32bpp_dib(ctx.state, dc) else {
        return Ok(());
    };
    let Some(picture) = sized(ctx.state, icon, size) else {
        return Ok(());
    };
    for (x, y, pixel) in picture.placed(x, y) {
        if !(0..dib.width).contains(&x) || !(0..dib.height).contains(&y) {
            continue;
        }
        let row = if dib.top_down { y } else { dib.height - 1 - y };
        let at = i64::from(row) * i64::from(dib.stride) + i64::from(x) * 4;
        let at = dib.bits_va.saturating_add_signed(at);
        let old = read_u32(ctx.engine, at)?;
        write_u32(ctx.engine, at, blend_pixel(pixel, old, 0xFF, true))?;
    }
    Ok(())
}

/// The signed 32-bit value in the low half of an argument.
fn low(value: u64) -> i32 {
    (value as u32).cast_signed()
}

/// Handles `USER32.dll!DrawIcon(dc, x, y, icon)`, at the system's icon size.
pub(crate) fn handle_draw_icon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dc = engine.read_rcx()?;
    let at = (low(engine.read_rdx()?), low(engine.read_r8()?));
    let icon = engine.read_r9()?;
    let side = crate::dpi::scaled(super::icons::DEFAULT_SIDE).unsigned_abs();
    draw(ctx, dc, icon, at, (side, side))?;
    ctx.finish(1)
}

/// Handles `USER32.dll!DrawIconEx(dc, x, y, icon, width, height, step, brush,
/// flags)`. The step of an animated cursor, the flicker-free brush and drawing
/// only the mask are not looked at.
pub(crate) fn handle_draw_icon_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const DI_DEFAULTSIZE: u64 = 8;
    let engine = &mut *ctx.engine;
    let dc = engine.read_rcx()?;
    let at = (low(engine.read_rdx()?), low(engine.read_r8()?));
    let icon = engine.read_r9()?;
    let default = if arg(engine, 8)? & DI_DEFAULTSIZE != 0 {
        crate::dpi::scaled(super::icons::DEFAULT_SIDE).unsigned_abs()
    } else {
        0
    };
    let mut side = |index| -> Result<u32> {
        let asked = low(arg(engine, index)?);
        Ok(u32::try_from(asked)
            .ok()
            .filter(|&asked| asked != 0)
            .unwrap_or(default))
    };
    let size = (side(4)?, side(5)?);
    draw(ctx, dc, icon, at, size)?;
    ctx.finish(1)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// Encode RGBA8 pixels as a PNG (the format a 256 px RT_ICON entry uses).
    fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(pixels).expect("png pixels");
            writer.finish().expect("png finish");
        }
        out
    }

    #[test]
    fn decode_png_expands_to_rgba8() {
        let pixels = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 128, // half-transparent green
            0, 0, 255, 0, // fully transparent blue
            10, 20, 30, 255, // arbitrary
        ];
        let png = encode_png(2, 2, &pixels);
        let decoded = decode_png(&png).expect("decodes");
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(decoded.pixels, pixels);
        assert!(!decoded.is_uniform());
        // A truncated stream decodes to None, never a panic.
        for cut in 0..png.len() {
            let _decoded = decode_png(&png[..cut]);
        }
        assert!(decode_png(&[]).is_none());
    }

    #[test]
    fn halving_a_picture_averages_without_dark_edges() {
        // Two opaque red pixels, two clear black ones.
        let red = [200, 0, 0, 255];
        let image = RgbaImage {
            width: 2,
            height: 2,
            pixels: [red, red, [0; 4], [0; 4]].concat(),
        };
        assert_eq!(resized(&image, 1, 1).pixels, [200, 0, 0, 127]);
        let row = RgbaImage {
            width: 1,
            height: 1,
            pixels: red.to_vec(),
        };
        assert_eq!(resized(&row, 2, 1).pixels, [red, red].concat());
    }
}
