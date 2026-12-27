//! Compute pipelines and compute command encoding (`MTLComputePipelineState`,
//! `MTLComputeCommandEncoder`).

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLBarrierScope, MTLCommandBuffer, MTLCommandEncoder, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLDevice, MTLFunction, MTLFunctionType, MTLSize,
};

use crate::buffer::Buffer;
use crate::command::{CommandBuffer, EncoderGuard};
use crate::device::Device;
use crate::error::{Error, Result, check_range};
use crate::library::Function;
use crate::render::{aligned_copy, alignment_ok};
use crate::sampler::SamplerState;
use crate::sync::Fence;
use crate::texture::Texture;

/// Metal's documented limit for `setBytes:length:atIndex:`.
const INLINE_BYTES_LIMIT: usize = 4096;

/// Metal's sampler argument slots per compute stage.
const MAX_SAMPLER_SLOTS: u32 = 16;

/// Buffer arguments Metal guarantees a compute kernel.
const MAX_BUFFER_SLOTS: u32 = 31;

/// Bytes an indirect dispatch reads from its argument buffer: three `u32`
/// threadgroup counts, one `MTLDispatchThreadgroupsIndirectArguments`.
const INDIRECT_ARGS_LEN: u64 = 12;

/// Alignment Metal requires of an indirect dispatch's buffer offset.
const INDIRECT_ARGS_ALIGNMENT: u64 = 4;

/// A compiled compute pipeline state object (`MTLComputePipelineState`).
pub struct ComputePipeline {
    raw: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    max_threads_per_threadgroup: u32,
    thread_execution_width: u32,
}

#[expect(
    unsafe_code,
    reason = "MTLComputePipelineState is documented thread-safe by Apple"
)]
// SAFETY: Apple's Metal threading model guarantees pipeline state objects are
// immutable after creation and safe to share across threads.
unsafe impl Send for ComputePipeline {}

#[expect(
    unsafe_code,
    reason = "MTLComputePipelineState is documented thread-safe by Apple"
)]
// SAFETY: as above; every method takes `&self` and performs read-only queries.
unsafe impl Sync for ComputePipeline {}

impl ComputePipeline {
    /// Compile a compute pipeline from a kernel [`Function`].
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] when `function` is not a `kernel` function.
    /// - [`Error::Pipeline`] when Metal rejects the kernel.
    pub fn new(device: &Device, function: &Function) -> Result<Self> {
        if function.raw.functionType() != MTLFunctionType::Kernel {
            return Err(Error::InvalidArgument(
                "compute pipeline requires a kernel function",
            ));
        }
        let raw = device
            .raw()
            .newComputePipelineStateWithFunction_error(&function.raw)
            .map_err(|err| Error::Pipeline(err.localizedDescription().to_string()))?;
        let max_threads_per_threadgroup =
            u32::try_from(raw.maxTotalThreadsPerThreadgroup()).unwrap_or(u32::MAX);
        let thread_execution_width = u32::try_from(raw.threadExecutionWidth()).unwrap_or(u32::MAX);
        Ok(Self {
            raw,
            max_threads_per_threadgroup,
            thread_execution_width,
        })
    }

    /// Maximum total threads allowed in one threadgroup (`w * h * d`).
    #[must_use]
    pub const fn max_total_threads_per_threadgroup(&self) -> u32 {
        self.max_threads_per_threadgroup
    }

    /// SIMD/warp width the GPU executes this kernel at.
    #[must_use]
    pub const fn thread_execution_width(&self) -> u32 {
        self.thread_execution_width
    }

    /// Static threadgroup memory required by the kernel, in bytes.
    #[must_use]
    pub fn static_threadgroup_memory_length(&self) -> usize {
        self.raw.staticThreadgroupMemoryLength()
    }
}

