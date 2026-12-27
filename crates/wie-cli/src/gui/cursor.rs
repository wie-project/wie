//! The pointer for a cursor the guest brought along.

use wie_runtime::host::{Icon, resized};
use winit::window::{CustomCursor, CustomCursorSource};

/// `icon` as a pointer, where `scale` guest pixels are a point.
///
/// shortcut: winit makes one pixel one point, so at 192 DPI the pointer has half
/// the detail the guest gave; build an `NSCursor` here if that ever shows.
pub(crate) fn source(icon: &Icon, scale: f64) -> Option<CustomCursorSource> {
    let image = icon.pixels()?;
    if image.width == 0 || image.height == 0 {
        return None;
    }
    let width = (f64::from(icon.side) / scale).round().clamp(1.0, 256.0);
    let ratio = width / f64::from(image.width);
    let to_points = |length: u32| (f64::from(length) * ratio).round() as u32;
    let (width, height) = (width as u32, to_points(image.height).clamp(1, 256));
    let image = if (width, height) == (image.width, image.height) {
        image
    } else {
        resized(&image, width, height)
    };
    let inside = |at: u32, side: u32| u16::try_from(to_points(at).min(side - 1)).ok();
    CustomCursor::from_rgba(
        image.pixels,
        u16::try_from(width).ok()?,
        u16::try_from(height).ok()?,
        inside(icon.hotspot.0, width)?,
        inside(icon.hotspot.1, height)?,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wie_pe::resources::{IconData, RgbaImage};

    #[test]
    fn a_cursor_may_have_its_hotspot_anywhere() {
        for hotspot in [(0, 0), (31, 31), (900, 900)] {
            let icon = Icon {
                image: IconData::Rgba(RgbaImage {
                    width: 32,
                    height: 32,
                    pixels: vec![0xFF; 32 * 32 * 4],
                }),
                side: 32,
                hotspot,
            };
            for scale in [1.0, 1.5, 2.0] {
                assert!(source(&icon, scale).is_some(), "{hotspot:?} at {scale}");
            }
        }
    }
}
