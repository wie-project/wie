//! Hardware ray tracing acceleration structures (`MTLAccelerationStructure`,
//! `MTLAccelerationStructureCommandEncoder`).

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSArray;
use objc2_metal::{
    MTLAccelerationStructure, MTLAccelerationStructureCommandEncoder,
    MTLAccelerationStructureTriangleGeometryDescriptor, MTLCommandBuffer, MTLCommandEncoder,
    MTLDevice, MTLPrimitiveAccelerationStructureDescriptor,
};

use crate::buffer::Buffer;
use crate::command::{CommandBuffer, EncoderGuard};
use crate::device::Device;
use crate::error::{Error, Result};

/// Memory sizes Metal requires to allocate, build, and refit an acceleration structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccelerationStructureSizes {
    /// Size of the acceleration structure itself, in bytes.
    pub acceleration_structure_size: u64,
    /// Scratch buffer size needed to build the structure, in bytes.
    pub build_scratch_buffer_size: u64,
    /// Scratch buffer size needed to refit the structure, in bytes.
    pub refit_scratch_buffer_size: u64,
}

/// Triangle mesh geometry descriptor for a bottom-level acceleration structure (BLAS).
pub struct TriangleGeometry<'a> {
    /// Vertex buffer containing `float3` positions.
    pub vertex_buffer: &'a Buffer,
    /// Byte offset into `vertex_buffer`.
    pub vertex_offset: u64,
    /// Byte stride between consecutive vertices (must be >= 12).
    pub vertex_stride: u64,
    /// Number of triangles (must be > 0; reads `triangle_count * 3` vertices).
    pub triangle_count: u32,
}

/// A GPU ray-tracing acceleration structure (`MTLAccelerationStructure`).
pub struct AccelerationStructure {
    raw: Retained<ProtocolObject<dyn MTLAccelerationStructure>>,
    size: u64,
}

#[expect(
    unsafe_code,
    reason = "MTLAccelerationStructure is documented thread-safe by Apple"
)]
// SAFETY: `MTLAccelerationStructure` is a Metal resource safe to share across threads.
unsafe impl Send for AccelerationStructure {}

#[expect(
    unsafe_code,
    reason = "MTLAccelerationStructure is documented thread-safe by Apple"
)]
// SAFETY: as above.
unsafe impl Sync for AccelerationStructure {}

fn build_triangle_descriptor(
    geom: &TriangleGeometry<'_>,
) -> Result<Retained<MTLPrimitiveAccelerationStructureDescriptor>> {
    if geom.triangle_count == 0 {
        return Err(Error::InvalidArgument("triangle_count must be non-zero"));
    }
    if geom.vertex_stride < 12 {
        return Err(Error::InvalidArgument(
            "vertex_stride must be at least 12 bytes (float3)",
        ));
    }
    let vertex_count = u64::from(geom.triangle_count).saturating_mul(3);
    let required = geom
        .vertex_offset
        .checked_add(vertex_count.saturating_mul(geom.vertex_stride))
        .ok_or(Error::OutOfBounds {
            what: "triangle geometry vertex buffer",
            start: geom.vertex_offset,
            len: u64::MAX,
            limit: geom.vertex_buffer.len(),
        })?;
    if required > geom.vertex_buffer.len() {
        return Err(Error::OutOfBounds {
            what: "triangle geometry vertex buffer",
            start: geom.vertex_offset,
            len: vertex_count.saturating_mul(geom.vertex_stride),
            limit: geom.vertex_buffer.len(),
        });
    }

    let tri = MTLAccelerationStructureTriangleGeometryDescriptor::descriptor();
    let voff = usize::try_from(geom.vertex_offset)
        .map_err(|_| Error::InvalidArgument("vertex_offset exceeds usize"))?;
    let vstride = usize::try_from(geom.vertex_stride)
        .map_err(|_| Error::InvalidArgument("vertex_stride exceeds usize"))?;
    tri.setVertexBuffer(Some(geom.vertex_buffer.raw()));
    #[expect(
        unsafe_code,
        reason = "vertex_offset, vertex_stride, and triangle_count were bounds-checked against vertex_buffer.len() above"
    )]
    // SAFETY: `vertex_offset + triangle_count * 3 * vertex_stride <= vertex_buffer.len()`
    // and `vertex_stride >= 12` are verified above.
    unsafe {
        tri.setVertexBufferOffset(voff);
        tri.setVertexStride(vstride);
        tri.setTriangleCount(geom.triangle_count as usize);
    }

    let prim = MTLPrimitiveAccelerationStructureDescriptor::descriptor();
    let arr = NSArray::from_slice(&[tri.as_ref()]);
    prim.setGeometryDescriptors(Some(&arr));
    Ok(prim)
}

impl AccelerationStructure {
    /// Query the buffer sizes needed to build a BLAS from `geom`.
    ///
    /// # Errors
    ///
    /// - [`Error::Unsupported`] if `device` does not support ray tracing.
    /// - [`Error::InvalidArgument`] / [`Error::OutOfBounds`] for invalid geometry.
    pub fn sizes_for_triangles(
        device: &Device,
        geom: &TriangleGeometry<'_>,
    ) -> Result<AccelerationStructureSizes> {
        if !device.supports_raytracing() {
            return Err(Error::Unsupported("ray tracing"));
        }
        let desc = build_triangle_descriptor(geom)?;
        let sz = device.raw().accelerationStructureSizesWithDescriptor(&desc);
        Ok(AccelerationStructureSizes {
            acceleration_structure_size: u64::try_from(sz.accelerationStructureSize)
                .unwrap_or(u64::MAX),
            build_scratch_buffer_size: u64::try_from(sz.buildScratchBufferSize).unwrap_or(u64::MAX),
            refit_scratch_buffer_size: u64::try_from(sz.refitScratchBufferSize).unwrap_or(u64::MAX),
        })
    }

