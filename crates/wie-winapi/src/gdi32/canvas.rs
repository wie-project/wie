//! The pixels behind a DC or a bitmap of any depth, as one color each.
//!
//! [`super::blit`] keeps the fast path, a 32-bit copy to a window. Every other
//! combination of source, destination and raster operation comes through here.

use anyhow::Result;

use super::blit::{IRect, ResolvedWindow, dest_rects, intersect_rect, resolve_dest_info};
use super::state::{DibSection, brush_color};
use crate::capability::PresentAccess as _;
use crate::guest_memory::{read_bytes, read_i32, read_u32};
use crate::handles::{Hbitmap, Hbrush, Hdc};
use crate::{HandlerContext, WinApiState};

const WHITE: u32 = 0x00ff_ffff;
const RGB: u32 = 0x00ff_ffff;

/// `x`, `y`, width and height; a negative size runs the other way.
pub(crate) type Span = (i32, i32, i32, i32);

/// The bytes of a row of `width` pixels, in whole units of `align` bits.
pub(super) fn row_stride(width: i32, depth: u16, align: i64) -> i64 {
    (i64::from(width) * i64::from(depth) + align - 1) / align * (align / 8)
}

/// A picture in guest memory.
#[derive(Debug, Clone)]
pub(crate) struct Image {
    bits_va: u64,
    stride: i64,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(super) top_down: bool,
    depth: u16,
    /// Six bits of green in a 16-bit pixel instead of five.
    green_six: bool,
    /// What the numbers of a picture of 8 bits or fewer stand for.
    colors: Vec<u32>,
    /// A monochrome `CreateBitmap`: its bits take the colors of the DC they are
    /// copied to.
    mono: bool,
}

impl Image {
    pub(super) fn of_dib(dib: &DibSection) -> Self {
        Self {
            bits_va: dib.bits_va,
            stride: i64::from(dib.stride),
            width: dib.width,
            height: i32::try_from(dib.height.unsigned_abs()).unwrap_or(0),
            top_down: dib.height < 0,
            depth: dib.bit_count,
            green_six: false,
            colors: dib.color_table.clone(),
            mono: dib.device && dib.bit_count == 1,
        }
    }

    pub(crate) fn of_bitmap(state: &mut WinApiState, bitmap: u64) -> Option<Self> {
        let dib = state.gdi_state().find_dib(Hbitmap::from(bitmap))?;
        Some(Self::of_dib(dib))
    }

    /// The picture a `BITMAPINFO` describes, with its pixels at `bits_va`, or
    /// right behind the header when that is `None`. `None` for a compressed one.
    pub(crate) fn of_info(
        engine: &mut dyn wie_cpu::CpuEngine,
        info: u64,
        bits_va: Option<u64>,
    ) -> Result<Option<Self>> {
        const HEADER: u32 = 40;
        const BI_BITFIELDS: u32 = 3;
        let at = |offset: u64| info.saturating_add(offset);
        if info == 0 || read_u32(engine, info)? < HEADER {
            return Ok(None);
        }
        let header = read_u32(engine, info)?;
        let (width, height) = (read_i32(engine, at(4))?, read_i32(engine, at(8))?);
        let depth = u16::try_from(read_u32(engine, at(12))? >> 16)?;
        let compression = read_u32(engine, at(16))?;
        let fields = compression == BI_BITFIELDS;
        let known = matches!(depth, 1 | 4 | 8 | 16 | 24 | 32) && (compression == 0 || fields);
        if width <= 0 || height == 0 || !known {
            return Ok(None);
        }
        let green_six = fields && depth == 16 && read_u32(engine, at(44))? == 0x07e0;
        // Only the shortest header has the masks behind it rather than inside.
        let masks = if fields && header == HEADER { 12 } else { 0 };
        let palette = at(u64::from(header) + masks);
        let used = u64::from(read_u32(engine, at(32))?).min(256);
        let count = match depth {
            1 | 4 | 8 if used == 0 => 1 << depth,
            _ => used,
        };
        let mut colors = Vec::new();
        if depth <= 8 {
            for index in 0..count {
                colors.push(read_u32(engine, palette.saturating_add(index * 4))? & RGB);
            }
        }
        Ok(Some(Self {
            bits_va: bits_va.unwrap_or_else(|| palette.saturating_add(count * 4)),
            stride: row_stride(width, depth, 32),
            width,
            height: i32::try_from(height.unsigned_abs())?,
            top_down: height < 0,
            depth,
            green_six,
            colors,
            mono: false,
        }))
    }