/// Active compute command encoder (`MTLComputeCommandEncoder`).
///
/// Ends automatically on [`Drop`] if [`ComputeEncoder::end`] was not called.
pub struct ComputeEncoder<'a> {
    raw: Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>,
    _guard: EncoderGuard<'a>,
    max_threads_per_group: Option<u32>,
    ended: bool,
}

impl CommandBuffer {
    /// Begin a compute pass on this command buffer.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] if another encoder is already open.
    /// - [`Error::Creation`] if Metal could not create the encoder.
    pub fn compute_encoder(&self) -> Result<ComputeEncoder<'_>> {
        let guard = self.begin_encoder()?;
        let raw = guard
            .raw()
            .computeCommandEncoder()
            .ok_or(Error::Creation("compute command encoder"))?;
        Ok(ComputeEncoder {
            raw,
            _guard: guard,
            max_threads_per_group: None,
            ended: false,
        })
    }
}

impl ComputeEncoder<'_> {
    /// The underlying Metal object, or an error once the pass has ended.
    ///
    /// Sibling modules (`argument`, `query`) record on the same encoder through
    /// this, so that the ended check happens in one place.
    pub(crate) fn raw_encoder(&self) -> Result<&ProtocolObject<dyn MTLComputeCommandEncoder>> {
        if self.ended {
            return Err(Error::InvalidArgument("compute encoder already ended"));
        }
        Ok(&self.raw)
    }

    /// Bind `pipeline` for subsequent dispatches.
    pub fn set_pipeline(&mut self, pipeline: &ComputePipeline) {
        self.raw.setComputePipelineState(&pipeline.raw);
        self.max_threads_per_group = Some(pipeline.max_threads_per_threadgroup);
    }

    /// Bind `buffer` at `index` starting at `offset` bytes.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] when `offset >= buffer.len()`.
    pub fn set_buffer(&mut self, index: u32, buffer: &Buffer, offset: u64) -> Result<()> {
        if offset >= buffer.len() {
            return Err(Error::OutOfBounds {
                what: "compute buffer binding",
                start: offset,
                len: 1,
                limit: buffer.len(),
            });
        }
        let off = usize::try_from(offset)
            .map_err(|_| Error::InvalidArgument("buffer offset exceeds usize"))?;
        #[expect(
            unsafe_code,
            reason = "offset was bounds-checked against buffer.len() above"
        )]
        // SAFETY: `buffer` is a valid retained MTLBuffer and `offset < buffer.len()`.
        unsafe {
            self.raw
                .setBuffer_offset_atIndex(Some(buffer.raw()), off, index as usize);
        }
        Ok(())
    }

    /// Bind inline constant `data` (1 to 4096 bytes) at buffer slot `index`.
    ///
    /// Metal copies the bytes while encoding, so `data` may be a temporary.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `data` is empty or larger than Metal's
    /// 4096-byte limit, or when `index` is not below Metal's 31 buffer slots.
    #[expect(unsafe_code, reason = "setBytes:length:atIndex: takes a raw pointer")]
    pub fn set_bytes(&mut self, index: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() || data.len() > INLINE_BYTES_LIMIT {
            return Err(Error::InvalidArgument(
                "compute set_bytes requires 1..=4096 bytes",
            ));
        }
        if index >= MAX_BUFFER_SLOTS {
            return Err(Error::InvalidArgument("compute buffer argument index"));
        }
        let slot_index = usize::try_from(index)
            .map_err(|_| Error::InvalidArgument("compute buffer argument index"))?;
        // Metal wants a 4-byte-aligned pointer; `&[u8]` only promises 1.
        let aligned;
        let data = if alignment_ok(data.as_ptr()) {
            data
        } else {
            aligned = aligned_copy(data);
            bytemuck::cast_slice::<u32, u8>(&aligned)
                .get(..data.len())
                .ok_or(Error::InvalidArgument("inline argument data is too long"))?
        };
        let ptr = NonNull::new(data.as_ptr().cast_mut().cast::<c_void>())
            .ok_or(Error::InvalidArgument("null bytes pointer"))?;
        // SAFETY: `ptr` addresses `data.len()` initialized bytes in 1..=4096 that
        // live for the whole call, and Metal copies them before returning.
        unsafe {
            self.raw
                .setBytes_length_atIndex(ptr, data.len(), slot_index);
        }
        Ok(())
    }

    /// Bind `texture` at `index`.
    pub fn set_texture(&mut self, index: u32, texture: &Texture) {
        #[expect(
            unsafe_code,
            reason = "texture is a valid retained MTLTexture bound at a caller-chosen slot"
        )]
        // SAFETY: `texture.raw()` is a live MTLTexture retained for the borrow.
        unsafe {
            self.raw
                .setTexture_atIndex(Some(texture.raw()), index as usize);
        }
    }

    /// Bind `sampler` at `index`.
    ///
    /// A compute kernel that samples a texture needs its sampler state bound the
    /// same way a render stage does; without it Metal rejects the dispatch.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `index` is not below Metal's 16 sampler
    /// slots, or once the pass has ended.
    #[expect(unsafe_code, reason = "setSamplerState:atIndex: takes a slot index")]
    pub fn set_sampler(&mut self, index: u32, sampler: &SamplerState) -> Result<()> {
        let encoder = self.raw_encoder()?;
        if index >= MAX_SAMPLER_SLOTS {
            return Err(Error::InvalidArgument("sampler argument index"));
        }
        let slot_index = index as usize;
        // SAFETY: `slot_index` is below Metal's 16 sampler slots, and sampler
        // state objects are immutable once created.
        unsafe {
            encoder.setSamplerState_atIndex(Some(sampler.raw()), slot_index);
        }
        Ok(())
    }

    /// Reserve `length` bytes of threadgroup memory at `index` (rounded up to 16-byte alignment).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `length == 0` or not 16-byte aligned.
    pub fn set_threadgroup_memory_length(&mut self, index: u32, length: usize) -> Result<()> {
        if length == 0 || !length.is_multiple_of(16) {
            return Err(Error::InvalidArgument(
                "threadgroup memory length must be a non-zero multiple of 16",
            ));
        }
        #[expect(
            unsafe_code,
            reason = "length validated as non-zero multiple of 16 above"
        )]
        // SAFETY: `length` satisfies Metal's 16-byte alignment requirement.
        unsafe {
            self.raw
                .setThreadgroupMemoryLength_atIndex(length, index as usize);
        }
        Ok(())
    }

    /// Dispatch a non-uniform grid of `threads` with `threads_per_group`.
    ///
    /// # Errors
    ///
    /// - [`Error::MissingBinding`] if no compute pipeline is bound.
    /// - [`Error::InvalidArgument`] if any dimension is zero or the threadgroup
    ///   volume exceeds `pipeline.max_total_threads_per_threadgroup()`.
    pub fn dispatch_threads(
        &mut self,
        threads: (u32, u32, u32),
        threads_per_group: (u32, u32, u32),
    ) -> Result<()> {
        self.validate_dispatch(threads, threads_per_group)?;
        self.raw.dispatchThreads_threadsPerThreadgroup(
            to_mtl_size(threads),
            to_mtl_size(threads_per_group),
        );
        Ok(())
    }

    /// Dispatch `threadgroups` of size `threads_per_group`.
    ///
    /// # Errors
    ///
    /// Same validation rules as [`Self::dispatch_threads`].
    pub fn dispatch_threadgroups(
        &mut self,
        threadgroups: (u32, u32, u32),
        threads_per_group: (u32, u32, u32),
    ) -> Result<()> {
        self.validate_dispatch(threadgroups, threads_per_group)?;
        self.raw.dispatchThreadgroups_threadsPerThreadgroup(
            to_mtl_size(threadgroups),
            to_mtl_size(threads_per_group),
        );
        Ok(())
    }

    /// Dispatch the threadgroups written into `indirect_buffer` at `offset`,
    /// with `threads_per_threadgroup` in each.
    ///
    /// The buffer holds a `MTLDispatchThreadgroupsIndirectArguments`: three
    /// `u32` threadgroup counts, 12 bytes. Metal does not bounds-check the
    /// offset, so the whole struct is checked here.
    ///
    /// # Errors
    ///
    /// - [`Error::MissingBinding`] if no compute pipeline is bound.
    /// - [`Error::OutOfBounds`] when `offset..offset + 12` leaves the buffer.
    /// - [`Error::InvalidArgument`] when `offset` is not 4-byte aligned, a
    ///   threadgroup dimension is zero, or the threadgroup volume exceeds
    ///   `pipeline.max_total_threads_per_threadgroup()`.
    #[expect(
        unsafe_code,
        reason = "dispatchThreadgroupsWithIndirectBuffer:...: is unsafe in objc2-metal; the offset and the threadgroup are checked above"
    )]
    pub fn dispatch_threadgroups_indirect(
        &mut self,
        indirect_buffer: &Buffer,
        indirect_buffer_offset: u64,
        threads_per_threadgroup: (u32, u32, u32),
    ) -> Result<()> {
        let max_threads = self.bound_max_threads()?;
        validate_threadgroup(threads_per_threadgroup, max_threads)?;
        if !indirect_buffer_offset.is_multiple_of(INDIRECT_ARGS_ALIGNMENT) {
            return Err(Error::InvalidArgument(
                "indirect dispatch offset must be 4-byte aligned",
            ));
        }
        check_range(
            "indirect dispatch arguments",
            indirect_buffer_offset,
            INDIRECT_ARGS_LEN,
            indirect_buffer.len(),
        )?;
        let offset = usize::try_from(indirect_buffer_offset)
            .map_err(|_| Error::InvalidArgument("indirect dispatch offset exceeds usize"))?;
        // SAFETY: `offset..offset + 12` holds a whole
        // MTLDispatchThreadgroupsIndirectArguments inside `indirect_buffer`,
        // `offset` is 4-byte aligned, and the threadgroup is within the limit of
        // the pipeline bound above. The command buffer retains the buffer.
        unsafe {
            self.raw
                .dispatchThreadgroupsWithIndirectBuffer_indirectBufferOffset_threadsPerThreadgroup(
                    indirect_buffer.raw(),
                    offset,
                    to_mtl_size(threads_per_threadgroup),
                );
        }
        Ok(())
    }

    /// Insert a compute memory barrier covering buffer writes.
    pub fn memory_barrier_buffers(&mut self) {
        self.raw.memoryBarrierWithScope(MTLBarrierScope::Buffers);
    }

    /// Publish everything this pass has encoded so far to any encoder that
    /// waits on `fence`.
    ///
    /// This is the barrier half of a D3D12 resource barrier for a compute
    /// queue: a dispatch recorded before the update is ordered before whatever
    /// an encoder that waits on the same fence records after it.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pass has already ended.
    pub fn update_fence(&mut self, fence: &Fence) -> Result<()> {
        self.raw_encoder()?.updateFence(fence.raw());
        Ok(())
    }

    /// Hold everything this pass encodes from here until `fence` is updated.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pass has already ended.
    pub fn wait_for_fence(&mut self, fence: &Fence) -> Result<()> {
        self.raw_encoder()?.waitForFence(fence.raw());
        Ok(())
    }

    /// Explicitly finish encoding this compute pass.
    pub fn end(mut self) {
        if !self.ended {
            self.raw.endEncoding();
            self.ended = true;
        }
    }

    /// The bound pipeline's threadgroup limit.
    ///
    /// # Errors
    ///
    /// [`Error::MissingBinding`] when no pipeline is bound, which is the point
    /// Metal refuses a dispatch.
    fn bound_max_threads(&self) -> Result<u32> {
        self.max_threads_per_group
            .ok_or(Error::MissingBinding("compute pipeline"))
    }

    fn validate_dispatch(&self, grid: (u32, u32, u32), group: (u32, u32, u32)) -> Result<()> {
        let max_threads = self.bound_max_threads()?;
        if grid.0 == 0 || grid.1 == 0 || grid.2 == 0 {
            return Err(Error::InvalidArgument(
                "dispatch grid dimensions must be non-zero",
            ));
        }
        validate_threadgroup(group, max_threads)
    }
}

