//! `PrivateExtractIconsW` and `PrivateExtractIconExW`: the icons of a file that is not loaded.

use std::sync::Arc;

use anyhow::Result;
use wie_pe::resources::{decode_icon, resource_payloads};

use super::icons::{Icon, MAX_SIDE, RT_GROUP_ICON, RT_ICON, best_entry, group_entries};
use crate::guest_memory::{write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// One icon of the file: its id, and its pictures as `(side, depth, index)`.
type Group = (u16, Vec<(u32, u16, u16)>);

/// The icons of a file, each with several sizes, and where a size's bytes are.
struct Library<'a> {
    groups: Vec<Group>,
    /// Pictures by the index a group names.
    pictures: Vec<(u16, &'a [u8])>,
}

impl<'a> Library<'a> {
    fn read(file: &'a [u8]) -> Option<Self> {
        if let [0, 0, 1, 0, ..] = file {
            return Self::ico(file);
        }
        let plan = wie_pe::pe_map_plan_from_bytes(file).ok()?;
        Some(Self {
            groups: resource_payloads(file, &plan.sections, RT_GROUP_ICON)
                .into_iter()
                .map(|(id, bytes)| (id, group_entries(bytes)))
                .collect(),
            pictures: resource_payloads(file, &plan.sections, RT_ICON),
        })
    }

    /// An `.ico` file: `ICONDIR`, whose 16-byte entries end in the length and
    /// the place of the picture where a resource has its id.
    fn ico(file: &'a [u8]) -> Option<Self> {
        let count = usize::from(u16::from_le_bytes(file.get(4..6)?.try_into().ok()?));
        let mut group = Vec::new();
        let mut pictures = Vec::new();
        for (index, entry) in (0_u16..).zip(file.get(6..)?.as_chunks::<16>().0.iter().take(count)) {
            let [side, _, _, _, _, _, d0, d1, l0, l1, l2, l3, a0, a1, a2, a3] = *entry;
            let at = usize::try_from(u32::from_le_bytes([a0, a1, a2, a3])).ok()?;
            let length = usize::try_from(u32::from_le_bytes([l0, l1, l2, l3])).ok()?;
            let side = if side == 0 { 256 } else { u32::from(side) };
            if let Some(bytes) = file.get(at..at.checked_add(length)?) {
                group.push((side, u16::from_le_bytes([d0, d1]), index));
                pictures.push((index, bytes));
            }
        }
        Some(Self {
            groups: vec![(1, group)],
            pictures,
        })
    }

    /// The icon in `group` as it looks best at `side` guest pixels, and the
    /// index of the picture.
    fn icon(&self, group: &Group, side: u32) -> Option<(Icon, u16)> {
        // Twice the pixels are sharp on a Retina display.
        let wanted = best_entry(&group.1, side * 2)?;
        let (_, bytes) = self.pictures.iter().find(|(id, _)| *id == wanted)?;
        let icon = Icon {
            image: decode_icon(bytes)?,
            side,
            hotspot: (0, 0),
        };
        Some((icon, wanted))
    }
}

/// The icons from `index` on; a negative one names a resource id.
fn from_index(groups: &[Group], index: i32) -> &[Group] {
    let first = match usize::try_from(index) {
        Ok(index) => Some(index),
        Err(_) => groups
            .iter()
            .position(|(id, _)| u32::from(*id) == index.unsigned_abs()),
    };
    first
        .and_then(|first| groups.get(first..))
        .unwrap_or_default()
}

/// `PrivateExtractIconExW(file, index, *large, *small, count)`: the icons in both
/// usual sizes and how many there were, or how many the file has for index -1.
pub(super) fn private_extract_icon_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name = arg(ctx.engine, 0)?;
    let index = i32::from_le_bytes(arg(ctx.engine, 1)?.to_le_bytes()[..4].try_into()?);
    let large = arg(ctx.engine, 2)?;
    let small = arg(ctx.engine, 3)?;
    let count = usize::try_from(arg(ctx.engine, 4)? & 0xffff_ffff)?;
    let name = super::read_guest_utf16_lossy(ctx.engine, name, 260)?;
    let file = crate::version::read_module_file(ctx.state, &name);
    let Some(library) = file.as_deref().and_then(Library::read) else {
        return ctx.finish(0);
    };
    if index == -1 || (large == 0 && small == 0) {
        return ctx.finish(u64::try_from(library.groups.len())?);
    }
    let wanted = from_index(&library.groups, index);
    let wanted = &wanted[..count.min(wanted.len())];
    for (array, side) in [
        (large, super::icons::DEFAULT_SIDE),
        (small, super::icons::DEFAULT_SIDE / 2),
    ] {
        let side = crate::dpi::scaled(side).unsigned_abs();
        for (slot, group) in (0_u64..).zip(wanted).filter(|_| array != 0) {
            let icon = library.icon(group, side);
            let handle = icon.map_or(0, |(icon, _)| {
                ctx.state.window_state().icons.add(Arc::new(icon))
            });
            write_u64(ctx.engine, array + slot * 8, handle)?;
        }
    }
    ctx.finish(u64::try_from(wanted.len())?)
}

