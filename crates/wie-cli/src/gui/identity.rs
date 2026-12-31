//! The executable's own identity — its name and icon — in the macOS chrome.
//!
//! Windows executables describe themselves with resources: the shell shows
//! `FileDescription` under the icon taken from the first `RT_GROUP_ICON` group.
//! `wie run` presents a guest app in macOS chrome instead of a Windows shell,
//! so this module carries that identity across the same way:
//!
//! * **menu bar** — the app menu carries the extracted name (`app/chrome.rs`);
//! * **window title** — the guest's own caption, or the name for a window
//!   without one ([`GuiIdentity::title_for`]);
//! * **Dock tile** — [`GuiIdentity::apply_dock_icon`] hands the decoded icon to
//!   `-[NSApplication setApplicationIconImage:]`, the AppKit API for that
//!   chrome. It works for an unbundled CLI: the process has a Dock tile (winit
//!   runs a Regular-policy application), and the call replaces that tile's
//!   image for the lifetime of the process. Nothing is persisted: there is no
//!   bundle to write to.
//!
//! `wie-pe` does the resource reading and DIB decoding. A PNG-compressed icon
//! payload arrives still compressed and `wie_runtime::host::decode_png` expands
//! it, so the shared PE crate stays free of an inflate implementation.

use std::path::Path;

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSApplication, NSBitmapFormat, NSBitmapImageRep, NSDeviceRGBColorSpace, NSImage,
};
use objc2_foundation::{NSInteger, NSSize};
use wie_pe::identity::NameSource;
use wie_pe::resources::{IconData, RgbaImage};

/// The guest executable's identity, decoded for presentation.
#[derive(Debug, Clone)]
pub struct GuiIdentity {
    /// Human-readable application name (never empty).
    pub name: String,
    /// Which resource supplied [`Self::name`] (logged; `ExeStem` means the
    /// binary carried no usable version resource).
    pub name_source: NameSource,
    /// Decoded RGBA8 icon, when the executable carries a usable one.
    pub icon: Option<RgbaImage>,
}

impl GuiIdentity {
    /// Read the identity out of the PE at `path` (best-effort; see
    /// [`wie_pe::identity::app_identity_of`]).
    pub fn load(path: &Path) -> Self {
        let image = wie_runtime::host::ImageFile::open(path).unwrap_or_default();
        let identity = wie_pe::identity::app_identity_of(path, &image);
        let icon = match identity.icon {
            Some(IconData::Rgba(image)) => Some(image),
            Some(IconData::Png(bytes)) => {
                let decoded = wie_runtime::host::decode_png(&bytes);
                if decoded.is_none() {
                    tracing::warn!(
                        target: "wiegui",
                        byte_len = bytes.len(),
                        "app icon: the PNG icon payload did not decode"
                    );
                }
                decoded
            }
            None => None,
        };
        tracing::info!(
            target: "wiegui",
            name = %identity.name,
            source = ?identity.name_source,
            icon = ?icon.as_ref().map(|image| (image.width, image.height)),
            "app identity from the executable's resources"
        );
        Self {
            name: identity.name,
            name_source: identity.name_source,
            icon,
        }
    }

    /// The native title for a guest top-level window: what the guest wrote, or
    /// the name when it wrote nothing. The menu bar shows the name anyway.
    pub fn title_for(&self, guest_caption: &str) -> String {
        let caption = guest_caption.trim();
        if caption.is_empty() {
            self.name.trim()
        } else {
            caption
        }
        .to_owned()
    }

