//! The blit command encoder.
//!
//! [`begin`] opens a Metal blit encoder on a [`CommandBuffer`] and [`BlitEncoder`]
//! closes it on [`BlitEncoder::end`] or on drop, so an encoder cannot outlive the
//! scope that created it. Every copy validates its ranges and regions on the CPU
//! first: a byte range against [`Buffer::len`], a pixel region against the mip
//! level's dimensions, and a row pitch against the pixel format's block size —
//! [`PixelFormat::min_bytes_per_row`] and [`PixelFormat::block_dimensions`], the
//! same table [`Texture`] sizes its own copies with. BC formats are 4x4 blocks
//! (8 bytes for BC1, 16 for BC2/BC3), so their regions must be block-aligned.
//!
//! The binding itself is safe to drop: Metal's command buffer retains what an
//! encoder binds, and this crate never clears `retainedReferences`.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSRange;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBlitOption, MTLCommandBuffer, MTLCommandEncoder, MTLOrigin, MTLSize,
};

use crate::buffer::Buffer;
use crate::command::{CommandBuffer, EncoderGuard};
use crate::error::{Error, Result, check_range};
use crate::sync::Fence;
use crate::texture::{PixelFormat, Texture};

/// A box of texels in one mip level of one array slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureRegion {
    /// Array slice, or cube face; `0` for a 3D texture.
    pub slice: u32,
    /// Mip level.
    pub mip: u32,
    /// First texel, `z` being the depth plane of a 3D texture.
    pub origin: [u32; 3],
    /// Extent in texels; the depth is 1 unless the texture is 3D.
    pub size: [u32; 3],
}

impl TextureRegion {
    /// Check the box against `texture`, and convert it for Metal.
    ///
    /// A block-compressed box must start on a block boundary; it may end short
    /// of one only at the level's own edge, which is what Metal allows.
    fn check(&self, what: &'static str, texture: &Texture) -> Result<(MTLOrigin, MTLSize)> {
        check_range(
            what,
            u64::from(self.slice),
            1,
            u64::from(texture.array_length()),
        )?;
        check_range(
            what,
            u64::from(self.mip),
            1,
            u64::from(texture.mip_levels()),
        )?;
        if self.size.contains(&0) {
            return Err(Error::InvalidArgument("blit region must be non-empty"));
        }
        let (width, height) = level_size(texture, self.mip);
        let depth = (u64::from(texture.depth()) >> self.mip.min(63)).max(1);
        for (axis, limit) in [width, height, depth].into_iter().enumerate() {
            let origin = u64::from(self.origin.get(axis).copied().unwrap_or(0));
            let size = u64::from(self.size.get(axis).copied().unwrap_or(0));
            check_range(what, origin, size, limit)?;
            let Some((edge, _)) = texture.pixel_format().block_dimensions() else {
                continue;
            };
            let edge = u64::from(edge);
            if axis < 2
                && (!origin.is_multiple_of(edge)
                    || (!size.is_multiple_of(edge) && origin.saturating_add(size) != limit))
            {
                return Err(Error::InvalidArgument(
                    "compressed blit regions must be block-aligned",
                ));
            }
        }
        let [x, y, z] = self.origin.map(u64::from);
        let [w, h, d] = self.size.map(u64::from);
        Ok((
            MTLOrigin {
                x: to_ns(x)?,
                y: to_ns(y)?,
                z: to_ns(z)?,
            },
            MTLSize {
                width: to_ns(w)?,
                height: to_ns(h)?,
                depth: to_ns(d)?,
            },
        ))
    }

    /// Check `pitches` (bytes per row, bytes per image) at `offset` of `buffer`
    /// against the texels this box moves.
    fn check_buffer(
        &self,
        what: &'static str,
        format: PixelFormat,
        buffer: &Buffer,
        offset: u64,
        pitches: (u64, u64),
    ) -> Result<()> {
        let (row, image) = pitches;
        let [width, height, depth] = self.size;
        let row_bytes = u64::from(format.min_bytes_per_row(width));
        let rows = u64::from(format.row_count(height));
        if row < row_bytes || image < row.saturating_mul(rows.saturating_sub(1)) {
            return Err(Error::InvalidArgument(
                "blit pitch is smaller than the region it covers",
            ));
        }
        // The last row of the last plane needs only its own texels.
        let needed = image
            .saturating_mul(u64::from(depth.saturating_sub(1)))
            .saturating_add(row.saturating_mul(rows.saturating_sub(1)))
            .saturating_add(row_bytes);
        check_range(what, offset, needed, buffer.len())
    }
}