    /// The row that line `index` of the memory belongs to: the last one when the
    /// bottom row comes first.
    pub(super) fn lines_at(&self, index: i32) -> i32 {
        if self.top_down {
            index
        } else {
            self.height - 1 - index
        }
    }

    /// Put the colors of `from` behind the header at `info`, whose picture has
    /// numbered colors.
    pub(super) fn write_colors(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        info: u64,
        from: &Self,
    ) -> Result<()> {
        let mut at = info.saturating_add(u64::from(read_u32(engine, info)?));
        let own = if from.depth == self.depth && !from.colors.is_empty() {
            from.colors.clone()
        } else {
            super::state::default_dib_color_table(self.depth)
        };
        self.colors = own.into_iter().take(self.colors.len()).collect();
        for &color in &self.colors {
            crate::guest_memory::write_u32(engine, at, color)?;
            at = at.saturating_add(4);
        }
        Ok(())
    }

    /// The address of row `y`, counted from the top.
    fn row_va(&self, y: i32) -> u64 {
        let row = if self.top_down {
            y
        } else {
            self.height - 1 - y
        };
        self.bits_va
            .saturating_add_signed(i64::from(row) * self.stride)
    }

    /// The bytes of row `y`; empty outside the picture.
    fn row_bytes(&self, engine: &mut dyn wie_cpu::CpuEngine, y: i32) -> Result<Vec<u8>> {
        if !(0..self.height).contains(&y) {
            return Ok(Vec::new());
        }
        let length = row_stride(self.width, self.depth, 8);
        let mut bytes = vec![0; usize::try_from(length)?];
        read_bytes(engine, self.row_va(y), &mut bytes)?;
        Ok(bytes)
    }

    /// The colors of row `y`, counted from the top; empty outside the picture.
    pub(crate) fn row(&self, engine: &mut dyn wie_cpu::CpuEngine, y: i32) -> Result<Vec<u32>> {
        let bytes = self.row_bytes(engine, y)?;
        let width = usize::try_from(self.width)?;
        let color = |index: u8| {
            let known = self.colors.get(usize::from(index)).copied();
            known.unwrap_or(if index == 0 { 0 } else { WHITE })
        };
        Ok(match self.depth {
            32 => bytes
                .as_chunks()
                .0
                .iter()
                .map(|p| u32::from_le_bytes(*p))
                .collect(),
            24 => {
                let pixels = bytes.as_chunks::<3>().0.iter();
                pixels
                    .map(|&[b, g, r]| u32::from_be_bytes([0, r, g, b]))
                    .collect()
            }
            16 => {
                let pixels = bytes.as_chunks().0.iter();
                pixels.map(|p| self.widen(u16::from_le_bytes(*p))).collect()
            }
            8 => bytes.iter().copied().map(color).collect(),
            depth => {
                let depth = u32::from(depth);
                let mask = (1_u16 << depth) - 1;
                let places = (0..8 / depth).map(|at| 8 - depth * (at + 1));
                let indices = bytes.iter().flat_map(|&byte| {
                    let part = move |shift: u32| (u16::from(byte) >> shift) & mask;
                    places.clone().map(part)
                });
                indices
                    .take(width)
                    .map(|index| color(index.to_le_bytes()[0]))
                    .collect()
            }
        })
    }

    fn widen(&self, pixel: u16) -> u32 {
        let pixel = u32::from(pixel);
        let green = if self.green_six { 6 } else { 5 };
        let part = |shift: u32, bits: u32| {
            let value = (pixel >> shift) & ((1 << bits) - 1);
            value * 255 / ((1 << bits) - 1)
        };
        part(5 + green, 5) << 16 | part(5, green) << 8 | part(0, 5)
    }

    fn narrow(&self, color: u32) -> u16 {
        let green = if self.green_six { 6 } else { 5 };
        let part = |shift: u32, bits: u32| (color >> shift & 0xff) >> (8 - bits);
        let pixel = part(16, 5) << (5 + green) | part(8, green) << 5 | part(0, 5);
        u16::try_from(pixel).unwrap_or(0)
    }

