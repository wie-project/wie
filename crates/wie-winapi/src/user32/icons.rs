//! The pictures behind `HICON` and `HCURSOR`.
//!
//! A handle made from something that cannot be decoded stays one of the shared
//! placeholder handles, which the host shows as the arrow or the program's own
//! icon.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use wie_pe::resources::{IconData, RgbaImage, decode_icon};

use super::{BLANK_CURSOR_HANDLE, FAKE_CURSOR_HANDLE, FAKE_ICON_HANDLE};
use crate::gdi32::{canvas::Image, new_bitmap};
use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The first handle this module gives out, past the system color brushes.
const ICON_HANDLE_BASE: u64 = 0x0000_0000_6602_0000;

/// `RT_CURSOR`, `RT_ICON`, `RT_GROUP_CURSOR`, `RT_GROUP_ICON`.
const RT_CURSOR: u16 = 1;
pub(super) const RT_ICON: u16 = 3;
const RT_GROUP_CURSOR: u16 = 12;
pub(super) const RT_GROUP_ICON: u16 = 14;

/// The size of an icon or cursor at 96 DPI when the caller names none.
pub(super) const DEFAULT_SIDE: i32 = 32;
/// No icon is larger than this on a side.
pub(super) const MAX_SIDE: i32 = 1024;

/// One icon or cursor.
#[derive(Clone, PartialEq, Eq)]
pub struct Icon {
    /// The pixels, in the best size the program offered.
    pub image: IconData,
    /// The width the guest sees, in its own pixels; `image` may be finer.
    pub side: u32,
    /// The point of a cursor that touches the screen, in pixels of `image`.
    pub hotspot: (u32, u32),
}

impl std::fmt::Debug for Icon {
    /// Without the pixels, which would fill a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Icon({} at {:?})", self.side, self.hotspot)
    }
}

/// What a shared handle was loaded from: module, name and size.
type Source = (u64, String, bool, u32);

/// The live icons and cursors of the process.
#[derive(Debug, Clone, Default)]
pub struct IconStore {
    icons: HashMap<u64, Arc<Icon>>,
    shared: HashMap<Source, u64>,
    made: u64,
}

impl IconStore {
    pub(crate) fn get(&self, handle: u64) -> Option<Arc<Icon>> {
        self.icons.get(&handle).cloned()
    }

    pub(crate) fn add(&mut self, icon: Arc<Icon>) -> u64 {
        let handle = ICON_HANDLE_BASE + self.made * 4;
        self.made += 1;
        let _previous = self.icons.insert(handle, icon);
        handle
    }

    /// Forget `handle`, unless `LoadIcon` or `LoadCursor` shares it.
    fn remove(&mut self, handle: u64) {
        if !self.shared.values().any(|&shared| shared == handle) {
            let _removed = self.icons.remove(&handle);
        }
    }
}

