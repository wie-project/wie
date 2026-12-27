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
use crate::guest_memory::{read_u32, read_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The first handle this module gives out.
const ICON_HANDLE_BASE: u64 = 0x0000_0000_6601_0000;

/// `RT_CURSOR`, `RT_ICON`, `RT_GROUP_CURSOR`, `RT_GROUP_ICON`.
const RT_CURSOR: u16 = 1;
const RT_ICON: u16 = 3;
const RT_GROUP_CURSOR: u16 = 12;
const RT_GROUP_ICON: u16 = 14;

/// The size of an icon or cursor at 96 DPI when the caller names none.
pub(super) const DEFAULT_SIDE: i32 = 32;
/// No icon is larger than this on a side.
const MAX_SIDE: i32 = 1024;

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
fn group_entries(group: &[u8]) -> Vec<(u32, u16, u16)> {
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
fn best_entry(entries: &[(u32, u16, u16)], side: u32) -> Option<u16> {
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

/// The pixels of a 32-bit DIB section, top row first, as RGBA.
fn dib_pixels(ctx: &mut HandlerContext<'_>, bitmap: u64) -> Result<Option<RgbaImage>> {
    let handle = crate::handles::Hbitmap::from(bitmap);
    let Some(dib) = ctx.state.gdi_state().find_dib(handle).cloned() else {
        return Ok(None);
    };
    let sides = 1..=MAX_SIDE;
    let height = i32::try_from(dib.height.unsigned_abs()).unwrap_or(0);
    if dib.bit_count != 32 || !sides.contains(&dib.width) || !sides.contains(&height) {
        return Ok(None);
    }
    let row = usize::try_from(dib.width)? * 4;
    let stride = u64::from(dib.stride.unsigned_abs());
    let mut pixels = Vec::with_capacity(row * usize::try_from(height)?);
    for y in 0..height {
        let line = if dib.height < 0 { y } else { height - 1 - y };
        let at = dib.bits_va + u64::from(line.unsigned_abs()) * stride;
        pixels.extend(read_bytes(ctx.engine, at, row)?);
    }
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(Some(RgbaImage {
        width: dib.width.unsigned_abs(),
        height: height.unsigned_abs(),
        pixels,
    }))
}

/// Handles `USER32.dll!CreateIconIndirect`.
///
/// shortcut: only a 32-bit colour bitmap with alpha is read, which is what
/// Chromium, Qt and SDL pass; `CreateBitmap` keeps no pixels, so a picture that
/// needs its mask becomes the placeholder.
pub fn handle_create_icon_indirect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `ICONINFO`: fIcon, xHotspot, yHotspot, hbmMask, hbmColor.
    const HOTSPOT_X: u64 = 4;
    const HOTSPOT_Y: u64 = 8;
    const MASK: u64 = 16;
    const COLOR: u64 = 24;
    let info = ctx.engine.read_rcx()?;
    if info == 0 || read_u64(ctx.engine, info.saturating_add(MASK))? == 0 {
        return ctx.finish(0);
    }
    let is_icon = read_u32(ctx.engine, info)? != 0;
    let hotspot = (
        read_u32(ctx.engine, info.saturating_add(HOTSPOT_X))?,
        read_u32(ctx.engine, info.saturating_add(HOTSPOT_Y))?,
    );
    let color = read_u64(ctx.engine, info.saturating_add(COLOR))?;
    let image = dib_pixels(ctx, color)?;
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

/// Handles `USER32.dll!CopyIcon` and `CopyCursor`: a handle of its own, since
/// the program destroys both.
pub fn handle_copy_icon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let store = &mut ctx.state.window_state().icons;
    let copy = store.get(handle).map_or(handle, |icon| store.add(icon));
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
