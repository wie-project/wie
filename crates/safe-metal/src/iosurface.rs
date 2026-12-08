//! IOSurfaces and IOSurface-backed textures.
//!
//! An IOSurface is the only way a Metal-rendered frame reaches the window
//! server on Apple Silicon: the renderer draws into a texture created on top of
//! the surface, and a CALayer presents the surface itself as its `contents`.
//!
//! Reading the surface from the CPU is only meaningful once the command buffer
//! that rendered into it has completed; nothing here waits for the GPU, so a
//! guard taken while work is still in flight sees whatever the GPU has written
//! so far.

use std::ffi::c_void;
use std::fmt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_metal::{MTLDevice, MTLStorageMode, MTLTextureDescriptor, MTLTextureType};

use crate::device::Device;
use crate::error::{Error, Result};
use crate::texture::{
    MAX_TEXTURE_DIMENSION_2D, PixelFormat, StorageMode, Texture, TextureDescriptor, TextureUsage,
};

/// Bytes in one pixel of the formats an IOSurface can back.
const BYTES_PER_ELEMENT: u32 = 4;

/// An IOSurface: one buffer of pixels the GPU, the CPU and the window server
/// can all address.
///
/// Only `Bgra8Unorm` and `Rgba8Unorm` are supported, which is what Core
/// Animation accepts as layer contents and what a D3D9/OpenGL-style back buffer
/// uses.
pub struct IoSurface {
    raw: CFRetained<IOSurfaceRef>,
    width: u32,
    height: u32,
    bytes_per_row: u32,
    format: PixelFormat,
    /// Set while a guard is alive. `IOSurfaceLock` nests within one process, so
    /// the kernel will not stop a second guard from handing out the same bytes
    /// twice; this does.
    locked: AtomicBool,
}