    /// The number of the color closest to `color`.
    fn index_of(&self, color: u32) -> u8 {
        let defaults = [0, WHITE];
        let colors = if self.colors.is_empty() {
            &defaults[..]
        } else {
            &self.colors
        };
        let distance = |known: u32| -> i32 {
            let part = |of: u32, shift: u32| i32::from((of >> shift).to_le_bytes()[0]);
            let side = |shift| part(known, shift) - part(color, shift);
            [0, 8, 16].map(side).iter().map(|side| side * side).sum()
        };
        let closest = (0..).zip(colors).min_by_key(|(_, known)| distance(**known));
        closest.map_or(0, |(index, _)| index)
    }

    /// Put `colors` into row `y` from column `x` on, both inside the picture.
    pub(crate) fn put_row(
        &self,
        engine: &mut dyn wie_cpu::CpuEngine,
        (x, y): (i32, i32),
        colors: &[u32],
    ) -> Result<()> {
        if colors.is_empty() || !(0..self.height).contains(&y) || x < 0 {
            return Ok(());
        }
        let left = i64::from(x) * i64::from(self.depth) / 8;
        let start = self.row_va(y).saturating_add_signed(left);
        let bytes: Vec<u8> = match self.depth {
            32 => colors
                .iter()
                .flat_map(|color| color.to_le_bytes())
                .collect(),
            24 => {
                let pixels = colors.iter().map(|color| color.to_le_bytes());
                pixels.flat_map(|[b, g, r, _]| [b, g, r]).collect()
            }
            16 => {
                let pixels = colors.iter().map(|&color| self.narrow(color));
                pixels.flat_map(u16::to_le_bytes).collect()
            }
            8 => colors.iter().map(|&color| self.index_of(color)).collect(),
            depth => {
                // Pixels share bytes with their neighbors.
                let depth = usize::from(depth);
                let first = usize::try_from(x)? * depth % 8;
                let mut bytes = vec![0; (first + colors.len() * depth).div_ceil(8)];
                read_bytes(engine, start, &mut bytes)?;
                for (index, &color) in colors.iter().enumerate() {
                    let bit = first + index * depth;
                    let shift = 8 - depth - bit % 8;
                    let mask = 0xff_u8 >> (8 - depth) << shift;
                    if let Some(byte) = bytes.get_mut(bit / 8) {
                        *byte = *byte & !mask | self.index_of(color) << shift;
                    }
                }
                bytes
            }
        };
        crate::guest_memory::write_bytes(engine, start, &bytes)
    }
}

/// What a DC draws on or is read from.
enum Canvas {
    Image(Image),
    Window(ResolvedWindow),
}

impl Canvas {
    fn of_dc(state: &mut WinApiState, hdc: u64) -> Option<Self> {
        let bitmap = state.gdi_state().find_dc(Hdc::from(hdc))?.selected_bitmap;
        if let Some(bitmap) = bitmap {
            return Image::of_bitmap(state, bitmap.as_u64()).map(Self::Image);
        }
        resolve_dest_info(state, hdc).map(Self::Window)
    }

    fn bounds(&self) -> IRect {
        let side = |length: u32| i32::try_from(length).unwrap_or(i32::MAX);
        match self {
            Self::Image(image) => IRect::from_xywh(0, 0, image.width, image.height),
            Self::Window(window) => IRect::from_xywh(0, 0, side(window.dc_w), side(window.dc_h)),
        }
    }

    fn row(
        &self,
        engine: &mut dyn wie_cpu::CpuEngine,
        state: &mut WinApiState,
        y: i32,
    ) -> Result<Vec<u32>> {
        let window = match self {
            Self::Image(image) => return image.row(engine, y),
            Self::Window(window) => window,
        };
        let Some(surface) = state.surface_mut(window.hwnd) else {
            return Ok(Vec::new());
        };
        let pixel = |x: u32| {
            let x = i64::from(window.offset_x) + i64::from(x);
            let y = i64::from(window.offset_y) + i64::from(y);
            let inside = (0..i64::from(surface.width)).contains(&x)
                && (0..i64::from(surface.height)).contains(&y);
            let at = usize::try_from(y * i64::from(surface.stride) + x).ok();
            at.filter(|_| inside)
                .and_then(|at| surface.pixels.get(at))
                .map_or(0, |pixel| pixel & RGB)
        };
        Ok((0..window.dc_w).map(pixel).collect())
    }
}

