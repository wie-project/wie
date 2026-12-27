//! The pointer for a cursor the guest brought along.

use wie_pe::resources::{IconData, RgbaImage};
use wie_runtime::host::Icon;
use winit::window::{CustomCursor, CustomCursorSource};

/// The pixels of `icon`, decoded if they are still compressed.
pub(crate) fn pixels(icon: &Icon) -> Option<RgbaImage> {
    match &icon.image {
        IconData::Rgba(image) => Some(image.clone()),
        IconData::Png(bytes) => super::identity::decode_png(bytes),
    }
}

/// Average `image` down (or repeat its pixels up) to `width` x `height`.
pub(crate) fn resized(image: &RgbaImage, width: u32, height: u32) -> RgbaImage {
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

/// `icon` as a pointer, where `scale` guest pixels are a point.
///
/// shortcut: winit makes one pixel one point, so at 192 DPI the pointer has half
/// the detail the guest gave; build an `NSCursor` here if that ever shows.
pub(crate) fn source(icon: &Icon, scale: f64) -> Option<CustomCursorSource> {
    let image = pixels(icon)?;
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