impl IoSurface {
    /// Create a `width`×`height` surface of `format`.
    ///
    /// The row pitch is rounded up to whatever `IOSurfaceAlignProperty`
    /// requires for the requested width, so rows are usually wider than
    /// `width * 4` and callers must go through [`IoSurface::bytes_per_row`].
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a zero size or a format an IOSurface
    /// cannot back, [`Error::Unsupported`] above the Apple GPU limit, and
    /// [`Error::IoSurface`] when `IOSurfaceCreate` refuses the properties or
    /// hands back less memory than the geometry needs.
    #[expect(
        unsafe_code,
        reason = "the kIOSurface* property keys are extern statics, so reading them needs an unsafe block"
    )]
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Result<Self> {
        if !matches!(format, PixelFormat::Bgra8Unorm | PixelFormat::Rgba8Unorm) {
            return Err(Error::InvalidArgument(
                "an IOSurface can only back BGRA8 or RGBA8 pixels",
            ));
        }
        if width == 0 || height == 0 {
            return Err(Error::InvalidArgument(
                "IOSurface width and height must be at least 1",
            ));
        }
        if width > MAX_TEXTURE_DIMENSION_2D || height > MAX_TEXTURE_DIMENSION_2D {
            return Err(Error::Unsupported(
                "IOSurface dimension exceeds the Apple GPU limit of 16384",
            ));
        }
        let Some(row_len) = width.checked_mul(BYTES_PER_ELEMENT) else {
            return Err(Error::InvalidArgument("IOSurface row length overflows"));
        };
        // SAFETY: `kIOSurfaceBytesPerRow` is one of the framework's immutable
        // CFString constants, live for the process lifetime.
        let row_key = unsafe { kIOSurfaceBytesPerRow };
        let bytes_per_row = u32::try_from(IOSurfaceRef::align_property(row_key, ns(row_len)?))
            .map_err(|_| Error::Unsupported("IOSurface row length exceeds u32"))?;

        let width_number = CFNumber::new_i32(i32::try_from(width).unwrap_or(i32::MAX));
        let height_number = CFNumber::new_i32(i32::try_from(height).unwrap_or(i32::MAX));
        let element_number = CFNumber::new_i32(i32::try_from(BYTES_PER_ELEMENT).unwrap_or(1));
        let row_number = CFNumber::new_i32(i32::try_from(bytes_per_row).unwrap_or(i32::MAX));
        // Four-character codes: 'BGRA' and 'RGBA'.
        let format_number = CFNumber::new_i32(match format {
            PixelFormat::Bgra8Unorm => i32::from_be_bytes(*b"BGRA"),
            _ => i32::from_be_bytes(*b"RGBA"),
        });
        // SAFETY: the `kIOSurface*` keys are the IOSurface framework's own
        // immutable CFString constants, which live for the process lifetime.
        let keys: [&CFString; 5] = unsafe {
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ]
        };
        let values: [&CFNumber; 5] = [
            &width_number,
            &height_number,
            &element_number,
            &row_number,
            &format_number,
        ];
        let properties: CFRetained<CFDictionary<CFString, CFNumber>> =
            CFDictionary::from_slices(&keys, &values);
        let properties: &CFDictionary = properties.as_ref();
        // SAFETY: `properties` holds exactly the `CFString -> CFNumber` pairs
        // IOSurfaceCreate documents — width, height, bytes per element, bytes
        // per row and pixel format — and all of them are integers in the ranges
        // it accepts, which is what its untyped dictionary parameter needs.
        let raw = unsafe { IOSurfaceRef::new(properties) }
            .ok_or(Error::IoSurface("IOSurfaceCreate refused the properties"))?;
        let actual_row = u32::try_from(raw.bytes_per_row())
            .map_err(|_| Error::Unsupported("IOSurface row length exceeds u32"))?;
        // The framework may pad but must never hand back a surface too small for
        // the rows the guards expose.
        if raw.width() < ns(width)? || raw.height() < ns(height)? || actual_row < row_len {
            return Err(Error::IoSurface(
                "IOSurface is smaller than the geometry asked for",
            ));
        }
        let needed = usize::try_from(actual_row)
            .unwrap_or(usize::MAX)
            .saturating_mul(ns(height)?);
        if raw.alloc_size() < needed {
            return Err(Error::IoSurface(
                "IOSurface allocation is smaller than its rows",
            ));
        }
        Ok(Self {
            raw,
            width,
            height,
            bytes_per_row: actual_row,
            format,
            locked: AtomicBool::new(false),
        })
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Distance between the start of consecutive rows, padding included.
    pub fn bytes_per_row(&self) -> u32 {
        self.bytes_per_row
    }

    /// Pixel format the surface was created with.
    pub fn pixel_format(&self) -> PixelFormat {
        self.format
    }

    /// The underlying object, for a presenter that hands it to a CALayer as
    /// `contents`.
    pub fn as_raw(&self) -> &IOSurfaceRef {
        &self.raw
    }

    /// Raw pointer to the underlying `IOSurfaceRef`, for callers (such as a
    /// `CALayer::setContents` bridge) that must pass the surface across an
    /// untyped Objective-C API without depending on `objc2-io-surface`.
    pub fn as_raw_ptr(&self) -> *const c_void {
        std::ptr::from_ref(self.as_raw()).cast::<c_void>()
    }

    /// Whether the window server compositor (or another process) currently
    /// holds a reference to this surface (`IOSurfaceGetUseCount() > 0`).
    pub fn is_in_use(&self) -> bool {
        self.raw.use_count() > 0
    }

    /// Lock the surface for reading.
    ///
    /// Only one guard per surface may be alive: `IOSurfaceLock` nests within a
    /// process, so a second guard would hand out the same bytes a live guard is
    /// already lending out.
    ///
    /// # Errors
    ///
    /// [`Error::IoSurface`] when the surface already has a guard alive or the
    /// kernel refuses the lock.
    pub fn lock_read(&self) -> Result<IoSurfaceReadGuard<'_>> {
        self.lock(IOSurfaceLockOptions::ReadOnly)?;
        Ok(IoSurfaceReadGuard { surface: self })
    }

    /// Lock the surface for writing.
    ///
    /// # Errors
    ///
    /// As [`IoSurface::lock_read`].
    pub fn lock_write(&self) -> Result<IoSurfaceWriteGuard<'_>> {
        self.lock(IOSurfaceLockOptions::empty())?;
        Ok(IoSurfaceWriteGuard { surface: self })
    }

    /// Bytes in the whole surface, padding rows included.
    fn byte_len(&self) -> usize {
        usize::try_from(self.bytes_per_row)
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(self.height).unwrap_or(usize::MAX))
    }

    /// Bytes in one unpadded row.
    fn row_len(&self) -> usize {
        usize::try_from(self.width)
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(BYTES_PER_ELEMENT).unwrap_or(usize::MAX))
    }

    /// Start of `row` in bytes from the beginning of the surface.
    fn row_start(&self, row: u32) -> usize {
        usize::try_from(row)
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(self.bytes_per_row).unwrap_or(usize::MAX))
    }

    #[expect(
        unsafe_code,
        reason = "IOSurfaceLock takes a raw seed pointer; the crate passes null, which the API documents as valid"
    )]
    fn lock(&self, options: IOSurfaceLockOptions) -> Result<()> {
        if self.locked.swap(true, Ordering::Acquire) {
            return Err(Error::IoSurface("the surface already has a live guard"));
        }
        // SAFETY: a null seed pointer means "no seed out", the surface is live,
        // and the option word is one of the two this crate ever passes.
        let status = unsafe { self.raw.lock(options, std::ptr::null_mut()) };
        if status == 0 {
            Ok(())
        } else {
            self.locked.store(false, Ordering::Release);
            Err(Error::IoSurface("IOSurfaceLock refused the lock"))
        }
    }

    #[expect(
        unsafe_code,
        reason = "IOSurfaceUnlock takes a raw seed pointer; the crate passes null to match IOSurfaceLock"
    )]
    fn unlock(&self, options: IOSurfaceLockOptions) {
        // SAFETY: the same options a successful `lock` above used, so this
        // releases exactly the lock that was taken.
        let _status = unsafe { self.raw.unlock(options, std::ptr::null_mut()) };
        self.locked.store(false, Ordering::Release);
    }
}