/// Which plane of a texture a copy to or from a buffer moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Aspect {
    /// The colour of a colour texture, or the only plane of a depth or stencil
    /// one.
    Whole,
    /// The 32-bit depths of a combined depth-stencil texture.
    Depth,
    /// The 8-bit stencil values of a combined depth-stencil texture.
    Stencil,
}

impl Aspect {
    fn to_mtl(self) -> MTLBlitOption {
        match self {
            Self::Whole => MTLBlitOption::None,
            Self::Depth => MTLBlitOption::DepthFromDepthStencil,
            Self::Stencil => MTLBlitOption::StencilFromDepthStencil,
        }
    }

    /// The layout of this plane's texels in a buffer.
    fn buffer_format(self, texture: &Texture) -> Result<PixelFormat> {
        let format = texture.pixel_format();
        let combined = format.is_depth() && format.has_stencil();
        match self {
            Self::Whole if !combined => Ok(format),
            Self::Depth if combined => Ok(PixelFormat::Depth32Float),
            Self::Stencil if combined => Ok(PixelFormat::Stencil8),
            _ => Err(Error::InvalidArgument(
                "a combined depth-stencil texture is copied one plane at a time",
            )),
        }
    }
}

/// An open blit encoder. Every copy is recorded immediately; nothing runs until
/// the command buffer is committed.
pub struct BlitEncoder<'a> {
    raw: Retained<ProtocolObject<dyn MTLBlitCommandEncoder>>,
    ended: bool,
    /// The command buffer's encoder claim, held for as long as this encoder
    /// exists so no render or compute encoder can be live at the same time, and
    /// released after `endEncoding` (declaration order drops `raw` first).
    _guard: EncoderGuard<'a>,
}

/// Open a blit encoder on `command_buffer`, unless Metal refuses to provide one.
///
/// # Errors
///
/// [`Error::InvalidArgument`] when another encoder is already open on the
/// command buffer, and [`Error::Creation`] when Metal returns no blit encoder.
pub fn begin(command_buffer: &CommandBuffer) -> Result<BlitEncoder<'_>> {
    let guard = command_buffer.begin_encoder()?;
    let raw = guard
        .raw()
        .blitCommandEncoder()
        .ok_or(Error::Creation("blit command encoder"))?;
    Ok(BlitEncoder {
        raw,
        ended: false,
        _guard: guard,
    })
}