/// Put `rows` on a window with their corner at `x`, `y` of its client area,
/// except where its children are.
pub(crate) fn put_on_window(
    state: &mut WinApiState,
    window: &ResolvedWindow,
    (x, y): (i32, i32),
    rows: &[Vec<u32>],
) {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let size = |length: usize| i32::try_from(length).unwrap_or(i32::MAX);
    let pieces = dest_rects(state, window, x, y, size(width), size(rows.len()));
    state.ensure_surface(window.hwnd, window.width, window.height);
    for piece in pieces {
        let Some(surface) = state.surface_mut(window.hwnd) else {
            return;
        };
        let whole = IRect::from_xywh(
            0,
            0,
            size(surface.width as usize),
            size(surface.height as usize),
        );
        let placed = IRect::from_xywh(
            piece.left.saturating_add(window.offset_x),
            piece.top.saturating_add(window.offset_y),
            piece.width(),
            piece.height(),
        );
        let shown = intersect_rect(placed, whole);
        if shown.width() <= 0 || shown.height() <= 0 {
            continue;
        }
        let from = |at: i32, offset: i32, start: i32| usize::try_from(at - offset - start).ok();
        let left = from(shown.left, window.offset_x, x);
        for at in shown.top..shown.bottom {
            let row = from(at, window.offset_y, y).and_then(|row| rows.get(row));
            let colors = left.and_then(|left| row?.get(left..));
            let start = i64::from(at) * i64::from(surface.stride) + i64::from(shown.left);
            let slots = usize::try_from(start)
                .ok()
                .and_then(|start| surface.pixels.get_mut(start..));
            let (Some(colors), Some(slots)) = (colors, slots) else {
                continue;
            };
            let length = usize::try_from(shown.width()).unwrap_or(0);
            for (slot, color) in slots.iter_mut().zip(colors).take(length) {
                *slot = color & RGB;
            }
        }
        state.mark_dirty(window.hwnd, shown);
    }
    state.publish_deferred(window.hwnd);
}

/// The place in the source of each of `length` steps along one side.
fn places(from: i32, from_length: i32, length: i32, flipped: bool) -> impl Fn(i32) -> i32 {
    move |step| {
        let step = if flipped { length - 1 - step } else { step };
        let along = i64::from(step) * i64::from(from_length) / i64::from(length.max(1));
        from.saturating_add(i32::try_from(along).unwrap_or(i32::MAX))
    }
}

/// `start` and a positive length, and whether the length was negative.
fn forward(start: i32, length: i32) -> (i32, i32, bool) {
    if length < 0 {
        let start = start.saturating_add(length).saturating_add(1);
        (start, length.saturating_neg(), true)
    } else {
        (start, length, false)
    }
}

/// Where the source pixels of [`combine`] come from.
pub(crate) enum Source {
    /// Another DC.
    Dc(u64),
    /// A picture in memory.
    Image(Image),
}