/// Read access to a locked [`IoSurface`]. Unlocks on drop.
pub struct IoSurfaceReadGuard<'a> {
    surface: &'a IoSurface,
}

impl IoSurfaceReadGuard<'_> {
    /// The whole surface, padding rows included.
    #[expect(
        unsafe_code,
        reason = "the locked surface's memory is reached through the raw base pointer IOSurfaceLock makes CPU-addressable"
    )]
    pub fn bytes(&self) -> &[u8] {
        let base: NonNull<c_void> = self.surface.raw.base_address();
        let len = self.surface.byte_len();
        // SAFETY: the surface is locked for reading, the base pointer is its
        // first byte, and `byte_len` was checked against the allocation at
        // construction time.
        unsafe { std::slice::from_raw_parts(base.as_ptr().cast::<u8>(), len) }
    }

    /// Row `row`'s pixels, padding excluded, or `None` past the last row.
    pub fn row(&self, row: u32) -> Option<&[u8]> {
        if row >= self.surface.height {
            return None;
        }
        let start = self.surface.row_start(row);
        self.bytes()
            .get(start..start.checked_add(self.surface.row_len())?)
    }
}

impl Drop for IoSurfaceReadGuard<'_> {
    fn drop(&mut self) {
        self.surface.unlock(IOSurfaceLockOptions::ReadOnly);
    }
}

/// Write access to a locked [`IoSurface`]. Unlocks on drop.
pub struct IoSurfaceWriteGuard<'a> {
    surface: &'a IoSurface,
}

impl IoSurfaceWriteGuard<'_> {
    /// The whole surface, padding rows included.
    #[expect(
        unsafe_code,
        reason = "the locked surface's memory is reached through the raw base pointer IOSurfaceLock makes CPU-addressable"
    )]
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        let base: NonNull<c_void> = self.surface.raw.base_address();
        let len = self.surface.byte_len();
        // SAFETY: the surface is locked for writing and `&mut self` makes this
        // the only guard handing out those bytes.
        unsafe { std::slice::from_raw_parts_mut(base.as_ptr().cast::<u8>(), len) }
    }

    /// Row `row`'s pixels, padding excluded, or `None` past the last row.
    pub fn row_mut(&mut self, row: u32) -> Option<&mut [u8]> {
        if row >= self.surface.height {
            return None;
        }
        let start = self.surface.row_start(row);
        let end = start.checked_add(self.surface.row_len())?;
        self.bytes_mut().get_mut(start..end)
    }

    /// Row `row`'s pixels as 32-bit BGRA/RGBA words, padding excluded, or
    /// `None` past the last row or if the row is not 4-byte aligned.
    pub fn row_u32_mut(&mut self, row: u32) -> Option<&mut [u32]> {
        bytemuck::try_cast_slice_mut(self.row_mut(row)?).ok()
    }
}

