//! The blit command encoder.
//!
//! [`begin`] opens a Metal blit encoder on a [`CommandBuffer`] and [`BlitEncoder`]
//! closes it on [`BlitEncoder::end`] or on drop, so an encoder cannot outlive the
//! scope that created it. Every copy validates its ranges and regions on the CPU
//! first: a byte range against [`Buffer::len`], a pixel region against the mip
//! level's dimensions, and a row pitch against the pixel format's block size.
//! BC formats are 4x4 blocks (8 bytes for BC1, 16 for BC2/BC3), so their
//! regions must be block-aligned.

use std::marker::PhantomData;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSRange;
use objc2_metal::{MTLBlitCommandEncoder, MTLCommandBuffer, MTLCommandEncoder, MTLOrigin, MTLSize};

use crate::buffer::Buffer;
use crate::command::CommandBuffer;
use crate::error::{Error, Result, check_range};
use crate::texture::{PixelFormat, Texture};

/// An open blit encoder. Every copy is recorded immediately; nothing runs until
/// the command buffer is committed.
pub struct BlitEncoder<'a> {
    raw: Retained<ProtocolObject<dyn MTLBlitCommandEncoder>>,
    ended: bool,
    /// The exclusive borrow of the command buffer, so no render or compute
    /// encoder can be live at the same time.
    _command_buffer: PhantomData<&'a mut CommandBuffer>,
}

/// Open a blit encoder on `command_buffer`, unless Metal refuses to provide one.
pub fn begin(command_buffer: &mut CommandBuffer) -> Result<BlitEncoder<'_>> {
    // INTEGRATION: once command.rs grows `CommandBuffer::begin_encoder`, claim
    // that guard here instead of creating the encoder from `raw()`, so the
    // borrow this function already demands becomes an enforced encoder slot.
    let raw = command_buffer
        .raw()
        .blitCommandEncoder()
        .ok_or(Error::Creation("blit command encoder"))?;
    Ok(BlitEncoder {
        raw,
        ended: false,
        _command_buffer: PhantomData,
    })
}