/// Check one threadgroup against the bound pipeline's limit.
fn validate_threadgroup(group: (u32, u32, u32), max_threads: u32) -> Result<()> {
    if group.0 == 0 || group.1 == 0 || group.2 == 0 {
        return Err(Error::InvalidArgument(
            "threads_per_group dimensions must be non-zero",
        ));
    }
    let vol = u64::from(group.0)
        .saturating_mul(u64::from(group.1))
        .saturating_mul(u64::from(group.2));
    if vol > u64::from(max_threads) {
        return Err(Error::InvalidArgument(
            "threads_per_group exceeds pipeline max_total_threads_per_threadgroup",
        ));
    }
    Ok(())
}

impl Drop for ComputeEncoder<'_> {
    fn drop(&mut self) {
        if !self.ended {
            self.raw.endEncoding();
            self.ended = true;
        }
    }
}

const fn to_mtl_size(dims: (u32, u32, u32)) -> MTLSize {
    MTLSize {
        width: dims.0 as usize,
        height: dims.1 as usize,
        depth: dims.2 as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::StorageMode;
    use crate::library::{CompileOptions, Library};

    #[test]
    fn compute_kernel_adds_one_on_gpu() {
        let Ok(device) = Device::system_default() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let msl = r#"
            #include <metal_stdlib>
            using namespace metal;
            kernel void add_one(device uint* data [[buffer(0)]], uint id [[thread_position_in_grid]]) {
                data[id] = data[id] + 1;
            }
        "#;
        let lib = Library::from_source(&device, msl, &CompileOptions::default()).expect("compile");
        let func = lib.function("add_one").expect("function");
        let pipe = ComputePipeline::new(&device, &func).expect("pipeline");

        let input: [u32; 16] = core::array::from_fn(|i| i as u32);
        let buf = Buffer::new(&device, (input.len() * 4) as u64, StorageMode::Shared).expect("buf");
        buf.write(0, &input).expect("write");

        let cmd = queue.command_buffer().expect("cmd");
        let mut enc = cmd.compute_encoder().expect("enc");
        enc.set_pipeline(&pipe);
        enc.set_buffer(0, &buf, 0).expect("set_buffer");
        enc.dispatch_threads((16, 1, 1), (16, 1, 1))
            .expect("dispatch");
        enc.end();
        let committed = cmd.commit();
        committed.wait_until_completed();
        assert!(committed.error().is_none());

        let mut out_bytes = [0u8; 64];
        buf.read(0, &mut out_bytes).expect("read");
        let out: &[u32] = bytemuck::cast_slice(&out_bytes);
        for (i, &val) in out.iter().enumerate() {
            assert_eq!(val, (i as u32) + 1);
        }
    }

    /// A compute pipeline for `entry` in `source`.
    fn pipeline(device: &Device, source: &str, entry: &str) -> Option<ComputePipeline> {
        let library = Library::from_source(device, source, &CompileOptions::default()).ok()?;
        let function = library.function(entry).ok()?;
        ComputePipeline::new(device, &function).ok()
    }

    const COPY_CONSTANT: &str = r#"
        #include <metal_stdlib>
        using namespace metal;
        kernel void copy_constant(
            constant uint& value [[buffer(0)]],
            device uint* out [[buffer(1)]],
            uint id [[thread_position_in_grid]]
        ) {
            out[id] = value;
        }
    "#;

    /// A `[u8; 4]` that starts one byte into a `u32`-aligned struct, so its
    /// address cannot satisfy Metal's four-byte alignment.
    #[repr(C)]
    struct Offset {
        _pad: u8,
        bytes: [u8; 4],
    }

    #[test]
    fn set_bytes_binds_a_constant_the_kernel_reads() {
        let Ok(device) = Device::system_default() else {
            return;
        };
        let Some(pipe) = pipeline(&device, COPY_CONSTANT, "copy_constant") else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let out = Buffer::new(&device, 4, StorageMode::Shared).expect("output buffer");

        let offset = Offset {
            _pad: 0,
            bytes: [0x11, 0x22, 0x33, 0x44],
        };
        let cmd = queue.command_buffer().expect("command buffer");
        let mut enc = cmd.compute_encoder().expect("compute encoder");
        enc.set_pipeline(&pipe);
        // A one-byte-offset payload is what makes Metal's four-byte alignment
        // requirement something this crate has to fix up rather than pass on.
        enc.set_bytes(0, &offset.bytes).expect("set_bytes");
        enc.set_buffer(1, &out, 0).expect("set_buffer");
        enc.dispatch_threads((1, 1, 1), (1, 1, 1))
            .expect("dispatch");
        assert!(matches!(
            enc.set_bytes(MAX_BUFFER_SLOTS, &offset.bytes),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            enc.set_bytes(0, &[]),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            enc.set_bytes(0, &[0u8; INLINE_BYTES_LIMIT + 1]),
            Err(Error::InvalidArgument(_))
        ));
        enc.end();
        let committed = cmd.commit();
        committed.wait_until_completed();
        assert!(
            committed.error().is_none(),
            "the command buffer failed: {:?}",
            committed.error()
        );

        let mut back = [0u8; 4];
        out.read_bytes(0, &mut back).expect("read the constant");
        assert_eq!(
            u32::from_le_bytes(back),
            u32::from_le_bytes(offset.bytes),
            "the constant the kernel read is not the bytes that were bound"
        );
    }

    #[test]
    fn indirect_dispatch_reads_its_threadgroups_from_a_buffer() {
        let Ok(device) = Device::system_default() else {
            return;
        };
        let Some(pipe) = pipeline(
            &device,
            r#"
                #include <metal_stdlib>
                using namespace metal;
                kernel void mark(device uint* data [[buffer(0)]],
                                 uint id [[thread_position_in_grid]]) {
                    data[id] = 7;
                }
            "#,
            "mark",
        ) else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let data = Buffer::new(&device, 64, StorageMode::Shared).expect("data buffer");
        data.write(0, &[0u32; 16]).expect("clear");
        // four threadgroups of four threads covers sixteen elements.
        let args = Buffer::with_data(&device, &[4u32, 1, 1], StorageMode::Shared)
            .expect("indirect arguments");

        let cmd = queue.command_buffer().expect("command buffer");
        let mut enc = cmd.compute_encoder().expect("compute encoder");
        enc.set_pipeline(&pipe);
        enc.set_buffer(0, &data, 0).expect("set_buffer");
        assert!(matches!(
            enc.dispatch_threadgroups_indirect(&args, 4, (4, 1, 1)),
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            enc.dispatch_threadgroups_indirect(&args, 2, (4, 1, 1)),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            enc.dispatch_threadgroups_indirect(&args, 0, (0, 1, 1)),
            Err(Error::InvalidArgument(_))
        ));
        enc.dispatch_threadgroups_indirect(&args, 0, (4, 1, 1))
            .expect("indirect dispatch");
        enc.end();
        let committed = cmd.commit();
        committed.wait_until_completed();
        assert!(
            committed.error().is_none(),
            "the command buffer failed: {:?}",
            committed.error()
        );

        let mut back = [0u32; 16];
        data.read(0, &mut back).expect("read the results");
        assert_eq!(back, [7u32; 16], "the indirect threadgroups never ran");
    }
}