/// Give each pixel of `to` the color `mix(source, destination)`, scaled to the
/// nearest pixel of `from`; `false` when a side has no pixels.
pub(crate) fn combine(
    ctx: &mut HandlerContext<'_>,
    hdc: u64,
    to: Span,
    source: Option<(Source, Span)>,
    mix: impl Fn(u32, u32) -> u32,
) -> Result<bool> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let Some(canvas) = Canvas::of_dc(state, hdc) else {
        return Ok(false);
    };
    let (x, width, flip_x) = forward(to.0, to.2);
    let (y, height, flip_y) = forward(to.1, to.3);
    let area = intersect_rect(IRect::from_xywh(x, y, width, height), canvas.bounds());
    if area.width() <= 0 || area.height() <= 0 {
        return Ok(true);
    }
    let mono_canvas = matches!(&canvas, Canvas::Image(image) if image.mono);

    // The whole source first: it may be what is drawn on.
    let mut drawn: Vec<Vec<Option<u32>>> = Vec::new();
    if let Some((source, from)) = source {
        let (picture, colors_dc) = match source {
            Source::Dc(dc) => (Canvas::of_dc(state, dc), dc),
            Source::Image(image) => (Some(Canvas::Image(image)), hdc),
        };
        let Some(picture) = picture else {
            return Ok(false);
        };
        let mono = matches!(&picture, Canvas::Image(image) if image.mono);
        let colors = |state: &mut WinApiState, dc: u64| {
            let dc = state.gdi_state().find_dc(Hdc::from(dc));
            dc.map_or((0, WHITE), |dc| (dc.text_color & RGB, dc.bk_color & RGB))
        };
        // Set bits are background, both ways.
        let (ink, paper) = colors(state, hdc);
        let (_, source_paper) = colors(state, colors_dc);
        let translate = |color: u32| match (mono, mono_canvas) {
            (true, false) if color & RGB == 0 => ink,
            (true, false) => paper,
            (false, true) if color & RGB == source_paper => WHITE,
            (false, true) => 0,
            _ => color,
        };
        let (from_x, from_width, back_x) = forward(from.0, from.2);
        let (from_y, from_height, back_y) = forward(from.1, from.3);
        let column = places(from_x, from_width, width, flip_x != back_x);
        let line = places(from_y, from_height, height, flip_y != back_y);
        let mut held = (None, Vec::new());
        for at in area.top..area.bottom {
            let row = line(at - y);
            if held.0 != Some(row) {
                held = (Some(row), picture.row(engine, state, row)?);
            }
            let pixel = |at: i32| {
                let column = usize::try_from(column(at - x)).ok()?;
                held.1.get(column).copied().map(translate)
            };
            drawn.push((area.left..area.right).map(pixel).collect());
        }
    } else {
        let columns = usize::try_from(area.width())?;
        drawn.resize(usize::try_from(area.height())?, vec![Some(0); columns]);
    }

    let left = usize::try_from(area.left)?;
    let mut rows = Vec::with_capacity(drawn.len());
    for (at, colors) in (area.top..).zip(drawn) {
        let old = canvas.row(engine, state, at)?;
        let old = old.into_iter().skip(left).chain(std::iter::repeat(0));
        let mixed = colors.into_iter().zip(old);
        rows.push(
            mixed
                .map(|(new, old)| new.map_or(old, |new| mix(new, old)))
                .collect::<Vec<u32>>(),
        );
    }
    match &canvas {
        Canvas::Window(window) => put_on_window(state, window, (area.left, area.top), &rows),
        Canvas::Image(image) => {
            for (at, row) in (area.top..).zip(&rows) {
                image.put_row(engine, (area.left, at), row)?;
            }
        }
    }
    Ok(true)
}

/// The value of a raster operation: bit `4p + 2s + d` of its code, for each bit
/// of the pattern, the source and the destination.
const fn rop3(code: u8, pattern: u32, source: u32, destination: u32) -> u32 {
    let mut value = 0;
    let mut index = 0;
    while index < 8 {
        if code >> index & 1 != 0 {
            value |= (if index & 4 != 0 { pattern } else { !pattern })
                & (if index & 2 != 0 { source } else { !source })
                & (if index & 1 != 0 {
                    destination
                } else {
                    !destination
                });
        }
        index += 1;
    }
    value
}