impl BlitEncoder<'_> {
    /// Copy `size` bytes between buffers.
    pub fn copy_buffer_to_buffer(
        &self,
        src: &Buffer,
        src_offset: u64,
        dst: &Buffer,
        dst_offset: u64,
        size: u64,
    ) -> Result<()> {
        check_range("blit source buffer", src_offset, size, src.len())?;
        check_range("blit destination buffer", dst_offset, size, dst.len())?;
        self.encode_copy_buffer(src, src_offset, dst, dst_offset, size)
    }

    /// Copy a rectangle of pixels from a buffer into `mip` of a texture.
    ///
    /// `bytes_per_row` is the source pitch: at least one row of the region
    /// (`size.width` texels, or `size.width / 4` blocks for a BC format) and
    /// the source is checked for `bytes_per_row * size.height` bytes.
    #[expect(
        clippy::too_many_arguments,
        reason = "one parameter per Metal copy argument; bundling hides the mapping"
    )]
    pub fn copy_buffer_to_texture(
        &self,
        src: &Buffer,
        src_offset: u64,
        bytes_per_row: u64,
        dst: &Texture,
        mip: u32,
        origin: MTLOrigin,
        size: MTLSize,
    ) -> Result<()> {
        check_region("blit texture region", dst, mip, origin, size)?;
        let row_bytes = row_bytes(dst.pixel_format(), as_u64(size.width))?;
        let bytes_per_image = check_pitched_buffer(
            "blit source buffer",
            src,
            src_offset,
            bytes_per_row,
            size,
            row_bytes,
        )?;
        self.encode_buffer_to_texture(
            src,
            src_offset,
            bytes_per_row,
            bytes_per_image,
            dst,
            mip,
            origin,
            size,
        )
    }

    /// Copy a rectangle of pixels from `mip` of a texture into a buffer.
    ///
    /// `bytes_per_row` is the destination pitch, validated exactly as in
    /// [`Self::copy_buffer_to_texture`].
    #[expect(
        clippy::too_many_arguments,
        reason = "one parameter per Metal copy argument; bundling hides the mapping"
    )]
    pub fn copy_texture_to_buffer(
        &self,
        src: &Texture,
        mip: u32,
        origin: MTLOrigin,
        size: MTLSize,
        dst: &Buffer,
        dst_offset: u64,
        bytes_per_row: u64,
    ) -> Result<()> {
        check_region("blit texture region", src, mip, origin, size)?;
        let row_bytes = row_bytes(src.pixel_format(), as_u64(size.width))?;
        let bytes_per_image = check_pitched_buffer(
            "blit destination buffer",
            dst,
            dst_offset,
            bytes_per_row,
            size,
            row_bytes,
        )?;
        self.encode_texture_to_buffer(
            src,
            mip,
            origin,
            size,
            dst,
            dst_offset,
            bytes_per_row,
            bytes_per_image,
        )
    }

    /// Copy a rectangle of pixels between two mip levels of equal format.
    #[expect(
        clippy::too_many_arguments,
        reason = "one parameter per Metal copy argument; bundling hides the mapping"
    )]
    pub fn copy_texture_to_texture(
        &self,
        src: &Texture,
        src_mip: u32,
        src_origin: MTLOrigin,
        dst: &Texture,
        dst_mip: u32,
        dst_origin: MTLOrigin,
        size: MTLSize,
    ) -> Result<()> {
        if src.pixel_format() != dst.pixel_format() {
            return Err(Error::InvalidArgument(
                "blit textures must share a pixel format",
            ));
        }
        check_region("blit source texture region", src, src_mip, src_origin, size)?;
        check_region(
            "blit destination texture region",
            dst,
            dst_mip,
            dst_origin,
            size,
        )?;
        self.encode_texture_to_texture(src, src_mip, src_origin, dst, dst_mip, dst_origin, size)
    }

    /// Fill `texture`'s mip chain down to level 0 from level 0.
    pub fn generate_mipmaps(&self, texture: &Texture) -> Result<()> {
        if texture.mip_levels() < 2 {
            return Err(Error::InvalidArgument(
                "texture has one mip level, so there is nothing to generate",
            ));
        }
        if texture.pixel_format().is_depth() {
            return Err(Error::InvalidArgument(
                "mipmap generation does not apply to depth formats",
            ));
        }
        self.raw.generateMipmapsForTexture(texture.raw());
        Ok(())
    }

    /// Write `value` to every byte of `offset..offset + len` of `buffer`.
    pub fn fill_buffer(&self, buffer: &Buffer, offset: u64, len: u64, value: u8) -> Result<()> {
        check_range("blit fill", offset, len, buffer.len())?;
        let range = NSRange::new(to_ns(offset)?, to_ns(len)?);
        self.raw.fillBuffer_range_value(buffer.raw(), range, value);
        Ok(())
    }

    /// Close the encoder. Dropping it does the same.
    pub fn end(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if !self.ended {
            self.ended = true;
            self.raw.endEncoding();
        }
    }

    #[expect(
        unsafe_code,
        reason = "Metal's buffer copy is unchecked on the GPU side"
    )]
    fn encode_copy_buffer(
        &self,
        src: &Buffer,
        src_offset: u64,
        dst: &Buffer,
        dst_offset: u64,
        size: u64,
    ) -> Result<()> {
        let src_offset = to_ns(src_offset)?;
        let dst_offset = to_ns(dst_offset)?;
        let size = to_ns(size)?;
        // SAFETY: both ranges were checked against the buffers' lengths by the
        // caller, so Metal neither reads past `src` nor writes past `dst`.
        unsafe {
            self.raw
                .copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                    src.raw(),
                    src_offset,
                    dst.raw(),
                    dst_offset,
                    size,
                );
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one parameter per Metal copy argument; bundling hides the mapping"
    )]
    #[expect(
        unsafe_code,
        reason = "Metal's buffer-to-texture copy is unchecked on the GPU side"
    )]
    fn encode_buffer_to_texture(
        &self,
        src: &Buffer,
        src_offset: u64,
        bytes_per_row: u64,
        bytes_per_image: u64,
        dst: &Texture,
        mip: u32,
        origin: MTLOrigin,
        size: MTLSize,
    ) -> Result<()> {
        let src_offset = to_ns(src_offset)?;
        let bytes_per_row = to_ns(bytes_per_row)?;
        let bytes_per_image = to_ns(bytes_per_image)?;
        let mip = to_ns(u64::from(mip))?;
        // SAFETY: the region was checked against `dst`'s mip dimensions and
        // `src_offset + bytes_per_row * size.height` against the buffer's
        // length, so Metal writes inside the texture level and reads inside the
        // buffer. Slice 0 is right for a 2D texture.
        unsafe {
            self.raw
                .copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    src.raw(),
                    src_offset,
                    bytes_per_row,
                    bytes_per_image,
                    size,
                    dst.raw(),
                    0,
                    mip,
                    origin,
                );
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one parameter per Metal copy argument; bundling hides the mapping"
    )]
    #[expect(
        unsafe_code,
        reason = "Metal's texture-to-buffer copy is unchecked on the GPU side"
    )]
    fn encode_texture_to_buffer(
        &self,
        src: &Texture,
        mip: u32,
        origin: MTLOrigin,
        size: MTLSize,
        dst: &Buffer,
        dst_offset: u64,
        bytes_per_row: u64,
        bytes_per_image: u64,
    ) -> Result<()> {
        let mip = to_ns(u64::from(mip))?;
        let dst_offset = to_ns(dst_offset)?;
        let bytes_per_row = to_ns(bytes_per_row)?;
        let bytes_per_image = to_ns(bytes_per_image)?;
        // SAFETY: mirror of the upload path — the region fits the source level
        // and `dst_offset + bytes_per_row * size.height` fits the buffer.
        unsafe {
            self.raw
                .copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                    src.raw(),
                    0,
                    mip,
                    origin,
                    size,
                    dst.raw(),
                    dst_offset,
                    bytes_per_row,
                    bytes_per_image,
                );
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one parameter per Metal copy argument; bundling hides the mapping"
    )]
    #[expect(
        unsafe_code,
        reason = "Metal's texture-to-texture copy is unchecked on the GPU side"
    )]
    fn encode_texture_to_texture(
        &self,
        src: &Texture,
        src_mip: u32,
        src_origin: MTLOrigin,
        dst: &Texture,
        dst_mip: u32,
        dst_origin: MTLOrigin,
        size: MTLSize,
    ) -> Result<()> {
        let src_mip = to_ns(u64::from(src_mip))?;
        let dst_mip = to_ns(u64::from(dst_mip))?;
        // SAFETY: both regions were checked against their own mip dimensions and
        // the formats match, which is the whole contract of the call.
        unsafe {
            self.raw
                .copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    src.raw(),
                    0,
                    src_mip,
                    src_origin,
                    size,
                    dst.raw(),
                    0,
                    dst_mip,
                    dst_origin,
                );
        }
        Ok(())
    }
}

