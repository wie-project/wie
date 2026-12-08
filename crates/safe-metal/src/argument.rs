//! Resource residency: telling an encoder which GPU resources it will touch.
//!
//! Metal tracks hazards automatically for the resources an encoder binds, but
//! two cases fall outside that tracking: a resource reached only through an
//! argument buffer, and a resource sub-allocated from a heap created with
//! hazard tracking off. `useResource:usage:` and `useHeap:` are how the caller
//! declares them, and this module is the checked equivalent — the resource is
//! named together with the usage the shaders will make of it, and an encoder
//! that has already ended reports [`crate::Error::InvalidArgument`] instead of
//! messaging a dead encoder.
//!
//! Declaring the *narrowest* usage is not cosmetic: Metal decompresses a colour
//! attachment when a resource it covers is declared writable, so a read-only
//! declaration is what keeps a render target compressed. Declaring nothing is
//! the only choice that is wrong in all cases.
//!
//! # Left to the caller
//!
//! A declaration orders access, it does not make a write visible to a *later*
//! encoder or command buffer: that is a [`crate::sync::Fence`] between encoders
//! of one buffer, and a [`crate::sync::Event`] between command buffers.

use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLComputeCommandEncoder, MTLRenderCommandEncoder, MTLResource, MTLResourceUsage,
};

use crate::buffer::Buffer;
use crate::compute::ComputeEncoder;
use crate::error::Result;
use crate::heap::Heap;
use crate::render::{ALL_RENDER_STAGES, RenderEncoder};
use crate::texture::Texture;

/// What an encoder's shaders will do with a resource it declares.
///
/// The three variants are the usages a D3D11/D3D12 binding table distinguishes:
/// a shader-resource view reads, an unordered-access view writes, and a sampler
/// samples. A resource used for both reading and writing is declared
/// [`ResourceUsage::Write`]: Metal's write bit covers the ordering of the reads
/// too, while [`ResourceUsage::Read`] is the narrower claim that lets an
/// attachment stay compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResourceUsage {
    /// Read from a shader. Never a hazard against a previous write by itself.
    Read,
    /// Written from a shader, and read by it.
    Write,
    /// Read through a texture sampler.
    Sample,
}

impl ResourceUsage {
    /// The Metal usage bit this maps to.
    ///
    /// `Sample` maps to the read bit: Metal deprecated `MTLResourceUsageSample`
    /// and documents sampling as a read, so declaring the deprecated bit would
    /// buy nothing and warn at every call site.
    fn to_mtl(self) -> MTLResourceUsage {
        match self {
            Self::Read | Self::Sample => MTLResourceUsage::Read,
            Self::Write => MTLResourceUsage::Write,
        }
    }
}

/// A Metal protocol object as the `MTLResource` it really is.
///
/// `MTLBuffer`, `MTLTexture` and `MTLHeap`'s sub-allocations all conform to
/// `MTLResource`, but objc2 0.6 generates no `ImplementedBy` bridge from one
/// protocol object to its parent, so the upcast is a pointer reinterpretation.
#[expect(
    unsafe_code,
    reason = "objc2 0.6 offers no safe protocol-object upcast; the cast only retypes the same object pointer"
)]
// SAFETY: `ProtocolObject<P>` is `#[repr(C)] { inner: AnyObject, p: PhantomData<P> }`,
// so it is a thin pointer to the same Objective-C object whatever `P` is, and
// `dyn MTLBuffer` and `dyn MTLTexture` both refine `dyn MTLResource`. The
// returned reference borrows `object`, so the object outlives it.
fn as_resource<T: ?Sized>(object: &ProtocolObject<T>) -> &ProtocolObject<dyn MTLResource> {
    unsafe { &*std::ptr::from_ref(object).cast::<ProtocolObject<dyn MTLResource>>() }
}