/// `PrivateExtractIconsW(file, index, width, height, *icons, *ids, count, flags)`:
/// how many icons were made, or how many the file has when `icons` is NULL. A
/// negative index names a resource id.
///
/// shortcut: two sizes packed in `width` give the first only; add the second
/// when a caller asks for both at once.
pub(super) fn private_extract_icons(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const NOT_FOUND: u64 = 0xffff_ffff;
    let name = arg(ctx.engine, 0)?;
    let index = i32::from_le_bytes(arg(ctx.engine, 1)?.to_le_bytes()[..4].try_into()?);
    let width = u32::try_from(arg(ctx.engine, 2)? & 0xffff)?;
    let icons = arg(ctx.engine, 4)?;
    let ids = arg(ctx.engine, 5)?;
    let count = usize::try_from(arg(ctx.engine, 6)? & 0xffff_ffff)?;
    let name = super::read_guest_utf16_lossy(ctx.engine, name, 260)?;
    let Some(file) = crate::version::read_module_file(ctx.state, &name) else {
        return ctx.finish(if icons == 0 { 0 } else { NOT_FOUND });
    };
    let library = Library::read(&file);
    let groups = library.as_ref().map_or(&[][..], |library| &library.groups);
    if icons == 0 {
        return ctx.finish(u64::try_from(groups.len())?);
    }
    let side = match width {
        0 => crate::dpi::scaled(super::icons::DEFAULT_SIDE).unsigned_abs(),
        side => side.min(MAX_SIDE.unsigned_abs()),
    };
    let wanted = from_index(groups, index).iter().take(count);
    let made: Vec<(Icon, u16)> = library
        .iter()
        .flat_map(|library| wanted.clone().filter_map(|group| library.icon(group, side)))
        .collect();
    let answer = u64::try_from(made.len())?;
    for (slot, (icon, id)) in (0_u64..).zip(made) {
        let handle = ctx.state.window_state().icons.add(Arc::new(icon));
        write_u64(ctx.engine, icons + slot * 8, handle)?;
        if ids != 0 {
            write_u32(ctx.engine, ids + slot * 4, u32::from(id))?;
        }
    }
    ctx.finish(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ico_file_gives_the_picture_that_suits_the_size() {
        let mut file = vec![0, 0, 1, 0, 2, 0];
        for (side, at) in [(16_u8, 38_u8), (32, 42)] {
            file.extend([side, side, 0, 0, 1, 0, 32, 0, 4, 0, 0, 0, at, 0, 0, 0]);
        }
        file.extend(*b"16px32px");
        let library = Library::read(&file).unwrap();
        assert_eq!(library.groups, [(1, vec![(16, 32, 0), (32, 32, 1)])]);
        assert_eq!(library.pictures, [(0, &b"16px"[..]), (1, &b"32px"[..])]);
        assert!(Library::read(b"not an icon").is_none());
        let groups = [(7, Vec::new()), (9, Vec::new())];
        assert_eq!(from_index(&groups, 1), &groups[1..]);
        assert_eq!(from_index(&groups, -9), &groups[1..]);
        assert!(from_index(&groups, 2).is_empty());
    }
}