    /// Set the Dock tile image from the executable's icon.
    ///
    /// Must run on the main thread with a live `NSApplication` (after the
    /// winit event loop has been built). A no-op when the executable carries
    /// no icon or the icon did not decode.
    #[expect(unsafe_code)]
    pub fn apply_dock_icon(&self) {
        let Some(image) = self.icon.as_ref() else {
            return;
        };
        let Some(mtm) = MainThreadMarker::new() else {
            tracing::warn!(
                target: "wiegui",
                "app icon: not on the main thread, keeping the default Dock tile"
            );
            return;
        };
        let Some(dock) = dock_icon(image) else {
            tracing::warn!(
                target: "wiegui",
                "app icon: building the NSImage failed, keeping the default Dock tile"
            );
            return;
        };
        // `sharedApplication` is only valid on the main thread, which the
        // `MainThreadMarker` above proves we are on.
        let application = NSApplication::sharedApplication(mtm);
        // SAFETY: `setApplicationIconImage:` is AppKit's documented setter for
        // the Dock tile image, and the image outlives the call.
        unsafe {
            application.setApplicationIconImage(Some(&dock.image));
        }
        // Forces Dock.app to redraw the tile for an unbundled CLI executable.
        application.dockTile().display();
        // Read back what AppKit now reports as the application icon. AppKit
        // COPIES the image into the app (pointer identity is not preserved), so
        // the check is geometric: an echoed icon carries our size and our rep
        // dimensions. The pixel content of the image handed over is asserted by
        // `dock_icon_carries_the_decoded_pixels`.
        let read_back = application.applicationIconImage();
        let probe = read_back
            .as_ref()
            .and_then(|current| icon_geometry(current));
        // The rep geometry of the image we handed over — the pixels the Dock
        // samples if the setter took it.
        let (applied_width, applied_height) = (dock.rep.pixelsWide(), dock.rep.pixelsHigh());
        let expected = (f64::from(image.width), f64::from(image.height));
        match probe {
            Some((width, height, rep_width, rep_height))
                if width == expected.0 && height == expected.1 =>
            {
                tracing::info!(
                    target: "wiegui",
                    width,
                    height,
                    applied_width,
                    applied_height,
                    read_back_width = width,
                    read_back_height = height,
                    read_back_rep_width = rep_width,
                    read_back_rep_height = rep_height,
                    "Dock tile set from the executable's icon and read back at the icon's size"
                );
            }
            other => {
                tracing::warn!(
                    target: "wiegui",
                    expected_width = expected.0,
                    expected_height = expected.1,
                    applied_width,
                    applied_height,
                    read_back = ?other,
                    "app icon: the application icon did not read back at the icon's size"
                );
            }
        }
    }
}

/// An `NSImage` built from the decoded icon, with its backing rep kept so the
/// pixels can be probed (the tests and the read-back in `apply_dock_icon`).
struct DockIcon {
    image: Retained<NSImage>,
    rep: Retained<NSBitmapImageRep>,
}

/// `image` for AppKit, one pixel to a point.
pub(crate) fn ns_image(image: &RgbaImage) -> Option<Retained<NSImage>> {
    dock_icon(image).map(|icon| icon.image)
}

/// Build an `NSImage` from non-premultiplied RGBA8 pixels.
///
/// The rep's format declares exactly the buffer layout: 8-bit samples, four
/// samples per pixel, alpha last (no `AlphaFirst`), straight (not
/// premultiplied) — so the byte copy is a straight memcpy and the Dock can
/// scale the tile as it likes.
#[expect(unsafe_code)]
fn dock_icon(image: &RgbaImage) -> Option<DockIcon> {
    let width = NSInteger::try_from(image.width).ok()?;
    let height = NSInteger::try_from(image.height).ok()?;
    let bytes_per_row = width.checked_mul(4)?;
    let pixel_bytes = image.pixels.len();
    // SAFETY: the standard alloc/init pair for NSBitmapImageRep; `planes` NULL
    // lets AppKit allocate the pixel buffer, and the declared geometry matches
    // the RGBA8 buffer copied into it below.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            width,
            height,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            NSBitmapFormat::AlphaNonpremultiplied,
            bytes_per_row,
            32,
        )
    }?;
    // SAFETY: AppKit allocated the buffer (planes NULL) and `bitmapData`
    // returns it; the copy fills exactly width×height×4 bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(
            image.pixels.as_ptr().cast::<u8>(),
            rep.bitmapData(),
            pixel_bytes,
        );
    }
    let size = NSSize::new(f64::from(image.width), f64::from(image.height));
    // `initWithSize:` is the standard NSImage initializer; the rep is attached
    // to the owned image before it is returned.
    let ns_image = NSImage::initWithSize(NSImage::alloc(), size);
    ns_image.addRepresentation(&rep);
    Some(DockIcon {
        image: ns_image,
        rep,
    })
}

/// `(points_width, points_height, rep_pixels_wide, rep_pixels_high)` of an
/// `NSImage`, read from the image and its first representation.
///
/// This is how `apply_dock_icon` checks that `-[NSApplication
/// setApplicationIconImage:]` took the image: AppKit hands back a copy, so the
/// comparison is by geometry, not by pointer.
#[must_use]
fn icon_geometry(image: &NSImage) -> Option<(f64, f64, isize, isize)> {
    // Plain property getters on an owned image and its own representation
    // array; `firstObject` hands back a retained rep of its own.
    let size = image.size();
    let reps = image.representations();
    let rep = reps.firstObject()?;
    let wide = rep.pixelsWide();
    let high = rep.pixelsHigh();
    Some((size.width, size.height, wide, high))
}