impl Drop for BlitEncoder<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

impl std::fmt::Debug for BlitEncoder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlitEncoder")
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

/// Bytes per block and the block edge in pixels for a pixel format.
fn block_layout(format: PixelFormat) -> (u64, u64) {
    match format {
        PixelFormat::R8Unorm => (1, 1),
        PixelFormat::B5G6R5Unorm => (2, 1),
        PixelFormat::Bgra8Unorm | PixelFormat::Rgba8Unorm | PixelFormat::Depth32Float => (4, 1),
        // A combined depth+stencil texel is one 8-byte unit for blit purposes.
        PixelFormat::Depth32FloatStencil8 => (8, 1),
        PixelFormat::Bc1Rgba => (8, 4),
        PixelFormat::Bc2Rgba | PixelFormat::Bc3Rgba => (16, 4),
    }
}

/// Bytes a row of `width` texels occupies in `format`.
fn row_bytes(format: PixelFormat, width: u64) -> Result<u64> {
    let (block_bytes, edge) = block_layout(format);
    let blocks = width
        .checked_add(edge - 1)
        .and_then(|padded| padded.checked_div(edge))
        .ok_or(Error::InvalidArgument("blit region width overflows"))?;
    blocks
        .checked_mul(block_bytes)
        .ok_or(Error::InvalidArgument("blit row size overflows"))
}