/// The pictures of a `GRPICONDIR` or `GRPCURSORDIR`: side, colour depth and id.
pub(super) fn group_entries(group: &[u8]) -> Vec<(u32, u16, u16)> {
    let word = |entry: &[u8], at: usize| {
        entry
            .get(at..at + 2)
            .map_or(0, |bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
    };
    let cursors = word(group, 2) == 2;
    group
        .get(6..)
        .unwrap_or_default()
        .chunks_exact(14)
        .take(usize::from(word(group, 4)))
        .map(|entry| {
            let side = if cursors {
                word(entry, 0)
            } else {
                match entry[0] {
                    0 => 256,
                    side => u16::from(side),
                }
            };
            (u32::from(side), word(entry, 6), word(entry, 12))
        })
        .collect()
}

/// The id of the smallest picture that is at least `side` wide, or else of the
/// largest one; the deepest colours win a tie.
pub(super) fn best_entry(entries: &[(u32, u16, u16)], side: u32) -> Option<u16> {
    let key = |&&(width, depth, _): &&(u32, u16, u16)| {
        let missing = side.saturating_sub(width);
        (missing, width, std::cmp::Reverse(depth))
    };
    entries.iter().min_by_key(key).map(|&(_, _, id)| id)
}

/// An `RT_CURSOR` payload: the hotspot, then a picture as in `RT_ICON`.
fn decode_cursor(bytes: &[u8]) -> Option<(IconData, (u32, u32))> {
    let (head, picture) = bytes.split_at_checked(4)?;
    let hotspot = (
        u32::from(u16::from_le_bytes([head[0], head[1]])),
        u32::from(u16::from_le_bytes([head[2], head[3]])),
    );
    let mut image = decode_icon(picture)?;
    let depth = picture.get(14).copied().unwrap_or(32);
    if let IconData::Rgba(image) = &mut image
        && depth < 32
    {
        // A pixel that is masked out and has a colour inverts the screen,
        // which macOS cannot do: black keeps an I-beam visible.
        for pixel in image.pixels.as_chunks_mut::<4>().0 {
            if pixel[3] == 0 && pixel[..3] != [0, 0, 0] {
                *pixel = [0, 0, 0, 0xFF];
            }
        }
    }
    Some((image, hotspot))
}

/// Read the picture `name` of `module` that suits `side` guest pixels.
fn from_resource(
    ctx: &mut HandlerContext<'_>,
    (module, name, wide): (u64, u64, bool),
    cursor: bool,
    side: u32,
) -> Result<Option<Icon>> {
    let environment = ctx.environment;
    let (group_type, picture_type) = if cursor {
        (RT_GROUP_CURSOR, RT_CURSOR)
    } else {
        (RT_GROUP_ICON, RT_ICON)
    };
    let Some((group, _)) = crate::kernel32::module::module_resource(
        ctx.engine,
        ctx.state,
        environment,
        (module, name, wide),
        group_type,
    )?
    else {
        return Ok(None);
    };
    // An icon is shown on a Retina display, where twice the pixels are sharp. A
    // cursor's shape is drawn for its size.
    let wanted = if cursor { side } else { side * 2 };
    let Some(id) = best_entry(&group_entries(&group), wanted) else {
        return Ok(None);
    };
    let picture = crate::kernel32::module::module_resource(
        ctx.engine,
        ctx.state,
        environment,
        (module, u64::from(id), true),
        picture_type,
    )?;
    Ok(picture.and_then(|(bytes, _)| {
        let (image, hotspot) = if cursor {
            decode_cursor(&bytes)?
        } else {
            (decode_icon(&bytes)?, (0, 0))
        };
        Some(Icon {
            image,
            side,
            hotspot,
        })
    }))
}

/// Load an icon or cursor resource; `side` is in guest pixels. `None` when the
/// module has no such picture.
///
/// shortcut: an `.ico` or `.cur` file (`LR_LOADFROMFILE`) is not read; add it
/// when a program shows the placeholder for one.
pub(crate) fn load(
    ctx: &mut HandlerContext<'_>,
    (module, name, wide): (u64, u64, bool),
    cursor: bool,
    side: u64,
) -> Result<Option<u64>> {
    let side = i32::try_from(side & 0xffff_ffff)
        .ok()
        .filter(|side| (1..=MAX_SIDE).contains(side))
        .unwrap_or_else(|| crate::dpi::scaled(DEFAULT_SIDE));
    let side = side.unsigned_abs();
    let label = if name >> 16 == 0 {
        format!("#{name}")
    } else if wide {
        super::read_guest_utf16_lossy(ctx.engine, name, 260)?
    } else {
        super::read_guest_ansi_lossy(ctx.engine, name, 260)?
    };
    let source = (module, label, cursor, side);
    if let Some(&handle) = ctx.state.window_state().icons.shared.get(&source) {
        return Ok(Some(handle));
    }
    let Some(icon) = from_resource(ctx, (module, name, wide), cursor, side)? else {
        return Ok(None);
    };
    let store = &mut ctx.state.window_state().icons;
    let handle = store.add(Arc::new(icon));
    let _previous = store.shared.insert(source, handle);
    Ok(Some(handle))
}

/// A copy of an icon whose three classic grays are those of a dialog, which is
/// how old toolbar pictures blend in.
///
/// shortcut: Windows leaves pictures of more than 256 colors alone; keep the
/// depth in [`Icon`] when one of those comes out wrong.
pub(super) fn with_system_grays(ctx: &mut HandlerContext<'_>, handle: u64) -> Option<u64> {
    const COLOR_3DFACE: u32 = 15;
    let icon = ctx.state.window_state().icons.get(handle)?;
    let mut image = icon.pixels()?;
    let grays = [
        ([0x80; 3], super::COLOR_BTNSHADOW),
        ([0xc0; 3], COLOR_3DFACE),
        ([0xdf; 3], super::COLOR_3DLIGHT),
    ];
    for [red, green, blue, _] in image.pixels.as_chunks_mut::<4>().0 {
        let found = grays
            .iter()
            .find(|(gray, _)| *gray == [*red, *green, *blue]);
        if let Some((_, color)) = found {
            [*blue, *green, *red, _] = super::sys_color(*color).to_le_bytes();
        }
    }
    let icon = Icon {
        image: IconData::Rgba(image),
        ..*icon
    };
    Some(ctx.state.window_state().icons.add(Arc::new(icon)))
}

/// Keep a picture the program made and answer its handle.
fn made(ctx: &mut HandlerContext<'_>, image: RgbaImage, hotspot: (u32, u32)) -> u64 {
    let icon = Icon {
        side: image.width,
        image: IconData::Rgba(image),
        hotspot,
    };
    ctx.state.window_state().icons.add(Arc::new(icon))
}

fn read_bytes(engine: &mut dyn wie_cpu::CpuEngine, at: u64, length: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![0; length];
    crate::guest_memory::read_bytes(engine, at, &mut bytes)?;
    Ok(bytes)
}

/// Handles `USER32.dll!CreateIconFromResource` and its `Ex` form, whose size
/// arguments the picture's own size replaces.
pub fn handle_create_icon_from_resource(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// More than any picture takes.
    const MAX_BYTES: u64 = 16 << 20;
    let bits = ctx.engine.read_rcx()?;
    let length = ctx.engine.read_rdx()? & 0xffff_ffff;
    let is_icon = ctx.engine.read_r8()? & 0xffff_ffff != 0;
    if bits == 0 || length == 0 || length > MAX_BYTES {
        return ctx.finish(0);
    }
    let bytes = read_bytes(ctx.engine, bits, usize::try_from(length)?)?;
    let picture = if is_icon {
        decode_icon(&bytes).map(|image| (image, (0, 0)))
    } else {
        decode_cursor(&bytes)
    };
    let Some((image, hotspot)) = picture else {
        return ctx.finish(if is_icon {
            FAKE_ICON_HANDLE
        } else {
            FAKE_CURSOR_HANDLE
        });
    };
    let side = match &image {
        IconData::Rgba(image) => image.width,
        // `IHDR` starts with the width.
        IconData::Png(bytes) => bytes
            .get(16..20)
            .and_then(|width| width.try_into().ok())
            .map_or(256, u32::from_be_bytes),
    };
    let icon = Arc::new(Icon {
        image,
        side,
        hotspot,
    });
    let handle = ctx.state.window_state().icons.add(icon);
    ctx.finish(handle)
}

/// The rows of a bitmap no larger than an icon, top row first.
fn bitmap_rows(ctx: &mut HandlerContext<'_>, bitmap: u64) -> Result<Option<Vec<Vec<u32>>>> {
    let sides = 1..=MAX_SIDE;
    let image = Image::of_bitmap(ctx.state, bitmap);
    let Some(image) =
        image.filter(|image| sides.contains(&image.width) && sides.contains(&image.height))
    else {
        return Ok(None);
    };
    let rows = (0..image.height).map(|y| image.row(ctx.engine, y));
    rows.collect::<Result<_>>().map(Some)
}

/// The picture of an `ICONINFO`: its color bitmap with either its own alpha or
/// the mask's, or for a monochrome icon the two halves of the mask.
fn bitmaps_to_image(
    ctx: &mut HandlerContext<'_>,
    mask: u64,
    color: u64,
) -> Result<Option<RgbaImage>> {
    let Some(mut mask) = bitmap_rows(ctx, mask)? else {
        return Ok(None);
    };
    let color = if color == 0 {
        mask.split_off(mask.len() / 2)
    } else if let Some(color) = bitmap_rows(ctx, color)? {
        color
    } else {
        return Ok(None);
    };
    let has_alpha = color.iter().flatten().any(|pixel| pixel >> 24 != 0);
    let width = color.first().map_or(0, Vec::len);
    let clear = |x: usize, y: usize| {
        let bit = mask.get(y).and_then(|row| row.get(x));
        bit.is_some_and(|bit| bit & 0x00ff_ffff != 0)
    };
    let mut pixels = Vec::with_capacity(width * color.len() * 4);
    for (y, row) in color.iter().enumerate() {
        for (x, pixel) in row.iter().enumerate() {
            let [alpha, red, green, blue] = pixel.to_be_bytes();
            let alpha = match (has_alpha, clear(x, y)) {
                (true, _) => alpha,
                (false, true) => 0,
                (false, false) => 0xff,
            };
            pixels.extend([red, green, blue, alpha]);
        }
    }
    Ok(Some(RgbaImage {
        width: u32::try_from(width)?,
        height: u32::try_from(color.len())?,
        pixels,
    }))
}

/// `ICONINFO`: fIcon, xHotspot, yHotspot, hbmMask, hbmColor.
const HOTSPOT_X: u64 = 4;
const HOTSPOT_Y: u64 = 8;
const MASK: u64 = 16;
const COLOR: u64 = 24;

/// Handles `USER32.dll!GetIconInfo(icon, info)`: the picture as two bitmaps the
/// caller deletes.
///
/// shortcut: a cursor answers that it is an icon; keep the kind in [`Icon`] when
/// a program asks to tell them apart.
pub fn handle_get_icon_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let info = ctx.engine.read_rdx()?;
    let icon = ctx.state.window_state().icons.get(handle);
    let Some((icon, image)) = icon
        .and_then(|icon| {
            Some((
                super::icon_draw::resized(&icon.pixels()?, icon.side, icon.side),
                icon,
            ))
        })
        .map(|(image, icon)| (icon, image))
        .filter(|_| info != 0)
    else {
        return ctx.finish(0);
    };
    let side = i32::try_from(icon.side)?;
    let color = crate::gdi32::bitmap_of(ctx, (side, side), None)?;
    let mask = new_bitmap(ctx.engine, ctx.state, (side, -side), 1, true).unwrap_or(0);
    let (Some(color_image), Some(mask_image)) = (
        Image::of_bitmap(ctx.state, color),
        Image::of_bitmap(ctx.state, mask),
    ) else {
        return ctx.finish(0);
    };
    let row_bytes = usize::try_from(icon.side)? * 4;
    for (y, row) in (0..).zip(image.pixels.chunks(row_bytes.max(1))) {
        let pixels = row.as_chunks::<4>().0.iter();
        let colors: Vec<u32> = pixels
            .map(|&[red, green, blue, alpha]| u32::from_be_bytes([alpha, red, green, blue]))
            // Programs add these colors to what is behind the clear pixels.
            .map(|color| if color >> 24 == 0 { 0 } else { color })
            .collect();
        let clear = |color: &u32| if color >> 24 == 0 { 0x00ff_ffff } else { 0 };
        let bits: Vec<u32> = colors.iter().map(clear).collect();
        color_image.put_row(ctx.engine, (0, y), &colors)?;
        mask_image.put_row(ctx.engine, (0, y), &bits)?;
    }
    write_u32(ctx.engine, info, 1)?;
    write_u32(ctx.engine, info.saturating_add(HOTSPOT_X), icon.hotspot.0)?;
    write_u32(ctx.engine, info.saturating_add(HOTSPOT_Y), icon.hotspot.1)?;
    write_u64(ctx.engine, info.saturating_add(MASK), mask)?;
    write_u64(ctx.engine, info.saturating_add(COLOR), color)?;
    ctx.finish(1)
}