/// Standard macOS `.icns` PNG chunk types and their pixel side lengths.
const ICNS_SIZES: &[(&[u8; 4], u32)] = &[
    (b"icp4", 16),
    (b"icp5", 32),
    (b"icp6", 64),
    (b"ic07", 128),
    (b"ic08", 256),
    (b"ic09", 512),
];

/// `image` as a multi-resolution `.icns` file for Finder, Spotlight and Dock.
pub(crate) fn icns(image: &RgbaImage) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    for &(tag, side) in ICNS_SIZES {
        let scaled = wie_runtime::host::resized(image, side, side);
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, side, side);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&scaled.pixels).ok()?;
        writer.finish().ok()?;
        let chunk_len = u32::try_from(png.len()).ok()?.checked_add(8)?;
        body.extend_from_slice(tag);
        body.extend_from_slice(&chunk_len.to_be_bytes());
        body.extend_from_slice(&png);
    }
    let total_len = u32::try_from(body.len()).ok()?.checked_add(8)?;
    let mut file = Vec::with_capacity(usize::try_from(total_len).ok()?);
    file.extend_from_slice(b"icns");
    file.extend_from_slice(&total_len.to_be_bytes());
    file.extend_from_slice(&body);
    Some(file)
}

/// Decode the best icon image from a standalone Windows `.ico` file.
pub(crate) fn decode_ico(bytes: &[u8]) -> Option<RgbaImage> {
    let [r0, r1, k0, k1, c0, c1, ..] = *bytes else {
        return None;
    };
    let reserved = u16::from_le_bytes([r0, r1]);
    let kind = u16::from_le_bytes([k0, k1]);
    let count = usize::from(u16::from_le_bytes([c0, c1]));
    if reserved != 0 || kind != 1 || count == 0 {
        return None;
    }
    let mut entries = Vec::new();
    for i in 0..count {
        let off = 6_usize.checked_add(i.checked_mul(16)?)?;
        let &[
            w_raw,
            h_raw,
            _,
            _,
            _,
            _,
            b0,
            b1,
            s0,
            s1,
            s2,
            s3,
            o0,
            o1,
            o2,
            o3,
        ] = bytes.get(off..off.checked_add(16)?)?
        else {
            return None;
        };
        let w = if w_raw == 0 { 256 } else { u32::from(w_raw) };
        let h = if h_raw == 0 { 256 } else { u32::from(h_raw) };
        let bpp = u16::from_le_bytes([b0, b1]);
        let size = usize::try_from(u32::from_le_bytes([s0, s1, s2, s3])).ok()?;
        let data_off = usize::try_from(u32::from_le_bytes([o0, o1, o2, o3])).ok()?;
        entries.push((w.max(h), bpp, data_off, size));
    }
    entries.sort_by_key(|&(side, bpp, _, _)| std::cmp::Reverse((side, bpp)));
    for (_, _, data_off, size) in entries {
        let Some(slice) = bytes.get(data_off..data_off.checked_add(size)?) else {
            continue;
        };
        let decoded = match wie_pe::resources::decode_icon(slice) {
            Some(IconData::Rgba(img)) => Some(img),
            Some(IconData::Png(png_bytes)) => wie_runtime::host::decode_png(&png_bytes),
            None => None,
        };
        if let Some(img) = decoded {
            return Some(img);
        }
    }
    None
}