impl RenderEncoder<'_> {
    /// Declare that the shaders of this pass will access `buffer` as `usage`.
    ///
    /// Call it before the draws that reach the buffer through an argument
    /// buffer, or that bind one sub-allocated from an untracked heap.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidArgument`] when the pass has already ended.
    pub fn use_resource(&mut self, buffer: &Buffer, usage: ResourceUsage) -> Result<()> {
        let encoder = self.raw_encoder()?;
        encoder.useResource_usage_stages(
            as_resource(buffer.raw()),
            usage.to_mtl(),
            ALL_RENDER_STAGES,
        );
        Ok(())
    }

    /// Declare that the shaders of this pass will access `texture` as `usage`.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidArgument`] when the pass has already ended.
    pub fn use_texture(&mut self, texture: &Texture, usage: ResourceUsage) -> Result<()> {
        let encoder = self.raw_encoder()?;
        encoder.useResource_usage_stages(
            as_resource(texture.raw()),
            usage.to_mtl(),
            ALL_RENDER_STAGES,
        );
        Ok(())
    }

    /// Declare that the shaders of this pass may reach any resource
    /// sub-allocated from `heap`.
    ///
    /// One call covers every allocation of the heap, which is cheaper than
    /// declaring each resource and is what a D3D12 descriptor heap maps to. It
    /// is also the blunter claim: Metal cannot narrow it to the attachments that
    /// are actually read.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidArgument`] when the pass has already ended.
    pub fn use_heap(&mut self, heap: &Heap) -> Result<()> {
        let encoder = self.raw_encoder()?;
        encoder.useHeap_stages(heap.raw(), ALL_RENDER_STAGES);
        Ok(())
    }
}

impl ComputeEncoder<'_> {
    /// Declare that the kernels of this pass will access `buffer` as `usage`.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidArgument`] when the pass has already ended.
    pub fn use_resource(&mut self, buffer: &Buffer, usage: ResourceUsage) -> Result<()> {
        let encoder = self.raw_encoder()?;
        encoder.useResource_usage(as_resource(buffer.raw()), usage.to_mtl());
        Ok(())
    }

    /// Declare that the kernels of this pass will access `texture` as `usage`.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidArgument`] when the pass has already ended.
    pub fn use_texture(&mut self, texture: &Texture, usage: ResourceUsage) -> Result<()> {
        let encoder = self.raw_encoder()?;
        encoder.useResource_usage(as_resource(texture.raw()), usage.to_mtl());
        Ok(())
    }

    /// Declare that the kernels of this pass may reach any resource
    /// sub-allocated from `heap`.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidArgument`] when the pass has already ended.
    pub fn use_heap(&mut self, heap: &Heap) -> Result<()> {
        let encoder = self.raw_encoder()?;
        encoder.useHeap(heap.raw());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Device;
    use crate::texture::{PixelFormat, TextureDescriptor, TextureUsage};

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    #[test]
    fn sampling_and_reading_are_the_same_metal_bit() {
        assert_eq!(
            ResourceUsage::Read.to_mtl(),
            ResourceUsage::Sample.to_mtl(),
            "a sample declaration must not ask for a different bit than a read"
        );
        assert_ne!(
            ResourceUsage::Read.to_mtl(),
            ResourceUsage::Write.to_mtl(),
            "write must be distinguishable from read"
        );
    }

    #[test]
    fn declaring_a_buffer_on_a_live_pass_is_accepted() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_usage(TextureUsage::RENDER_TARGET),
        )
        .expect("texture");
        let buffer = crate::buffer::Buffer::new(&device, 256, crate::buffer::StorageMode::Shared)
            .expect("buffer");
        let pass = {
            let mut descriptor = crate::render::RenderPassDescriptor::new();
            descriptor
                .push_color(crate::render::ColorAttachment::new(&texture))
                .expect("colour attachment");
            descriptor
        };
        let command_buffer = queue.command_buffer().expect("command buffer");
        let mut encoder = crate::render::begin(&command_buffer, &pass).expect("render encoder");
        encoder
            .use_resource(&buffer, ResourceUsage::Write)
            .expect("declare a buffer");
        encoder
            .use_texture(&texture, ResourceUsage::Read)
            .expect("declare a texture");
        encoder.end();
    }
}