/// Handles `USER32.dll!CreateIconIndirect`.
pub fn handle_create_icon_indirect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let info = ctx.engine.read_rcx()?;
    if info == 0 {
        return ctx.finish(0);
    }
    let mask = read_u64(ctx.engine, info.saturating_add(MASK))?;
    if mask == 0 {
        return ctx.finish(0);
    }
    let is_icon = read_u32(ctx.engine, info)? != 0;
    let hotspot = (
        read_u32(ctx.engine, info.saturating_add(HOTSPOT_X))?,
        read_u32(ctx.engine, info.saturating_add(HOTSPOT_Y))?,
    );
    let color = read_u64(ctx.engine, info.saturating_add(COLOR))?;
    let image = bitmaps_to_image(ctx, mask, color)?;
    let visible = |image: &RgbaImage| image.pixels.iter().skip(3).step_by(4).any(|&a| a != 0);
    let handle = match image {
        Some(image) if visible(&image) => made(ctx, image, hotspot),
        // Programs hide the pointer with a cursor that has no pixel.
        Some(image) if !is_icon && image.pixels.iter().all(|&byte| byte == 0) => {
            BLANK_CURSOR_HANDLE
        }
        _ if is_icon => FAKE_ICON_HANDLE,
        _ => FAKE_CURSOR_HANDLE,
    };
    ctx.finish(handle)
}