/// The identity tests: the title rule, the PNG decode, and the real binaries.
#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// The local `real_exes/` fixtures are not tracked by git; skip when the
    /// checkout does not carry them.
    fn real_exe(name: &str) -> Option<std::path::PathBuf> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../real_exes")
            .join(name);
        path.is_file().then_some(path)
    }

    #[test]
    fn appkit_reads_the_icon_file() {
        let red = RgbaImage {
            width: 32,
            height: 32,
            pixels: [255, 0, 0, 255].repeat(32 * 32),
        };
        let file = icns(&red).expect("an icon file");
        let data = objc2_foundation::NSData::with_bytes(&file);
        let image = NSImage::initWithData(NSImage::alloc(), &data).expect("a picture");
        let sizes: Vec<(isize, isize)> = image
            .representations()
            .iter()
            .map(|rep| (rep.pixelsWide(), rep.pixelsHigh()))
            .collect();
        for &(_, side) in ICNS_SIZES {
            let s = isize::try_from(side).unwrap();
            assert!(
                sizes.contains(&(s, s)),
                "missing {s}x{s} representation in {sizes:?}"
            );
        }
    }

    #[test]
    fn a_window_without_a_caption_shows_the_name() {
        let identity = GuiIdentity {
            name: "Notepad".to_owned(),
            name_source: NameSource::ExeStem,
            icon: None,
        };
        assert_eq!(identity.title_for("a.txt - Notepad"), "a.txt - Notepad");
        assert_eq!(identity.title_for("  "), "Notepad");
    }

    #[test]
    #[expect(unsafe_code)]
    fn dock_icon_carries_the_decoded_pixels() {
        // The exact buffer handed to `setApplicationIconImage:`: two pixels
        // apart so a wrong channel order or stride would fail the compare.
        let image = RgbaImage {
            width: 2,
            height: 2,
            pixels: vec![
                255, 0, 0, 255, // red, opaque
                0, 255, 0, 128, // green, half transparent
                0, 0, 255, 0, // blue, fully transparent
                10, 20, 30, 255, // arbitrary
            ],
        };
        let dock = dock_icon(&image).expect("the NSImage builds");
        // The image's size in points is the icon's pixel size (the Dock scales
        // the tile itself).
        let size = dock.image.size();
        assert_eq!((size.width, size.height), (2.0, 2.0));
        // The backing rep has the same geometry and the same bytes we decoded
        // — including the alpha channel and the channel order.
        let wide = dock.rep.pixelsWide();
        let high = dock.rep.pixelsHigh();
        assert_eq!((wide, high), (2, 2));
        let data = dock.rep.bitmapData();
        assert!(!data.is_null(), "AppKit allocated the pixel buffer");
        // SAFETY: the rep declares 2x2x4 bytes, which the assertion below
        // reads in full.
        let pixels = unsafe { std::slice::from_raw_parts(data, image.pixels.len()) };
        assert_eq!(pixels, image.pixels.as_slice());
    }

    #[test]
    fn doomretro_identity_is_read_from_the_binary() {
        let Some(path) = real_exe("doomretro/doomretro.exe") else {
            return;
        };
        let identity = GuiIdentity::load(&path);
        assert_eq!(identity.name, "DOOM Retro");
        assert_eq!(identity.name_source, NameSource::FileDescription);
        let icon = identity.icon.as_ref().expect("the 256 px PNG icon decodes");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.pixels.len(), 256 * 256 * 4);
        assert!(!icon.is_uniform(), "real icon pixels, not a blank block");
        assert_eq!(identity.title_for("Doom Retro - E1M1"), "Doom Retro - E1M1");
    }

    #[test]
    fn notepad_identity_is_read_from_the_binary() {
        let Some(path) = real_exe("notepad.exe") else {
            return;
        };
        let identity = GuiIdentity::load(&path);
        assert_eq!(identity.name, "ReactOS Notepad");
        assert_eq!(
            identity.title_for("Untitled - Notepad"),
            "Untitled - Notepad"
        );
        let icon = identity.icon.as_ref().expect("a DIB icon");
        assert_eq!((icon.width, icon.height), (48, 48));
        assert!(!icon.is_uniform());
    }

    #[test]
    fn a_missing_or_truncated_binary_falls_back_to_the_stem() {
        let identity = GuiIdentity::load(Path::new("/nonexistent/wie-missing.exe"));
        assert_eq!(identity.name, "wie-missing");
        assert_eq!(identity.name_source, NameSource::ExeStem);
        assert!(identity.icon.is_none());

        // A file that exists but is not a PE: headers do not parse, so no
        // resources — the name is still usable.
        let mut path = std::env::temp_dir();
        path.push(format!("wie-identity-{}.exe", std::process::id()));
        std::fs::write(&path, b"MZ not a PE image, only DOS junk").expect("write temp exe");
        let identity = GuiIdentity::load(&path);
        let _removed = std::fs::remove_file(&path);
        assert_eq!(identity.name_source, NameSource::ExeStem);
        assert!(
            identity.name.starts_with("wie-identity-"),
            "the temp file's stem: {}",
            identity.name
        );
        assert!(identity.icon.is_none());
    }
}