impl Drop for IoSurfaceWriteGuard<'_> {
    fn drop(&mut self) {
        self.surface.unlock(IOSurfaceLockOptions::empty());
    }
}

#[expect(
    unsafe_code,
    reason = "objc2-io-surface's IOSurfaceRef carries no Send; the documented thread safety of an IOSurface has to be asserted here"
)]
// SAFETY: an IOSurface is a reference-counted kernel object; retain and release
// are atomic, and the only documented way to touch its memory is a lock, which
// this type funnels every access through and which fails rather than aliasing
// when a guard is already alive.
unsafe impl Send for IoSurface {}

#[expect(
    unsafe_code,
    reason = "objc2-io-surface's IOSurfaceRef carries no Sync; the documented thread safety of an IOSurface has to be asserted here"
)]
// SAFETY: as above. All methods take `&self`; the guards are what hand out
// memory, and the flag they set makes a second guard fail instead of aliasing.
unsafe impl Sync for IoSurface {}

impl fmt::Debug for IoSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IoSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes_per_row", &self.bytes_per_row)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

/// A texture whose storage is `surface`'s pixels.
///
/// The texture shares the surface's memory, so anything rendered into the
/// texture is what a CALayer presenting the surface displays, with no copy. The
/// texture is shared-storage: Metal renders into CPU-visible memory.
///
/// # Errors
///
/// [`Error::Creation`] when Metal refuses the descriptor — for instance when the
/// device cannot render to `surface`'s pixel format.
#[expect(
    unsafe_code,
    reason = "MTLTextureDescriptor's dimension setters are unsafe in objc2-metal; the values they receive come from a surface whose geometry was validated at creation"
)]
pub fn texture_from(device: &Device, surface: &IoSurface, usage: TextureUsage) -> Result<Texture> {
    let descriptor = MTLTextureDescriptor::new();
    descriptor.setTextureType(MTLTextureType::Type2D);
    descriptor.setPixelFormat(surface.format.to_mtl());
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(usage.to_mtl());
    // SAFETY: `IoSurface::new` bounded both dimensions to 1..=16384, and an
    // IOSurface-backed texture has exactly one mip level and one sample, so
    // every value is inside what Metal documents.
    unsafe {
        descriptor.setWidth(ns(surface.width)?);
        descriptor.setHeight(ns(surface.height)?);
        descriptor.setMipmapLevelCount(1);
        descriptor.setSampleCount(1);
    }
    let raw = device
        .raw()
        .newTextureWithDescriptor_iosurface_plane(&descriptor, surface.as_raw(), 0)
        .ok_or(Error::Creation("texture on an IOSurface"))?;
    Ok(Texture::wrap(
        raw,
        &TextureDescriptor::new(surface.width, surface.height, surface.format)
            .with_storage_mode(StorageMode::Shared)
            .with_usage(usage),
    ))
}