/// Validate a pixel region against `texture`'s `mip` level.
fn check_region(
    what: &'static str,
    texture: &Texture,
    mip: u32,
    origin: MTLOrigin,
    size: MTLSize,
) -> Result<()> {
    check_range(what, u64::from(mip), 1, u64::from(texture.mip_levels()))?;
    if size.width == 0 || size.height == 0 || size.depth == 0 {
        return Err(Error::InvalidArgument("blit region must be non-empty"));
    }
    if size.depth != 1 || origin.z != 0 {
        return Err(Error::InvalidArgument("blit regions are two-dimensional"));
    }
    let (level_width, level_height) = level_size(texture, mip);
    check_range(what, as_u64(origin.x), as_u64(size.width), level_width)?;
    check_range(what, as_u64(origin.y), as_u64(size.height), level_height)?;
    let (_, edge) = block_layout(texture.pixel_format());
    if edge > 1
        && (!as_u64(origin.x).is_multiple_of(edge)
            || !as_u64(origin.y).is_multiple_of(edge)
            || !as_u64(size.width).is_multiple_of(edge)
            || !as_u64(size.height).is_multiple_of(edge))
    {
        return Err(Error::InvalidArgument(
            "compressed blit regions must be block-aligned",
        ));
    }
    Ok(())
}

/// Dimensions of `mip` of `texture`; mips below 1 pixel stay 1.
fn level_size(texture: &Texture, mip: u32) -> (u64, u64) {
    let shift = u64::from(mip).min(63);
    (
        (u64::from(texture.width()) >> shift).max(1),
        (u64::from(texture.height()) >> shift).max(1),
    )
}

/// Validate the pitched side of a buffer copy and return its padded size, the
/// `bytesPerImage` Metal expects.
fn check_pitched_buffer(
    what: &'static str,
    buffer: &Buffer,
    offset: u64,
    bytes_per_row: u64,
    size: MTLSize,
    row_bytes: u64,
) -> Result<u64> {
    if bytes_per_row < row_bytes {
        return Err(Error::InvalidArgument(
            "bytes per row is smaller than one row of the blit region",
        ));
    }
    let total = bytes_per_row
        .checked_mul(as_u64(size.height))
        .ok_or(Error::InvalidArgument("blit buffer region overflows"))?;
    check_range(what, offset, total, buffer.len())?;
    Ok(total)
}

fn as_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn to_ns(value: u64) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| Error::InvalidArgument("byte count does not fit the platform's NSUInteger"))
}

#[cfg(test)]
mod tests {
    use objc2_metal::{MTLCommandQueue, MTLDevice, MTLStorageMode, MTLTextureDescriptor};

    use super::*;
    use crate::buffer::StorageMode;
    use crate::device::Device;

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    /// A command buffer to record into. command.rs has no constructors yet, so
    /// the test builds its shell directly.
    fn command_buffer(device: &Device) -> Option<CommandBuffer> {
        let queue = device.raw().newCommandQueue()?;
        let raw = queue.commandBuffer()?;
        Some(CommandBuffer { raw })
    }

    /// Commit and drain, returning whether Metal reported an error.
    fn commit_ok(command_buffer: &CommandBuffer) -> bool {
        command_buffer.raw().commit();
        command_buffer.raw().waitUntilCompleted();
        command_buffer.raw().error().is_none()
    }