    /// Allocate an acceleration structure of `size` bytes on `device`.
    ///
    /// # Errors
    ///
    /// - [`Error::Unsupported`] if `device` does not support ray tracing.
    /// - [`Error::InvalidArgument`] if `size == 0`.
    /// - [`Error::Creation`] if Metal refuses the allocation.
    pub fn new_with_size(device: &Device, size: u64) -> Result<Self> {
        if !device.supports_raytracing() {
            return Err(Error::Unsupported("ray tracing"));
        }
        if size == 0 {
            return Err(Error::InvalidArgument(
                "acceleration structure size must be non-zero",
            ));
        }
        let size_usize = usize::try_from(size)
            .map_err(|_| Error::InvalidArgument("acceleration structure size exceeds usize"))?;
        let raw = device
            .raw()
            .newAccelerationStructureWithSize(size_usize)
            .ok_or(Error::Creation("acceleration structure"))?;
        Ok(Self { raw, size })
    }

    /// Allocated size in bytes.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }
}

/// Active acceleration structure command encoder (`MTLAccelerationStructureCommandEncoder`).
pub struct AccelerationStructureEncoder<'a> {
    raw: Retained<ProtocolObject<dyn MTLAccelerationStructureCommandEncoder>>,
    _guard: EncoderGuard<'a>,
    ended: bool,
}

impl CommandBuffer {
    /// Begin an acceleration-structure build/refit pass on this command buffer.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] if another encoder is already open.
    /// - [`Error::Creation`] if Metal could not create the encoder.
    pub fn acceleration_structure_encoder(&self) -> Result<AccelerationStructureEncoder<'_>> {
        let guard = self.begin_encoder()?;
        let raw = guard
            .raw()
            .accelerationStructureCommandEncoder()
            .ok_or(Error::Creation("acceleration structure command encoder"))?;
        Ok(AccelerationStructureEncoder {
            raw,
            _guard: guard,
            ended: false,
        })
    }
}

impl AccelerationStructureEncoder<'_> {
    /// Build a triangle BLAS into `target` using `scratch` at `scratch_offset`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] / [`Error::OutOfBounds`] when geometry or
    /// scratch offset is invalid.
    pub fn build_triangles(
        &mut self,
        target: &AccelerationStructure,
        geom: &TriangleGeometry<'_>,
        scratch: &Buffer,
        scratch_offset: u64,
    ) -> Result<()> {
        if scratch_offset >= scratch.len() {
            return Err(Error::OutOfBounds {
                what: "acceleration structure scratch buffer",
                start: scratch_offset,
                len: 1,
                limit: scratch.len(),
            });
        }
        let desc = build_triangle_descriptor(geom)?;
        let off = usize::try_from(scratch_offset)
            .map_err(|_| Error::InvalidArgument("scratch_offset exceeds usize"))?;
        self.raw
            .buildAccelerationStructure_descriptor_scratchBuffer_scratchBufferOffset(
                &target.raw,
                &desc,
                scratch.raw(),
                off,
            );
        Ok(())
    }

    /// Explicitly finish encoding.
    pub fn end(mut self) {
        if !self.ended {
            self.raw.endEncoding();
            self.ended = true;
        }
    }
}

impl Drop for AccelerationStructureEncoder<'_> {
    fn drop(&mut self) {
        if !self.ended {
            self.raw.endEncoding();
            self.ended = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::StorageMode;

    #[test]
    fn blas_build_for_single_triangle() {
        let Ok(device) = Device::system_default() else {
            return;
        };
        if !device.supports_raytracing() {
            return;
        }
        let queue = device.new_command_queue().expect("queue");
        let verts: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let vbuf = Buffer::new(&device, 36, StorageMode::Shared).expect("vbuf");
        vbuf.write(0, &verts).expect("write");

        let geom = TriangleGeometry {
            vertex_buffer: &vbuf,
            vertex_offset: 0,
            vertex_stride: 12,
            triangle_count: 1,
        };
        let sizes = AccelerationStructure::sizes_for_triangles(&device, &geom).expect("sizes");
        assert!(sizes.acceleration_structure_size > 0);
        let blas = AccelerationStructure::new_with_size(&device, sizes.acceleration_structure_size)
            .expect("blas");
        let scratch = Buffer::new(
            &device,
            sizes.build_scratch_buffer_size.max(256),
            StorageMode::Private,
        )
        .expect("scratch");

        let cmd = queue.command_buffer().expect("cmd");
        let mut enc = cmd.acceleration_structure_encoder().expect("enc");
        enc.build_triangles(&blas, &geom, &scratch, 0)
            .expect("build");
        enc.end();
        let committed = cmd.commit();
        committed.wait_until_completed();
        assert!(committed.error().is_none());
    }
}