/// A `u32` as Metal's `NSUInteger`.
fn ns(value: u32) -> Result<usize> {
    usize::try_from(value).map_err(|_| Error::Unsupported("value does not fit in NSUInteger"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The system device, or `None` on a machine without Metal so the test can
    /// skip instead of failing.
    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    /// A deterministic byte pattern for a `width`×`height` BGRA8 frame.
    fn pattern(width: u32, height: u32) -> Vec<u8> {
        let len = usize::try_from(width)
            .unwrap_or(0)
            .saturating_mul(usize::try_from(height).unwrap_or(0))
            .saturating_mul(4);
        (0..len)
            .map(|index| u8::try_from((index * 7) % 256).unwrap_or(0))
            .collect()
    }

    #[test]
    fn geometry_and_pitch_are_reported() {
        let Ok(surface) = IoSurface::new(8, 4, PixelFormat::Bgra8Unorm) else {
            return;
        };
        assert_eq!(surface.width(), 8);
        assert_eq!(surface.height(), 4);
        assert_eq!(surface.pixel_format(), PixelFormat::Bgra8Unorm);
        assert!(
            surface.bytes_per_row() >= 8 * 4,
            "the pitch covers the row: {}",
            surface.bytes_per_row()
        );
        assert_eq!(surface.bytes_per_row() % 4, 0, "whole pixels per row");
        assert_eq!(surface.as_raw().width(), 8);
    }

    #[test]
    fn only_8_bit_colour_formats_can_back_a_surface() {
        assert!(matches!(
            IoSurface::new(4, 4, PixelFormat::R8Unorm),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            IoSurface::new(4, 4, PixelFormat::Bc1Rgba),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            IoSurface::new(0, 4, PixelFormat::Bgra8Unorm),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            IoSurface::new(MAX_TEXTURE_DIMENSION_2D + 1, 4, PixelFormat::Rgba8Unorm),
            Err(Error::Unsupported(_))
        ));
        assert!(IoSurface::new(4, 4, PixelFormat::Rgba8Unorm).is_ok());
    }

    #[test]
    fn lock_write_fill_reaches_the_texture_bytes() {
        let Some(device) = device() else {
            return;
        };
        let surface = IoSurface::new(4, 3, PixelFormat::Bgra8Unorm).expect("4x3 BGRA surface");
        let expected = pattern(4, 3);

        {
            let mut guard = surface.lock_write().expect("write lock");
            for row in 0..3u32 {
                let start = usize::try_from(row).unwrap_or(0) * 16;
                let source = expected
                    .get(start..start + 16)
                    .expect("a row of the pattern");
                let pixels = guard.row_mut(row).expect("row inside the surface");
                pixels
                    .get_mut(..16)
                    .expect("16 pixel bytes per row")
                    .copy_from_slice(source);
            }
        }

        {
            let guard = surface.lock_read().expect("read lock");
            let row = guard.row(0).expect("first row");
            assert_eq!(row.get(..16), expected.get(..16));
            assert!(guard.row(3).is_none(), "past the last row");
        }

        let texture = texture_from(&device, &surface, TextureUsage::SHADER_READ)
            .expect("surface-backed texture");
        assert_eq!(texture.width(), 4);
        assert_eq!(texture.height(), 3);
        assert_eq!(texture.pixel_format(), PixelFormat::Bgra8Unorm);
        assert_eq!(texture.mip_levels(), 1);
        assert!(texture.is_cpu_visible(), "an IOSurface texture is shared");

        let mut readback = vec![0u8; 4 * 3 * 4];
        for row in 0..3u32 {
            let start = usize::try_from(row).unwrap_or(0) * 16;
            let destination = readback
                .get_mut(start..start + 16)
                .expect("a row of the readback");
            texture
                .get_bytes(0, 0, row, 4, 1, destination, 16)
                .expect("a row of the texture");
        }
        assert_eq!(readback, expected, "the texture sees the surface's bytes");
    }

    #[test]
    fn a_locked_surface_refuses_a_second_lock() {
        let Ok(surface) = IoSurface::new(4, 4, PixelFormat::Rgba8Unorm) else {
            return;
        };
        let guard = surface.lock_write().expect("write lock");
        assert!(matches!(surface.lock_read(), Err(Error::IoSurface(_))));
        drop(guard);
        assert!(surface.lock_read().is_ok(), "the lock is released on drop");
    }

    #[test]
    fn row_u32_mut_writes_words_and_unused_surface_reports_not_in_use() {
        let Ok(surface) = IoSurface::new(4, 2, PixelFormat::Bgra8Unorm) else {
            return;
        };
        assert!(
            !surface.is_in_use(),
            "fresh surface is not held by compositor"
        );
        assert!(!surface.as_raw_ptr().is_null());
        {
            let mut guard = surface.lock_write().expect("write lock");
            let row = guard.row_u32_mut(1).expect("row 1");
            assert_eq!(row.len(), 4);
            row.copy_from_slice(&[0xFF11_2233, 0xFF44_5566, 0xFF77_8899, 0xFFAA_BBCC]);
            assert!(guard.row_u32_mut(2).is_none());
        }
        let guard = surface.lock_read().expect("read lock");
        let bytes = guard.row(1).expect("row 1 bytes");
        assert_eq!(bytes.get(..4), Some(&0xFF11_2233u32.to_ne_bytes()[..]));
    }
}