/// The picture of the two 1-bit planes `CreateCursor` takes.
fn planes_to_image(width: u32, height: u32, and: &[u8], xor: &[u8]) -> RgbaImage {
    let stride = width.div_ceil(16) * 2;
    let bit = |plane: &[u8], x: u32, y: u32| {
        usize::try_from(y * stride + x / 8)
            .ok()
            .and_then(|at| plane.get(at))
            .is_some_and(|byte| byte >> (7 - x % 8) & 1 != 0)
    };
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .flat_map(|(x, y)| match (bit(and, x, y), bit(xor, x, y)) {
            (true, false) => [0, 0, 0, 0],
            (false, true) => [0xFF; 4],
            // Black, or inverting: see `decode_cursor`.
            (false, false) | (true, true) => [0, 0, 0, 0xFF],
        })
        .collect();
    RgbaImage {
        width,
        height,
        pixels,
    }
}

/// Handles `USER32.dll!CreateCursor(instance, x, y, width, height, and, xor)`.
pub fn handle_create_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let low = |value: u64| u32::try_from(value & 0xffff_ffff).unwrap_or(0);
    let engine = &mut *ctx.engine;
    let hotspot = (low(engine.read_rdx()?), low(engine.read_r8()?));
    let width = low(engine.read_r9()?);
    let height = low(arg(engine, 4)?);
    let and_va = arg(engine, 5)?;
    let xor_va = arg(engine, 6)?;
    if width == 0 || height == 0 || width > 256 || height > 256 || and_va == 0 || xor_va == 0 {
        return ctx.finish(0);
    }
    // Rows of whole words.
    let length = usize::try_from(width.div_ceil(16) * 2 * height)?;
    let and = read_bytes(engine, and_va, length)?;
    let xor = read_bytes(engine, xor_va, length)?;
    let image = planes_to_image(width, height, &and, &xor);
    let handle = if image.pixels.iter().all(|&byte| byte == 0) {
        BLANK_CURSOR_HANDLE
    } else {
        made(ctx, image, hotspot)
    };
    ctx.finish(handle)
}