    #[expect(
        unsafe_code,
        reason = "objc2 declares the 2D descriptor constructor unsafe"
    )]
    fn texture(device: &Device, width: u32, height: u32, format: PixelFormat) -> Option<Texture> {
        let width_ns = usize::try_from(width).ok()?;
        let height_ns = usize::try_from(height).ok()?;
        // SAFETY: the descriptor is a local factory object; non-zero dimensions
        // are all it documents as a requirement.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format.to_mtl(),
                width_ns,
                height_ns,
                false,
            )
        };
        descriptor.setStorageMode(MTLStorageMode::Shared);
        let raw = device.raw().newTextureWithDescriptor(&descriptor)?;
        Some(Texture {
            raw,
            width,
            height,
            format,
            mip_levels: 1,
        })
    }

    const PIXELS: [u32; 16] = [
        0x0102_0304,
        0x0506_0708,
        0x090a_0b0c,
        0x0d0e_0f10,
        0x1112_1314,
        0x1516_1718,
        0x191a_1b1c,
        0x1d1e_1f20,
        0x2122_2324,
        0x2526_2728,
        0x292a_2b2c,
        0x2d2e_2f30,
        0x3132_3334,
        0x3536_3738,
        0x393a_3b3c,
        0x3d3e_3f40,
    ];

    #[test]
    fn buffer_to_buffer_round_trip_through_private() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let src = Buffer::with_data(&device, &PIXELS, StorageMode::Shared).unwrap();
        let private = Buffer::new(&device, 64, StorageMode::Private).unwrap();
        let back = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let blit = begin(&mut command_buffer).unwrap();
        blit.copy_buffer_to_buffer(&src, 0, &private, 0, 64)
            .unwrap();
        blit.copy_buffer_to_buffer(&private, 0, &back, 0, 64)
            .unwrap();
        blit.end();
        assert!(commit_ok(&command_buffer), "Metal reported a blit error");
        let mut out = [0u32; 16];
        back.read(0, &mut out).unwrap();
        assert_eq!(out, PIXELS);
    }

    #[test]
    fn oversize_buffer_blit_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let src = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let dst = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let blit = begin(&mut command_buffer).unwrap();
        assert!(matches!(
            blit.copy_buffer_to_buffer(&src, 0, &dst, 0, 65),
            Err(Error::OutOfBounds { limit: 64, .. })
        ));
        assert!(matches!(
            blit.copy_buffer_to_buffer(&src, 32, &dst, 0, 64),
            Err(Error::OutOfBounds { start: 32, .. })
        ));
    }

    #[test]
    fn buffer_texture_round_trip() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let Some(target) = texture(&device, 4, 4, PixelFormat::Bgra8Unorm) else {
            return;
        };
        let src = Buffer::with_data(&device, &PIXELS, StorageMode::Shared).unwrap();
        let back = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let origin = MTLOrigin { x: 0, y: 0, z: 0 };
        let size = MTLSize {
            width: 4,
            height: 4,
            depth: 1,
        };
        let blit = begin(&mut command_buffer).unwrap();
        blit.copy_buffer_to_texture(&src, 0, 16, &target, 0, origin, size)
            .unwrap();
        blit.copy_texture_to_buffer(&target, 0, origin, size, &back, 0, 16)
            .unwrap();
        blit.end();
        assert!(commit_ok(&command_buffer), "Metal reported a blit error");
        let mut out = [0u32; 16];
        back.read(0, &mut out).unwrap();
        assert_eq!(out, PIXELS);
    }

    #[test]
    fn texture_to_texture_copies_a_subregion() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let (Some(src), Some(dst)) = (
            texture(&device, 4, 4, PixelFormat::Bgra8Unorm),
            texture(&device, 4, 4, PixelFormat::Bgra8Unorm),
        ) else {
            return;
        };
        let source = Buffer::with_data(&device, &PIXELS, StorageMode::Shared).unwrap();
        let blank = Buffer::with_data(&device, &[0u32; 16], StorageMode::Shared).unwrap();
        let back = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let zero = MTLOrigin { x: 0, y: 0, z: 0 };
        let one = MTLOrigin { x: 1, y: 1, z: 0 };
        let full = MTLSize {
            width: 4,
            height: 4,
            depth: 1,
        };
        let quarter = MTLSize {
            width: 2,
            height: 2,
            depth: 1,
        };
        let blit = begin(&mut command_buffer).unwrap();
        blit.copy_buffer_to_texture(&source, 0, 16, &src, 0, zero, full)
            .unwrap();
        // Define every texel of the destination, so the untouched border is
        // observable rather than whatever the allocation happened to hold.
        blit.copy_buffer_to_texture(&blank, 0, 16, &dst, 0, zero, full)
            .unwrap();
        blit.copy_texture_to_texture(&src, 0, zero, &dst, 0, one, quarter)
            .unwrap();
        blit.copy_texture_to_buffer(&dst, 0, zero, full, &back, 0, 16)
            .unwrap();
        blit.end();
        assert!(commit_ok(&command_buffer), "Metal reported a blit error");
        let mut out = [0u32; 16];
        back.read(0, &mut out).unwrap();
        assert_eq!(
            out,
            [
                0, 0, 0, 0, 0, PIXELS[0], PIXELS[1], 0, 0, PIXELS[4], PIXELS[5], 0, 0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn texture_region_and_pitch_are_validated() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let Some(target) = texture(&device, 4, 4, PixelFormat::Bgra8Unorm) else {
            return;
        };
        let src = Buffer::new(&device, 256, StorageMode::Shared).unwrap();
        let blit = begin(&mut command_buffer).unwrap();
        let zero = MTLOrigin { x: 0, y: 0, z: 0 };
        // 8x8 does not fit a 4x4 level.
        let oversized = MTLSize {
            width: 8,
            height: 8,
            depth: 1,
        };
        assert!(matches!(
            blit.copy_buffer_to_texture(&src, 0, 64, &target, 0, zero, oversized),
            Err(Error::OutOfBounds { limit: 4, .. })
        ));
        // A pitch below one row of the region.
        let full = MTLSize {
            width: 4,
            height: 4,
            depth: 1,
        };
        assert!(matches!(
            blit.copy_buffer_to_texture(&src, 0, 8, &target, 0, zero, full),
            Err(Error::InvalidArgument(_))
        ));
        // A pitch that looks fine but runs past the buffer.
        assert!(matches!(
            blit.copy_buffer_to_texture(&src, 0, 128, &target, 0, zero, full),
            Err(Error::OutOfBounds { limit: 256, .. })
        ));
        // A mip level the texture does not have.
        assert!(matches!(
            blit.copy_texture_to_buffer(&target, 3, zero, full, &src, 0, 16),
            Err(Error::OutOfBounds { .. })
        ));
    }

    #[test]
    fn fill_buffer_writes_the_range() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let buffer = Buffer::new(&device, 16, StorageMode::Shared).unwrap();
        let blit = begin(&mut command_buffer).unwrap();
        blit.fill_buffer(&buffer, 4, 8, 0xff).unwrap();
        assert!(matches!(
            blit.fill_buffer(&buffer, 8, 16, 0xff),
            Err(Error::OutOfBounds { .. })
        ));
        blit.end();
        assert!(commit_ok(&command_buffer), "Metal reported a blit error");
        let mut out = [0u8; 16];
        buffer.read(0, &mut out).unwrap();
        assert_eq!(
            out,
            [
                0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn mipmap_generation_needs_mips() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let Some(single_level) = texture(&device, 4, 4, PixelFormat::Bgra8Unorm) else {
            return;
        };
        let blit = begin(&mut command_buffer).unwrap();
        assert!(matches!(
            blit.generate_mipmaps(&single_level),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn dropping_the_encoder_ends_it() {
        let Some(device) = device() else {
            return;
        };
        let Some(mut command_buffer) = command_buffer(&device) else {
            return;
        };
        let src = Buffer::with_data(&device, &PIXELS, StorageMode::Shared).unwrap();
        let dst = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        {
            let blit = begin(&mut command_buffer).unwrap();
            blit.copy_buffer_to_buffer(&src, 0, &dst, 0, 64).unwrap();
        }
        assert!(commit_ok(&command_buffer), "Metal reported a blit error");
        let mut out = [0u32; 16];
        dst.read(0, &mut out).unwrap();
        assert_eq!(out, PIXELS);
    }
}