/// `BitBlt`, `StretchBlt` and `PatBlt` with any raster operation.
pub(crate) fn raster(
    ctx: &mut HandlerContext<'_>,
    hdc: u64,
    to: Span,
    source: Option<(Source, Span)>,
    rop: u32,
) -> Result<bool> {
    let code = rop.to_le_bytes()[2];
    let brush = ctx.state.gdi_state().find_dc(Hdc::from(hdc));
    let brush = brush.and_then(|dc| dc.selected_brush);
    let brush = brush.unwrap_or(Hbrush::from(super::state::STOCK_WHITE_BRUSH_HANDLE));
    let takes_pattern = (code >> 4 ^ code) & 0x0f != 0;
    let pattern = brush_color(ctx.state, brush);
    if takes_pattern && pattern.is_none() {
        return Ok(true);
    }
    let pattern = pattern.unwrap_or(0);
    let takes_source = (code >> 2 ^ code) & 0x33 != 0;
    let source = source.filter(|_| takes_source);
    combine(ctx, hdc, to, source, |new, old| {
        rop3(code, pattern, new, old)
    })
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests fail loudly")]
mod tests {
    use super::*;
    use crate::gdi32::state::{DcKind, objects::new_bitmap};
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine as _;

    #[test]
    fn raster_operations_follow_their_truth_table() {
        let (pattern, source, old) = (0xf0f0, 0xcccc, 0xaaaa);
        assert_eq!(rop3(0xcc, pattern, source, old), source, "SRCCOPY");
        assert_eq!(rop3(0x88, pattern, source, old), source & old, "SRCAND");
        assert_eq!(rop3(0xee, pattern, source, old), source | old, "SRCPAINT");
        assert_eq!(rop3(0x66, pattern, source, old), source ^ old, "SRCINVERT");
        assert_eq!(rop3(0x55, pattern, source, old), !old, "DSTINVERT");
        assert_eq!(rop3(0xf0, pattern, source, old), pattern, "PATCOPY");
    }

    /// The way programs without alpha draw an icon: black out its shape through
    /// a one-bit mask, then add its colors.
    #[test]
    fn a_masked_picture_leaves_what_is_around_it() {
        const SRCAND: u32 = 0x0088_00c6;
        const SRCPAINT: u32 = 0x00ee_0086;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let mut canvas = |depth: u16, colors: &[u32]| {
            let bitmap = new_bitmap(&mut engine, &mut state, (2, -2), depth, true)
                .expect("the heap has room");
            let image = Image::of_bitmap(&mut state, bitmap).expect("bitmap");
            for (y, row) in (0..).zip(colors.chunks(2)) {
                image.put_row(&mut engine, (0, y), row).expect("row");
            }
            let dc = state.gdi_state().alloc_dc(DcKind::Memory);
            if let Some(record) = state.gdi_state().find_dc_mut(dc) {
                record.selected_bitmap = Some(bitmap.into());
                (record.text_color, record.bk_color) = (0, WHITE);
            }
            (dc.as_u64(), image)
        };
        let (screen, shown) = canvas(32, &[0x11_2233; 4]);
        let (mask, bits) = canvas(1, &[WHITE, 0, 0, WHITE]);
        let (picture, _) = canvas(32, &[0, 0xaa_0000, 0x00_bb00, 0]);
        assert_eq!(bits.row(&mut engine, 0).expect("row"), [WHITE, 0]);

        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        let whole = (0, 0, 2, 2);
        for (from, rop) in [(mask, SRCAND), (picture, SRCPAINT)] {
            let source = Some((Source::Dc(from), whole));
            assert!(raster(&mut ctx, screen, whole, source, rop).expect("raster"));
        }
        let rows = [0, 1].map(|y| shown.row(&mut engine, y).expect("row"));
        assert_eq!(rows, [[0x11_2233, 0xaa_0000], [0x00_bb00, 0x11_2233]]);
    }

    #[test]
    fn a_picture_is_scaled_and_mirrored() {
        let column = places(0, 2, 4, false);
        assert_eq!([0, 1, 2, 3].map(column), [0, 0, 1, 1]);
        let column = places(10, 4, 4, true);
        assert_eq!([0, 1, 2, 3].map(column), [13, 12, 11, 10]);
        assert_eq!(forward(9, -10), (0, 10, true));
    }

    #[test]
    fn a_copied_bitmap_has_its_own_pixels() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let bitmap =
            new_bitmap(&mut engine, &mut state, (2, -1), 32, true).expect("the heap has room");
        let image = Image::of_bitmap(&mut state, bitmap).expect("bitmap");
        image.put_row(&mut engine, (0, 0), &[1, 2]).expect("row");
        // CopyImage(bitmap, IMAGE_BITMAP, 4, 0, 0): twice as wide.
        engine.write_rcx(bitmap).expect("rcx");
        engine.write_rdx(0).expect("rdx");
        engine.write_r8(4).expect("r8");
        engine.write_r9(0).expect("r9");
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        let copy = crate::user32::icons::handle_copy_image(&mut ctx)
            .expect("CopyImage")
            .return_value;
        assert_ne!((copy, copy), (0, bitmap));
        image.put_row(&mut engine, (0, 0), &[9, 9]).expect("row");
        let copy = Image::of_bitmap(&mut state, copy).expect("copy");
        assert_eq!(copy.row(&mut engine, 0).expect("row"), [1, 1, 2, 2]);
    }
}