/// Handles `USER32.dll!CreateIcon(instance, width, height, planes, depth, and,
/// xor)`.
pub fn handle_create_icon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let low = |value: u64| u32::try_from(value & 0xffff_ffff).unwrap_or(0);
    let engine = &mut *ctx.engine;
    let (width, height) = (low(engine.read_rdx()?), low(engine.read_r8()?));
    // Two `BYTE`s; the rest of their slots is not the caller's.
    let depth = (engine.read_r9()? & 0xff) * (arg(engine, 4)? & 0xff);
    let and_va = arg(engine, 5)?;
    let xor_va = arg(engine, 6)?;
    if width == 0 || height == 0 || width > 256 || height > 256 || and_va == 0 || xor_va == 0 {
        return ctx.finish(0);
    }
    // Rows of whole words.
    let stride = |depth: u32| (width * depth).div_ceil(16) * 2;
    let mut plane = |va: u64, depth: u32| -> Result<Vec<u8>> {
        read_bytes(engine, va, usize::try_from(stride(depth) * height)?)
    };
    let and = plane(and_va, 1)?;
    let image = match depth {
        1 => planes_to_image(width, height, &and, &plane(xor_va, 1)?),
        24 => colour_image(width, height, &and, &plane(xor_va, 24)?, 3),
        32 => colour_image(width, height, &and, &plane(xor_va, 32)?, 4),
        // Colours of the display's palette, which no display has any more.
        _ => return ctx.finish(FAKE_ICON_HANDLE),
    };
    let handle = made(ctx, image, (0, 0));
    ctx.finish(handle)
}