impl BlitEncoder<'_> {
    /// The underlying Metal object, or an error once the encoder has ended.
    ///
    /// Sibling modules (`query`) record on the same encoder through this, so
    /// that the ended check happens in one place.
    pub(crate) fn raw_encoder(&self) -> Result<&ProtocolObject<dyn MTLBlitCommandEncoder>> {
        if self.ended {
            return Err(Error::InvalidArgument("blit encoder already ended"));
        }
        Ok(&self.raw)
    }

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
    /// (`size.width` texels, or `size.width / 4` blocks for a BC format). The
    /// source is checked for `bytes_per_row * rows`, where a block-compressed
    /// region has one row per block row rather than per pixel row.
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
        let rows = rows(dst.pixel_format(), size.height)?;
        let bytes_per_image = check_pitched_buffer(
            "blit source buffer",
            src,
            src_offset,
            bytes_per_row,
            rows,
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
        let rows = rows(src.pixel_format(), size.height)?;
        let bytes_per_image = check_pitched_buffer(
            "blit destination buffer",
            dst,
            dst_offset,
            bytes_per_row,
            rows,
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

    /// Copy pitched bytes of `src` into a box of texels of `dst`, in any slice or
    /// depth plane.
    ///
    /// `pitches` is `(bytes per row, bytes per image)`.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] when the box leaves the texture or the buffer, and
    /// [`Error::InvalidArgument`] for a pitch below one row or a combined
    /// depth-stencil format, whose planes have no single buffer layout.
    pub fn upload_region(
        &self,
        src: &Buffer,
        src_offset: u64,
        pitches: (u64, u64),
        dst: &Texture,
        region: &TextureRegion,
    ) -> Result<()> {
        self.upload_plane(src, src_offset, pitches, dst, region, Aspect::Whole)
    }

    /// [`Self::upload_region`], into one plane of a depth-stencil texture.
    ///
    /// # Errors
    ///
    /// As [`Self::upload_region`], and [`Error::InvalidArgument`] when `dst` has
    /// no such plane.
    #[expect(unsafe_code, reason = "Metal's copy is unchecked on the GPU side")]
    pub fn upload_plane(
        &self,
        src: &Buffer,
        src_offset: u64,
        pitches: (u64, u64),
        dst: &Texture,
        region: &TextureRegion,
        aspect: Aspect,
    ) -> Result<()> {
        let (origin, size) = region.check("blit texture region", dst)?;
        region.check_buffer(
            "blit source buffer",
            aspect.buffer_format(dst)?,
            src,
            src_offset,
            pitches,
        )?;
        let (offset, row, image) = (to_ns(src_offset)?, to_ns(pitches.0)?, to_ns(pitches.1)?);
        let (slice, mip) = (
            to_ns(u64::from(region.slice))?,
            to_ns(u64::from(region.mip))?,
        );
        // SAFETY: the box was checked against `dst`'s slice, level and extent,
        // and the pitched range it reads against `src`'s length.
        unsafe {
            self.raw
                .copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin_options(
                    src.raw(), offset, row, image, size, dst.raw(), slice, mip, origin, aspect.to_mtl(),
                );
        }
        Ok(())
    }

    /// The reverse of [`Self::upload_region`].
    ///
    /// # Errors
    ///
    /// As [`Self::upload_region`].
    pub fn download_region(
        &self,
        src: &Texture,
        region: &TextureRegion,
        dst: &Buffer,
        dst_offset: u64,
        pitches: (u64, u64),
    ) -> Result<()> {
        self.download_plane(src, region, dst, dst_offset, pitches, Aspect::Whole)
    }

    /// [`Self::download_region`], out of one plane of a depth-stencil texture.
    ///
    /// # Errors
    ///
    /// As [`Self::download_region`], and [`Error::InvalidArgument`] when `src`
    /// has no such plane.
    #[expect(unsafe_code, reason = "Metal's copy is unchecked on the GPU side")]
    pub fn download_plane(
        &self,
        src: &Texture,
        region: &TextureRegion,
        dst: &Buffer,
        dst_offset: u64,
        pitches: (u64, u64),
        aspect: Aspect,
    ) -> Result<()> {
        let (origin, size) = region.check("blit texture region", src)?;
        region.check_buffer(
            "blit destination buffer",
            aspect.buffer_format(src)?,
            dst,
            dst_offset,
            pitches,
        )?;
        let (offset, row, image) = (to_ns(dst_offset)?, to_ns(pitches.0)?, to_ns(pitches.1)?);
        let (slice, mip) = (
            to_ns(u64::from(region.slice))?,
            to_ns(u64::from(region.mip))?,
        );
        // SAFETY: the box was checked against `src`'s slice, level and extent,
        // and the pitched range it writes against `dst`'s length.
        unsafe {
            self.raw
                .copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_options(
                    src.raw(), slice, mip, origin, size, dst.raw(), offset, row, image, aspect.to_mtl(),
                );
        }
        Ok(())
    }

    /// Copy `region` of `src` to `(slice, mip, origin)` of `dst`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the two differ in pixel format or sample
    /// count, and [`Error::OutOfBounds`] when either box leaves its texture.
    #[expect(unsafe_code, reason = "Metal's copy is unchecked on the GPU side")]
    pub fn copy_region(
        &self,
        src: &Texture,
        region: &TextureRegion,
        dst: &Texture,
        dst_slice: u32,
        dst_mip: u32,
        dst_origin: [u32; 3],
    ) -> Result<()> {
        if src.pixel_format() != dst.pixel_format() || src.sample_count() != dst.sample_count() {
            return Err(Error::InvalidArgument(
                "blit textures must share a pixel format and sample count",
            ));
        }
        let (src_origin, size) = region.check("blit source texture region", src)?;
        let (origin, _) = TextureRegion {
            slice: dst_slice,
            mip: dst_mip,
            origin: dst_origin,
            size: region.size,
        }
        .check("blit destination texture region", dst)?;
        let (src_slice, src_mip) = (
            to_ns(u64::from(region.slice))?,
            to_ns(u64::from(region.mip))?,
        );
        let (slice, mip) = (to_ns(u64::from(dst_slice))?, to_ns(u64::from(dst_mip))?);
        // SAFETY: both boxes were checked against their own texture's slice,
        // level and extent, and the formats and sample counts match.
        unsafe {
            self.raw
                .copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    src.raw(), src_slice, src_mip, src_origin, size, dst.raw(), slice, mip, origin,
                );
        }
        Ok(())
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

    /// Publish everything this encoder has recorded so far to any encoder that
    /// waits on `fence`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the encoder has already ended.
    pub fn update_fence(&self, fence: &Fence) -> Result<()> {
        self.raw_encoder()?.updateFence(fence.raw());
        Ok(())
    }

    /// Hold everything this encoder records from here until `fence` is updated.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the encoder has already ended.
    pub fn wait_for_fence(&self, fence: &Fence) -> Result<()> {
        self.raw_encoder()?.waitForFence(fence.raw());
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

/// Bytes a row of `width` texels occupies in `format`.
///
/// The layout itself lives in [`crate::texture`], so a blit and a CPU texture
/// copy can never disagree about how wide a row is.
fn row_bytes(format: PixelFormat, width: u64) -> Result<u64> {
    let width = u32::try_from(width)
        .map_err(|_| Error::Unsupported("blit region width exceeds 2^32 pixels"))?;
    Ok(u64::from(format.min_bytes_per_row(width)))
}

/// Rows a `height`-pixel-tall region occupies in `format`: one per pixel, or
/// one per block row when the format is block-compressed.
///
/// The layout lives in [`crate::texture`], so the pitch a blit expects and the
/// one a CPU texture copy accepts cannot disagree.
fn rows(format: PixelFormat, height: usize) -> Result<u64> {
    let height = u32::try_from(height)
        .map_err(|_| Error::Unsupported("blit region height exceeds 2^32 pixels"))?;
    Ok(u64::from(format.row_count(height)))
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
    if let Some((edge_width, edge_height)) = texture.pixel_format().block_dimensions() {
        let edge_width = u64::from(edge_width);
        let edge_height = u64::from(edge_height);
        if !as_u64(origin.x).is_multiple_of(edge_width)
            || !as_u64(origin.y).is_multiple_of(edge_height)
            || !as_u64(size.width).is_multiple_of(edge_width)
            || !as_u64(size.height).is_multiple_of(edge_height)
        {
            return Err(Error::InvalidArgument(
                "compressed blit regions must be block-aligned",
            ));
        }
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
///
/// `rows` is the number of rows of `bytes_per_row` bytes the copy touches, which
/// is the region height for an uncompressed format and the block-row count for
/// a compressed one.
fn check_pitched_buffer(
    what: &'static str,
    buffer: &Buffer,
    offset: u64,
    bytes_per_row: u64,
    rows: u64,
    row_bytes: u64,
) -> Result<u64> {
    if bytes_per_row < row_bytes {
        return Err(Error::InvalidArgument(
            "bytes per row is smaller than one row of the blit region",
        ));
    }
    let total = bytes_per_row
        .checked_mul(rows)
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
    use super::*;
    use crate::buffer::StorageMode;
    use crate::device::Device;
    use crate::texture::{StorageMode as TextureStorageMode, TextureDescriptor};

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    /// An uncommitted command buffer from a queue of `device`.
    ///
    /// The queue itself may be dropped: a committed buffer retains the queue it
    /// was made from.
    fn command_buffer(device: &Device) -> Option<CommandBuffer> {
        device.new_command_queue().ok()?.command_buffer().ok()
    }

    /// Commit and drain, returning whether Metal reported an error.
    fn commit_ok(command_buffer: CommandBuffer) -> bool {
        let committed = command_buffer.commit();
        committed.wait_until_completed();
        committed.error().is_none()
    }

    /// A shared-storage texture of `format`, using the real descriptor path.
    fn texture(device: &Device, width: u32, height: u32, format: PixelFormat) -> Option<Texture> {
        Texture::new(
            device,
            &TextureDescriptor::new(width, height, format)
                .with_storage_mode(TextureStorageMode::Shared),
        )
        .ok()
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
        let Some(command_buffer) = command_buffer(&device) else {
            return;
        };
        let src = Buffer::with_data(&device, &PIXELS, StorageMode::Shared).unwrap();
        let private = Buffer::new(&device, 64, StorageMode::Private).unwrap();
        let back = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let blit = begin(&command_buffer).unwrap();
        blit.copy_buffer_to_buffer(&src, 0, &private, 0, 64)
            .unwrap();
        blit.copy_buffer_to_buffer(&private, 0, &back, 0, 64)
            .unwrap();
        blit.end();
        assert!(commit_ok(command_buffer), "Metal reported a blit error");
        let mut out = [0u32; 16];
        back.read(0, &mut out).unwrap();
        assert_eq!(out, PIXELS);
    }

    #[test]
    fn oversize_buffer_blit_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let Some(command_buffer) = command_buffer(&device) else {
            return;
        };
        let src = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let dst = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        let blit = begin(&command_buffer).unwrap();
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
        let Some(command_buffer) = command_buffer(&device) else {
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
        let blit = begin(&command_buffer).unwrap();
        blit.copy_buffer_to_texture(&src, 0, 16, &target, 0, origin, size)
            .unwrap();
        blit.copy_texture_to_buffer(&target, 0, origin, size, &back, 0, 16)
            .unwrap();
        blit.end();
        assert!(commit_ok(command_buffer), "Metal reported a blit error");
        let mut out = [0u32; 16];
        back.read(0, &mut out).unwrap();
        assert_eq!(out, PIXELS);
    }

    #[test]
    fn texture_to_texture_copies_a_subregion() {
        let Some(device) = device() else {
            return;
        };
        let Some(command_buffer) = command_buffer(&device) else {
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
        let blit = begin(&command_buffer).unwrap();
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
        assert!(commit_ok(command_buffer), "Metal reported a blit error");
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
        let Some(command_buffer) = command_buffer(&device) else {
            return;
        };
        let Some(target) = texture(&device, 4, 4, PixelFormat::Bgra8Unorm) else {
            return;
        };
        let src = Buffer::new(&device, 256, StorageMode::Shared).unwrap();
        let blit = begin(&command_buffer).unwrap();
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

    /// Four distinct blocks of `block_bytes` bytes, so a blit that reorders,
    /// truncates or pads them is visible in the comparison.
    fn blocks(block_bytes: usize) -> Vec<u8> {
        (0..4 * block_bytes)
            .map(|index| u8::try_from(index + 1).unwrap_or(0))
            .collect()
    }

    #[test]
    fn compressed_textures_blit_through_a_buffer() {
        let Some(device) = device() else {
            return;
        };
        if !device.supports_bc_texture_compression() {
            return;
        }
        // An 8x8 level is 2x2 blocks, so the buffer holds two block rows.
        for (format, bytes_per_row) in [(PixelFormat::Bc1Rgba, 16u64), (PixelFormat::Bc3Rgba, 32)] {
            let Some(command_buffer) = command_buffer(&device) else {
                return;
            };
            let block_bytes = usize::try_from(format.bytes_per_block().expect("a BC format"))
                .expect("block size fits usize");
            let uploaded = blocks(block_bytes);
            let Some(src) = texture(&device, 8, 8, format) else {
                return;
            };
            let Some(dst) = texture(&device, 8, 8, format) else {
                return;
            };
            src.replace_region(
                0,
                0,
                0,
                8,
                8,
                &uploaded,
                u32::try_from(bytes_per_row).unwrap(),
            )
            .expect("2x2 blocks fit an 8x8 level");
            let pitched = Buffer::new(&device, bytes_per_row * 2, StorageMode::Shared).unwrap();
            let origin = MTLOrigin { x: 0, y: 0, z: 0 };
            let size = MTLSize {
                width: 8,
                height: 8,
                depth: 1,
            };
            let blit = begin(&command_buffer).unwrap();
            blit.copy_texture_to_buffer(&src, 0, origin, size, &pitched, 0, bytes_per_row)
                .expect("a block-compressed readback");
            blit.copy_buffer_to_texture(&pitched, 0, bytes_per_row, &dst, 0, origin, size)
                .expect("a block-compressed upload");
            blit.end();
            assert!(commit_ok(command_buffer), "Metal reported a blit error");

            // The two copies address exactly two block rows.
            let mut out = vec![0u8; usize::try_from(bytes_per_row * 2).unwrap()];
            pitched.read(0, &mut out).unwrap();
            assert_eq!(
                out, uploaded,
                "{format:?} blit through a buffer keeps every block"
            );

            // And the texture the blocks were copied back into holds them too.
            let mut back = vec![0u8; uploaded.len()];
            dst.get_bytes(
                0,
                0,
                0,
                8,
                8,
                &mut back,
                u32::try_from(bytes_per_row).unwrap(),
            )
            .expect("a readback of the destination level");
            assert_eq!(back, uploaded, "{format:?} keeps the blocks it received");
        }
    }

    #[test]
    fn compressed_blit_regions_are_block_aligned_and_pitched() {
        let Some(device) = device() else {
            return;
        };
        if !device.supports_bc_texture_compression() {
            return;
        }
        let Some(command_buffer) = command_buffer(&device) else {
            return;
        };
        let Some(target) = texture(&device, 8, 8, PixelFormat::Bc1Rgba) else {
            return;
        };
        let buffer = Buffer::new(&device, 32, StorageMode::Shared).unwrap();
        let blit = begin(&command_buffer).unwrap();
        let zero = MTLOrigin { x: 0, y: 0, z: 0 };
        let block_row = MTLSize {
            width: 4,
            height: 4,
            depth: 1,
        };
        // One 4x4 block is 8 bytes, and an 8-pixel-wide block row is 16.
        blit.copy_buffer_to_texture(&buffer, 0, 8, &target, 0, zero, block_row)
            .expect("one block fits");
        assert!(matches!(
            blit.copy_buffer_to_texture(&buffer, 0, 4, &target, 0, zero, block_row),
            Err(Error::InvalidArgument(_))
        ));
        // A pitch that looks fine for the width still runs past the buffer: two
        // block rows of 16 bytes is 32 bytes, a pitch of 32 is 64.
        let full = MTLSize {
            width: 8,
            height: 8,
            depth: 1,
        };
        assert!(matches!(
            blit.copy_buffer_to_texture(&buffer, 0, 32, &target, 0, zero, full),
            Err(Error::OutOfBounds { limit: 32, .. })
        ));
        // Regions inside a block are not addressable.
        let misaligned = MTLOrigin { x: 2, y: 0, z: 0 };
        assert!(matches!(
            blit.copy_texture_to_buffer(&target, 0, misaligned, block_row, &buffer, 0, 8),
            Err(Error::InvalidArgument(_))
        ));
        let half_block = MTLSize {
            width: 2,
            height: 2,
            depth: 1,
        };
        assert!(matches!(
            blit.copy_texture_to_buffer(&target, 0, zero, half_block, &buffer, 0, 8),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn fill_buffer_writes_the_range() {
        let Some(device) = device() else {
            return;
        };
        let Some(command_buffer) = command_buffer(&device) else {
            return;
        };
        let buffer = Buffer::new(&device, 16, StorageMode::Shared).unwrap();
        let blit = begin(&command_buffer).unwrap();
        blit.fill_buffer(&buffer, 4, 8, 0xff).unwrap();
        assert!(matches!(
            blit.fill_buffer(&buffer, 8, 16, 0xff),
            Err(Error::OutOfBounds { .. })
        ));
        blit.end();
        assert!(commit_ok(command_buffer), "Metal reported a blit error");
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
        let Some(command_buffer) = command_buffer(&device) else {
            return;
        };
        let Some(single_level) = texture(&device, 4, 4, PixelFormat::Bgra8Unorm) else {
            return;
        };
        let blit = begin(&command_buffer).unwrap();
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
        let Some(command_buffer) = command_buffer(&device) else {
            return;
        };
        let src = Buffer::with_data(&device, &PIXELS, StorageMode::Shared).unwrap();
        let dst = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        {
            let blit = begin(&command_buffer).unwrap();
            blit.copy_buffer_to_buffer(&src, 0, &dst, 0, 64).unwrap();
        }
        assert!(commit_ok(command_buffer), "Metal reported a blit error");
        let mut out = [0u32; 16];
        dst.read(0, &mut out).unwrap();
        assert_eq!(out, PIXELS);
    }
}