/// An icon from its mask and BGR or BGRA pixels, of `size` bytes each. The mask
/// decides what shows when no pixel has an alpha.
fn colour_image(width: u32, height: u32, and: &[u8], colours: &[u8], size: usize) -> RgbaImage {
    let has_alpha = size == 4 && colours.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0);
    let row = usize::try_from(width).unwrap_or(0) * size;
    // Opaque where the mask is not set.
    let mut image = planes_to_image(width, height, and, &[]);
    let colours = colours.chunks_exact(row.next_multiple_of(2));
    let colours = colours.flat_map(|line| line.get(..row).unwrap_or_default().chunks_exact(size));
    for (pixel, colour) in image.pixels.as_chunks_mut::<4>().0.iter_mut().zip(colours) {
        if let [blue, green, red, alpha @ ..] = colour {
            let shown = match alpha {
                [alpha] if has_alpha => *alpha,
                _ => pixel[3],
            };
            *pixel = [*red, *green, *blue, shown];
        }
    }
    image
}

/// Handles `USER32.dll!CopyIcon` and `CopyCursor`: a handle of its own, since
/// the program destroys both.
pub fn handle_copy_icon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let store = &mut ctx.state.window_state().icons;
    let copy = store.get(handle).map_or(handle, |icon| store.add(icon));
    ctx.finish(copy)
}

/// Handles `USER32.dll!CopyImage(HANDLE, UINT type, int cx, int cy, UINT)`; a
/// size of zero is the image's own.
pub fn handle_copy_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const IMAGE_BITMAP: u32 = 0;
    let handle = ctx.engine.read_rcx()?;
    let kind = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "CopyImage type")?;
    let width = super::low_i32(ctx.engine.read_r8()?, "CopyImage cx")?;
    let height = super::low_i32(ctx.engine.read_r9()?, "CopyImage cy")?;
    if kind == IMAGE_BITMAP {
        let Some(image) = crate::gdi32::canvas::Image::of_bitmap(ctx.state, handle) else {
            return ctx.finish(0);
        };
        let or = |wanted: i32, own: i32| if wanted == 0 { own } else { wanted };
        let size = (or(width, image.width), or(height, image.height));
        let copy = crate::gdi32::bitmap_of(ctx, size, Some(image))?;
        return ctx.finish(copy);
    }
    let icons = &mut ctx.state.window_state().icons;
    let copy = icons.get(handle).map_or(0, |icon| {
        let side = width.unsigned_abs();
        icons.add(Arc::new(Icon {
            image: icon.image.clone(),
            side: if side == 0 { icon.side } else { side },
            hotspot: icon.hotspot,
        }))
    });
    ctx.finish(copy)
}

/// Handles `USER32.dll!DestroyIcon` and `DestroyCursor`.
pub fn handle_destroy_icon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    ctx.state.window_state().icons.remove(handle);
    ctx.finish(u64::from(handle != 0))
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "a failed step is a failed test")]
mod tests {
    use super::*;

    #[test]
    fn a_colour_icon_shows_its_alpha_or_else_its_mask() {
        // Two pixels: the mask hides the second.
        let mask = [0b0100_0000, 0];
        let shown = |colours: &[u8], size| colour_image(2, 1, &mask, colours, size).pixels;
        assert_eq!(
            shown(&[1, 2, 3, 0, 4, 5, 6, 128], 4),
            [3, 2, 1, 0, 6, 5, 4, 128]
        );
        assert_eq!(
            shown(&[1, 2, 3, 0, 4, 5, 6, 0], 4),
            [3, 2, 1, 255, 6, 5, 4, 0]
        );
        assert_eq!(shown(&[1, 2, 3, 4, 5, 6], 3), [3, 2, 1, 255, 6, 5, 4, 0]);
    }

    #[test]
    fn the_smallest_picture_that_is_large_enough_wins() {
        let mut group = vec![0, 0, 1, 0, 4, 0];
        for (side, depth, id) in [(16, 32, 1), (32, 4, 2), (32, 32, 3), (0, 32, 4)] {
            group.extend([side, side, 0, 0, 1, 0, depth, 0, 0, 0, 0, 0, id, 0]);
        }
        let entries = group_entries(&group);
        assert_eq!(best_entry(&entries, 16), Some(1));
        assert_eq!(best_entry(&entries, 20), Some(3), "deepest colours");
        assert_eq!(best_entry(&entries, 64), Some(4), "0 means 256");
        assert_eq!(best_entry(&entries, 512), Some(4), "the largest is left");
        assert_eq!(best_entry(&group_entries(&group[..5]), 16), None);
    }

    #[test]
    fn cursor_planes_become_pixels() {
        // Black, white, clear, inverted.
        let image = planes_to_image(4, 1, &[0b0011_0000, 0], &[0b0101_0000, 0]);
        let (pixels, _) = image.pixels.as_chunks::<4>();
        assert_eq!(
            pixels,
            [[0, 0, 0, 255], [255; 4], [0; 4], [0, 0, 0, 255]].as_slice()
        );
    }

    #[test]
    fn an_inverting_cursor_pixel_is_drawn_black() {
        // Hotspot 1,2 and a 1-bit 8x1 picture: palette black and white.
        let mut bytes = vec![1, 0, 2, 0];
        for field in [40_u32, 8, 2, 1 | 1 << 16, 0, 0, 0, 0, 0, 0, 0, 0x00FF_FFFF] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend([0b0101_0000, 0, 0, 0]);
        bytes.extend([0b0011_1111, 0, 0, 0]);
        let (image, hotspot) = decode_cursor(&bytes).expect("decodes");
        assert_eq!(hotspot, (1, 2));
        let IconData::Rgba(image) = image else {
            panic!("a DIB");
        };
        let (pixels, _) = image.pixels.as_chunks::<4>();
        assert_eq!(
            pixels[..4],
            [[0, 0, 0, 255], [255; 4], [0; 4], [0, 0, 0, 255]]
        );
    }

    #[test]
    fn a_shared_icon_outlives_destroy_and_a_copy_does_not() {
        let icon = Arc::new(Icon {
            image: IconData::Png(Vec::new()),
            side: 16,
            hotspot: (0, 0),
        });
        let mut store = IconStore::default();
        let shared = store.add(Arc::clone(&icon));
        let _previous = store.shared.insert((0, "#1".into(), false, 16), shared);
        let copy = store.add(icon);
        store.remove(shared);
        store.remove(copy);
        assert!(store.get(shared).is_some());
        assert!(store.get(copy).is_none());
    }
}
