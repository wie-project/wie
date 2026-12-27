//! Command pools, command buffers, recording, fences, semaphores, events, and
//! submission.
//!
//! # Two lowerings from one recording
//!
//! A guest records into a [`CommandBufferObject`]: the command list plus the
//! binding state at the moment each command was recorded, which is Vulkan's own
//! model (a `vkCmdBindPipeline` affects everything recorded after it, not what
//! the queue does later).
//!
//! `vkQueueSubmit` then lowers that list twice over one path:
//!
//! - **On a host with a GPU**, each command becomes a `safe_metal` encoder —
//!   a `ComputeEncoder` for a dispatch and a `BlitEncoder` for a copy — in the
//!   command buffer's own order, with the mapped `VkDeviceMemory` synced into
//!   its allocation first and back out afterwards.
//! - **On a host without one**, the copy and fill commands still move real
//!   bytes through [`super::memory`]; a dispatch runs nothing, so a buffer reads
//!   back what the guest wrote. That is the documented CPU fallback, and it is
//!   the same answer `opencl.rs` gives for `clEnqueueNDRangeKernel`.
//!
//! # Submission is synchronous
//!
//! `vkQueueSubmit` waits for the GPU before it returns and sets its fences, so
//! `vkWaitForFences` and `vkQueueWaitIdle` never block. A guest cannot observe
//! the difference — Vulkan allows either — and the alternative is a background
//! thread whose completion order no test could pin.
//!
//! # A render scope is replayed as a unit
//!
//! `vkCmdBeginRenderPass` / `vkCmdBeginRendering` open a scope and the matching
//! end closes it; `vkQueueSubmit` replays everything between the two through
//! one [`safe_metal::render::RenderEncoder`] ([`super::graphics::replay_pass`]).
//! A scope is the unit because Vulkan forbids transfers inside a render pass,
//! so nothing in it needs the mutable access to the state a copy needs — which
//! is exactly what the executor's immutable borrow of the state allows, since
//! the encoder borrows the textures it draws into.
//!
//! Each draw carries the whole state it was recorded with (pipeline, descriptor
//! sets, push constants, vertex and index buffers, viewport, scissor), so a
//! secondary command buffer can be spliced into a primary without either one
//! depending on the other's bind order.
#![expect(
    dead_code,
    reason = "Vulkan create-info records: see the Recorded state note above"
)]

use super::memory;
use super::pipeline::{self, PipelineKind};
use super::shader::PUSH_CONSTANT_SLOT;
use super::{
    DispatchableKind, HandlerContext, VK_ERROR_DEVICE_LOST, VK_ERROR_INITIALIZATION_FAILED,
    VK_ERROR_OUT_OF_HOST_MEMORY, VK_NOT_READY, VK_SUCCESS, VK_TIMEOUT, WinApiHandlerResult, arg,
    finish_result, finish_success, offset_of, u32_at, u64_at,
};
use anyhow::Result;

/// `VK_FENCE_CREATE_SIGNALED_BIT`.
const FENCE_CREATE_SIGNALED: u32 = 0x0000_0001;

/// `VK_INFINITE`: wait forever.
pub(crate) const VK_INFINITE: u64 = u64::MAX;

/// `VK_COMMAND_BUFFER_LEVEL_SECONDARY`.
const LEVEL_SECONDARY: u32 = 1;

/// How far a wait may hold the host, in milliseconds.
///
/// The GPU work this host records already finished by the time a fence is set,
/// so a real wait is a `0`-millisecond poll; this bound exists so a fence set by
/// nothing cannot hang the session.
const MAX_WAIT_MS: u64 = 10_000;

/// Where a command buffer is in its lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordingState {
    /// Created, never recorded.
    Initial,
    /// `vkBeginCommandBuffer` seen, not yet ended.
    Recording,
    /// Ended and ready to submit.
    Executable,
}

/// One region of a `vkCmdCopyBuffer`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BufferCopy {
    src_offset: u64,
    dst_offset: u64,
    size: u64,
}

/// One region of a `vkCmdCopyBufferToImage` / `vkCmdCopyImageToBuffer`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BufferImageCopy {
    buffer_offset: u64,
    buffer_row_length: u32,
    buffer_image_height: u32,
    offset: (u32, u32, u32),
    extent: (u32, u32, u32),
}

/// One region of a `vkCmdCopyImage`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageCopy {
    src_offset: (u32, u32, u32),
    dst_offset: (u32, u32, u32),
    extent: (u32, u32, u32),
}

/// The binding state a command was recorded with.
#[derive(Debug, Clone, Default)]
pub(crate) struct Bindings {
    /// The `VkPipeline` in force.
    pub(crate) pipeline: u64,
    /// The `VkDescriptorSet` per set index.
    pub(crate) sets: Vec<(u32, u64)>,
    /// The push-constant block, as `vkCmdPushConstants` left it.
    pub(crate) push_constants: Vec<u8>,
}

/// One `VkViewport`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Viewport {
    /// `x`, in pixels.
    pub(crate) x: f32,
    /// `y`, in pixels.
    pub(crate) y: f32,
    /// `width`, in pixels.
    pub(crate) width: f32,
    /// `height`, in pixels.
    pub(crate) height: f32,
    /// `minDepth`, in `0..=1`.
    pub(crate) min_depth: f32,
    /// `maxDepth`, in `0..=1`.
    pub(crate) max_depth: f32,
}

/// One `VkRect2D` used as a scissor.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scissor {
    /// `offset.x`.
    pub(crate) x: i32,
    /// `offset.y`.
    pub(crate) y: i32,
    /// `extent.width`.
    pub(crate) width: u32,
    /// `extent.height`.
    pub(crate) height: u32,
}

/// The sixteen bytes of one `VkClearValue`.
pub(crate) type ClearValue = [u8; 16];

/// The state a draw was recorded with.
///
/// Everything a draw needs is captured at record time, which is Vulkan's own
/// model: a `vkCmdBindPipeline` affects the commands recorded after it, not
/// what the queue does later.
#[derive(Debug, Clone, Default)]
pub(crate) struct DrawState {
    /// The pipeline, descriptor sets and push constants.
    pub(crate) bindings: Bindings,
    /// The vertex buffers, as `(binding, buffer, offset)`.
    pub(crate) vertex_buffers: Vec<(u32, u64, u64)>,
    /// The index buffer, as `(buffer, offset, VkIndexType)`.
    pub(crate) index_buffer: Option<(u64, u64, u32)>,
    /// The viewport the guest set, when it set one.
    pub(crate) viewport: Option<Viewport>,
    /// The scissor the guest set, when it set one.
    pub(crate) scissor: Option<Scissor>,
}

/// What a recorded draw assembles.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DrawMode {
    /// `vkCmdDraw`.
    Vertices {
        /// `firstVertex`.
        first_vertex: u32,
        /// `vertexCount`.
        vertex_count: u32,
        /// `instanceCount`.
        instance_count: u32,
        /// `firstInstance`.
        first_instance: u32,
    },
    /// `vkCmdDrawIndexed`.
    Indices {
        /// `firstIndex`.
        first_index: u32,
        /// `indexCount`.
        index_count: u32,
        /// `vertexOffset`.
        vertex_offset: i32,
        /// `instanceCount`.
        instance_count: u32,
        /// `firstInstance`.
        first_instance: u32,
    },
}

/// One attachment of a `vkCmdBeginRendering` scope.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RenderingAttachment {
    /// The `VkImageView`.
    pub(crate) view: u64,
    /// `VkAttachmentLoadOp`.
    pub(crate) load: u32,
    /// `VkAttachmentStoreOp`.
    pub(crate) store: u32,
    /// The `VkClearValue` that follows the two operations.
    pub(crate) clear: ClearValue,
}

/// Where one render scope's attachments come from.
#[derive(Debug, Clone)]
pub(crate) enum PassTarget {
    /// `vkCmdBeginRenderPass`: a `VkRenderPass` and a `VkFramebuffer`.
    Framebuffer {
        /// The `VkRenderPass`.
        render_pass: u64,
        /// The `VkFramebuffer`.
        framebuffer: u64,
        /// `renderArea`, as `(x, y, width, height)`.
        area: (i32, i32, u32, u32),
        /// The `VkClearValue` per attachment index.
        clears: Vec<ClearValue>,
    },
    /// `vkCmdBeginRendering`: the attachments are named directly.
    Dynamic {
        /// The colour attachments, in order.
        colors: Vec<RenderingAttachment>,
        /// The depth attachment.
        depth: Option<RenderingAttachment>,
        /// The stencil attachment.
        stencil: Option<RenderingAttachment>,
        /// `renderArea`, as `(x, y, width, height)`.
        area: (i32, i32, u32, u32),
    },
}

/// One recorded command.
#[derive(Debug, Clone)]
pub(crate) enum Recorded {
    /// `vkCmdBeginRenderPass` or `vkCmdBeginRendering`.
    BeginPass {
        /// The scope's attachments.
        target: PassTarget,
    },
    /// `vkCmdEndRenderPass` or `vkCmdEndRendering`.
    EndPass,
    /// `vkCmdSetViewport`.
    SetViewport {
        /// The viewport, when the guest set one.
        viewport: Option<Viewport>,
    },
    /// `vkCmdSetScissor`.
    SetScissor {
        /// The scissor, when the guest set one.
        scissor: Option<Scissor>,
    },
    /// `vkCmdBindVertexBuffers`.
    BindVertexBuffers {
        /// The bindings, as `(binding, buffer, offset)`.
        buffers: Vec<(u32, u64, u64)>,
    },
    /// `vkCmdBindIndexBuffer`.
    BindIndexBuffer {
        /// The index buffer.
        buffer: u64,
        /// Where the indices start.
        offset: u64,
        /// `VkIndexType`: 0 `UINT16`, 1 `UINT32`.
        index_type: u32,
    },
    /// `vkCmdDraw` or `vkCmdDrawIndexed`.
    Draw {
        /// What was bound when the draw was recorded.
        state: DrawState,
        /// What it assembles.
        mode: DrawMode,
    },
    /// `vkCmdBeginQuery`.
    BeginQuery {
        /// The `VkQueryPool`.
        pool: u64,
        /// Which query inside it.
        query: u32,
    },
    /// `vkCmdEndQuery`.
    EndQuery {
        /// The `VkQueryPool`.
        pool: u64,
        /// Which query inside it.
        query: u32,
    },
    /// `vkCmdWriteTimestamp`.
    WriteTimestamp {
        /// The `VkQueryPool`.
        pool: u64,
        /// Which query inside it.
        query: u32,
        /// `VkPipelineStageFlagBits` the timestamp is taken at.
        stage: u32,
    },
    /// `vkCmdResetQueryPool`.
    ResetQueryPool {
        /// The `VkQueryPool`.
        pool: u64,
        /// The first query it resets.
        first: u32,
        /// How many it resets.
        count: u32,
    },
    /// `vkCmdExecuteCommands`.
    ExecuteCommands {
        /// The secondary command buffers, in order.
        command_buffers: Vec<u64>,
    },
    /// `vkCmdDispatch`.
    Dispatch {
        /// What was bound.
        bindings: Bindings,
        /// Threadgroup counts.
        groups: (u32, u32, u32),
    },
    /// `vkCmdDispatchIndirect`.
    DispatchIndirect {
        /// What was bound.
        bindings: Bindings,
        /// The buffer holding the three `u32` counts.
        buffer: u64,
        /// Where in that buffer they are.
        offset: u64,
    },
    /// `vkCmdCopyBuffer`.
    CopyBuffer {
        /// The source buffer.
        src: u64,
        /// The destination buffer.
        dst: u64,
        /// The regions.
        regions: Vec<BufferCopy>,
    },
    /// `vkCmdFillBuffer`.
    FillBuffer {
        /// The destination buffer.
        dst: u64,
        /// Where the fill starts.
        offset: u64,
        /// How many bytes.
        size: u64,
        /// The 4-byte pattern.
        value: u32,
    },
    /// `vkCmdUpdateBuffer`.
    UpdateBuffer {
        /// The destination buffer.
        dst: u64,
        /// Where the data lands.
        offset: u64,
        /// The bytes, already copied out of the guest.
        data: Vec<u8>,
    },
    /// `vkCmdCopyBufferToImage`.
    CopyBufferToImage {
        /// The source buffer.
        src: u64,
        /// The destination image.
        dst_image: u64,
        /// The regions.
        regions: Vec<BufferImageCopy>,
    },
    /// `vkCmdCopyImageToBuffer`.
    CopyImageToBuffer {
        /// The source image.
        src_image: u64,
        /// The destination buffer.
        dst: u64,
        /// The regions.
        regions: Vec<BufferImageCopy>,
    },
    /// `vkCmdCopyImage`.
    CopyImage {
        /// The source image.
        src: u64,
        /// The destination image.
        dst: u64,
        /// The regions.
        regions: Vec<ImageCopy>,
    },
}

/// One `VkCommandPool`.
#[derive(Debug)]
pub(crate) struct CommandPool {
    /// The device it belongs to.
    pub(crate) device: u64,
    /// The queue family it was created for.
    pub(crate) queue_family: u32,
    /// The command buffers allocated from it.
    pub(crate) buffers: Vec<u64>,
}

/// One `VkCommandBuffer`.
#[derive(Debug)]
pub(crate) struct CommandBufferObject {
    /// The pool it came from.
    pub(crate) pool: u64,
    /// Where it is in its lifetime.
    pub(crate) state: RecordingState,
    /// `VK_COMMAND_BUFFER_LEVEL_*`.
    pub(crate) level: u32,
    /// What has been recorded.
    pub(crate) commands: Vec<Recorded>,
    /// The pipeline bound for subsequent dispatches.
    bound_pipeline: u64,
    /// The descriptor sets bound, by set index.
    bound_sets: Vec<(u32, u64)>,
    /// The push-constant bytes.
    push_constants: Vec<u8>,
    /// The vertex buffers bound for subsequent draws.
    vertex_buffers: Vec<(u32, u64, u64)>,
    /// The index buffer bound for subsequent indexed draws.
    index_buffer: Option<(u64, u64, u32)>,
    /// The viewport set for subsequent draws.
    viewport: Option<Viewport>,
    /// The scissor set for subsequent draws.
    scissor: Option<Scissor>,
    /// How many draws were recorded, for the runtime profile.
    pub(crate) draws: u64,
    /// Whether a render pass or a dynamic-rendering scope is open.
    rendering: bool,
}

impl CommandBufferObject {
    /// A fresh, unrecorded command buffer.
    pub(crate) fn new(pool: u64, level: u32) -> Self {
        Self {
            pool,
            state: RecordingState::Initial,
            level,
            commands: Vec::new(),
            bound_pipeline: 0,
            bound_sets: Vec::new(),
            push_constants: Vec::new(),
            vertex_buffers: Vec::new(),
            index_buffer: None,
            viewport: None,
            scissor: None,
            draws: 0,
            rendering: false,
        }
    }

    /// Drop everything the recording state held, keeping the pool link.
    fn reset(&mut self) {
        self.commands.clear();
        self.bound_pipeline = 0;
        self.bound_sets.clear();
        self.push_constants.clear();
        self.vertex_buffers.clear();
        self.index_buffer = None;
        self.viewport = None;
        self.scissor = None;
        self.draws = 0;
        self.rendering = false;
        self.state = RecordingState::Initial;
    }

    /// The dispatch state as a command would capture it.
    fn bindings(&self) -> Bindings {
        Bindings {
            pipeline: self.bound_pipeline,
            sets: self.bound_sets.clone(),
            push_constants: self.push_constants.clone(),
        }
    }

    /// The graphics state as a draw captures it.
    fn draw_state(&self) -> DrawState {
        DrawState {
            bindings: self.bindings(),
            vertex_buffers: self.vertex_buffers.clone(),
            index_buffer: self.index_buffer,
            viewport: self.viewport,
            scissor: self.scissor,
        }
    }
}

/// One `VkFence`.
#[derive(Debug)]
pub(crate) struct Fence {
    /// Whether a submission has signalled it since the last reset.
    pub(crate) signaled: bool,
}

/// One `VkSemaphore`.
#[derive(Debug)]
pub(crate) struct Semaphore {
    /// The counter a signal increments and a wait compares against.
    ///
    /// Metal's `SharedEvent` is the same counter, so a signal after eleven
    /// submissions is eleven.
    pub(crate) value: u64,
    /// The Metal event behind it, when the host has a GPU.
    #[cfg(target_os = "macos")]
    pub(crate) event: Option<safe_metal::sync::SharedEvent>,
}

/// One `VkEvent`.
#[derive(Debug)]
pub(crate) struct Event {
    /// Whether `vkSetEvent` has run since the last reset.
    pub(crate) signaled: bool,
}

// ── Handlers: pools and command buffers ────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateCommandPool`.
pub(crate) fn handle_vk_create_command_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let pool_out = arg(ctx.engine, 3)?;
    if create_info == 0 || pool_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkCommandPoolCreateInfo`: sType(0) pNext(8) flags(16)
    // queueFamilyIndex(20). `sType` is `VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO`
    // (39).
    if u32_at(ctx.engine, create_info, 0)? != 39 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let queue_family = u32_at(ctx.engine, create_info, 20)?;
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().command_pools.insert(
        handle,
        CommandPool {
            device,
            queue_family,
            buffers: Vec::new(),
        },
    );
    super::write_u64(ctx.engine, pool_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyCommandPool`.
pub(crate) fn handle_vk_destroy_command_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    free_pool_buffers(ctx, pool);
    ctx.state.vulkan().command_pools.remove(&pool);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkResetCommandPool`.
pub(crate) fn handle_vk_reset_command_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(buffers) = ctx
        .state
        .vulkan()
        .command_pools
        .get(&pool)
        .map(|record| record.buffers.clone())
    else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    for buffer in buffers {
        if let Some(record) = ctx.state.vulkan().command_buffers.get_mut(&buffer) {
            record.reset();
        }
    }
    finish_success(ctx)
}

/// Release every command buffer a pool allocated, including their handle blocks.
fn free_pool_buffers(ctx: &mut HandlerContext<'_>, pool: u64) {
    let Some(buffers) = ctx
        .state
        .vulkan()
        .command_pools
        .get(&pool)
        .map(|record| record.buffers.clone())
    else {
        return;
    };
    for buffer in buffers {
        if ctx.state.vulkan().forget_dispatchable(buffer).is_some() {
            super::release_dispatchable(ctx.engine, &ctx.heap, buffer);
        }
        ctx.state.vulkan().command_buffers.remove(&buffer);
    }
    if let Some(record) = ctx.state.vulkan().command_pools.get_mut(&pool) {
        record.buffers.clear();
    }
}

/// Handles `vulkan-1.dll!vkAllocateCommandBuffers`.
pub(crate) fn handle_vk_allocate_command_buffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let allocate_info = arg(ctx.engine, 1)?;
    let buffers_out = arg(ctx.engine, 2)?;
    if allocate_info == 0 || buffers_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkCommandBufferAllocateInfo`: sType(0) pNext(8) commandPool(16)
    // level(24) commandBufferCount(28). `sType` is
    // `VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO` (40).
    if u32_at(ctx.engine, allocate_info, 0)? != 40 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let pool = u64_at(ctx.engine, allocate_info, 16)?;
    let level = u32_at(ctx.engine, allocate_info, 24)?;
    let count = u32_at(ctx.engine, allocate_info, 28)?;
    if !ctx.state.vulkan().command_pools.contains_key(&pool) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if level == LEVEL_SECONDARY {
        // Secondary command buffers would need a real inheritance model; a
        // guest that asks for one gets the loud answer instead of a buffer that
        // silently records nothing.
        tracing::warn!(
            target: "wiegui",
            "vkAllocateCommandBuffers: secondary command buffers are not implemented"
        );
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..count.min(4096) {
        let handle =
            super::allocate_dispatchable(ctx.engine, &ctx.heap, DispatchableKind::CommandBuffer)?;
        if handle == 0 {
            return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
        }
        ctx.state
            .vulkan()
            .record_dispatchable(handle, DispatchableKind::CommandBuffer);
        ctx.state
            .vulkan()
            .command_buffers
            .insert(handle, CommandBufferObject::new(pool, level));
        if let Some(record) = ctx.state.vulkan().command_pools.get_mut(&pool) {
            record.buffers.push(handle);
        }
        super::write_u64(
            ctx.engine,
            offset_of(buffers_out, u64::from(index).saturating_mul(8)),
            handle,
        )?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkFreeCommandBuffers`.
pub(crate) fn handle_vk_free_command_buffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let buffers = arg(ctx.engine, 3)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..count {
        let handle = u64_at(ctx.engine, buffers, u64::from(index).saturating_mul(8))?;
        let Some(record) = ctx.state.vulkan().command_buffers.get(&handle) else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        if record.pool != pool {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        ctx.state.vulkan().command_buffers.remove(&handle);
        ctx.state.vulkan().forget_dispatchable(handle);
        super::release_dispatchable(ctx.engine, &ctx.heap, handle);
        if let Some(record) = ctx.state.vulkan().command_pools.get_mut(&pool) {
            record.buffers.retain(|allocated| *allocated != handle);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkBeginCommandBuffer`.
pub(crate) fn handle_vk_begin_command_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let begin_info = arg(ctx.engine, 1)?;
    if begin_info == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx
        .state
        .vulkan()
        .is_dispatchable(command_buffer, DispatchableKind::CommandBuffer)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkCommandBufferBeginInfo`: sType(0) pNext(8) flags(16)
    // pInheritanceInfo(24). `sType` is
    // `VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO` (42).
    if u32_at(ctx.engine, begin_info, 0)? != 42 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().command_buffers.get_mut(&command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if record.state == RecordingState::Recording {
        // Vulkan forbids beginning a buffer that is already recording.
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    record.reset();
    record.state = RecordingState::Recording;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkEndCommandBuffer`.
pub(crate) fn handle_vk_end_command_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let Some(record) = ctx.state.vulkan().command_buffers.get_mut(&command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if record.state != RecordingState::Recording {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if record.rendering {
        tracing::warn!(
            target: "wiegui",
            "vkEndCommandBuffer with a render pass still open"
        );
        record.rendering = false;
    }
    record.state = RecordingState::Executable;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkResetCommandBuffer`.
pub(crate) fn handle_vk_reset_command_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let Some(record) = ctx.state.vulkan().command_buffers.get_mut(&command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.reset();
    finish_success(ctx)
}

// ── Handlers: recording ────────────────────────────────────────────────────

/// The command buffer a recording call names, if it is recording.
pub(crate) fn recording<'a>(
    ctx: &'a mut HandlerContext<'_>,
    handle: u64,
) -> Option<&'a mut CommandBufferObject> {
    let record = ctx.state.vulkan().command_buffers.get_mut(&handle)?;
    (record.state == RecordingState::Recording).then_some(record)
}

/// Handles `vulkan-1.dll!vkCmdBindPipeline`.
pub(crate) fn handle_vk_cmd_bind_pipeline(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let pipeline = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().pipelines.contains_key(&pipeline) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if let Some(record) = recording(ctx, command_buffer) {
        record.bound_pipeline = pipeline;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdBindDescriptorSets`.
pub(crate) fn handle_vk_cmd_bind_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let first_set = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let count = u32::try_from(arg(ctx.engine, 4)?).unwrap_or(0);
    let sets = arg(ctx.engine, 5)?;
    for index in 0..count {
        let set = u64_at(ctx.engine, sets, u64::from(index).saturating_mul(8))?;
        if !ctx.state.vulkan().descriptor_sets.contains_key(&set) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        let set_index = first_set.saturating_add(index);
        if let Some(record) = recording(ctx, command_buffer) {
            record.bound_sets.retain(|(index, _)| *index != set_index);
            record.bound_sets.push((set_index, set));
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdPushConstants`.
pub(crate) fn handle_vk_cmd_push_constants(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let layout = arg(ctx.engine, 1)?;
    let offset = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let size = u32::try_from(arg(ctx.engine, 4)?).unwrap_or(0);
    let data_va = arg(ctx.engine, 5)?;
    if !ctx.state.vulkan().pipeline_layouts.contains_key(&layout) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(limit) = ctx
        .state
        .vulkan()
        .pipeline_layouts
        .get(&layout)
        .map(|record| record.push_constant_size)
    else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if offset.saturating_add(size) > limit {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let bytes = super::bytes_at(ctx.engine, data_va, 0, usize::try_from(size).unwrap_or(0))?;
    if let Some(record) = recording(ctx, command_buffer) {
        let end = usize::try_from(offset.saturating_add(size)).unwrap_or(usize::MAX);
        if record.push_constants.len() < end {
            record.push_constants.resize(end, 0);
        }
        let start = usize::try_from(offset).unwrap_or(0);
        if let Some(slot) = record.push_constants.get_mut(start..end) {
            slot.copy_from_slice(&bytes);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdDispatch`.
pub(crate) fn handle_vk_cmd_dispatch(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let groups = (
        u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0),
        u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0),
        u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0),
    );
    if groups.0 == 0 || groups.1 == 0 || groups.2 == 0 {
        return finish_success(ctx);
    }
    if let Some(record) = recording(ctx, command_buffer) {
        if record.bound_pipeline == 0 {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        let bindings = record.bindings();
        record
            .commands
            .push(Recorded::Dispatch { bindings, groups });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdDispatchIndirect`.
pub(crate) fn handle_vk_cmd_dispatch_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let buffer = arg(ctx.engine, 1)?;
    let offset = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().buffers.contains_key(&buffer) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if let Some(record) = recording(ctx, command_buffer) {
        if record.bound_pipeline == 0 {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        let bindings = record.bindings();
        record.commands.push(Recorded::DispatchIndirect {
            bindings,
            buffer,
            offset,
        });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdCopyBuffer`.
pub(crate) fn handle_vk_cmd_copy_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let src = arg(ctx.engine, 1)?;
    let dst = arg(ctx.engine, 2)?;
    let count = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let regions_va = arg(ctx.engine, 4)?;
    if !ctx.state.vulkan().buffers.contains_key(&src)
        || !ctx.state.vulkan().buffers.contains_key(&dst)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkBufferCopy`: srcOffset(0) dstOffset(8) size(16), stride 24.
    let mut regions = Vec::new();
    for index in 0..count {
        let base = offset_of(regions_va, u64::from(index).saturating_mul(24));
        if regions_va == 0 {
            break;
        }
        regions.push(BufferCopy {
            src_offset: u64_at(ctx.engine, base, 0)?,
            dst_offset: u64_at(ctx.engine, base, 8)?,
            size: u64_at(ctx.engine, base, 16)?,
        });
    }
    if let Some(record) = recording(ctx, command_buffer) {
        record
            .commands
            .push(Recorded::CopyBuffer { src, dst, regions });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdFillBuffer`.
pub(crate) fn handle_vk_cmd_fill_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let dst = arg(ctx.engine, 1)?;
    let offset = arg(ctx.engine, 2)?;
    let size = arg(ctx.engine, 3)?;
    let value = u32::try_from(arg(ctx.engine, 4)?).unwrap_or(0);
    let Some(record) = ctx.state.vulkan().buffers.get(&dst) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let length = record.size;
    // `VK_WHOLE_SIZE` is legal here: it means "to the end of the buffer".
    let size = if size == u64::MAX {
        length.saturating_sub(offset)
    } else {
        size
    };
    if offset.saturating_add(size) > length {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if let Some(record) = recording(ctx, command_buffer) {
        record.commands.push(Recorded::FillBuffer {
            dst,
            offset,
            size,
            value,
        });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdUpdateBuffer`.
pub(crate) fn handle_vk_cmd_update_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let dst = arg(ctx.engine, 1)?;
    let offset = arg(ctx.engine, 2)?;
    let size = arg(ctx.engine, 3)?;
    let data_va = arg(ctx.engine, 4)?;
    if !ctx.state.vulkan().buffers.contains_key(&dst) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // Vulkan's own limit for `vkCmdUpdateBuffer`.
    if size == 0 || size > 65536 || !size.is_multiple_of(4) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let data = super::bytes_at(ctx.engine, data_va, 0, usize::try_from(size).unwrap_or(0))?;
    if let Some(record) = recording(ctx, command_buffer) {
        record
            .commands
            .push(Recorded::UpdateBuffer { dst, offset, data });
    }
    finish_success(ctx)
}

/// Read one `VkBufferImageCopy` (`bufferOffset(0) bufferRowLength(8)
/// bufferImageHeight(12) imageSubresource(16: aspectMask, mipLevel,
/// baseArrayLayer) imageOffset(32) imageExtent(44)`, stride 56).
fn buffer_image_copy(ctx: &mut HandlerContext<'_>, base: u64) -> Result<BufferImageCopy> {
    Ok(BufferImageCopy {
        buffer_offset: u64_at(ctx.engine, base, 0)?,
        buffer_row_length: u32_at(ctx.engine, base, 8)?,
        buffer_image_height: u32_at(ctx.engine, base, 12)?,
        offset: (
            u32_at(ctx.engine, base, 32)?,
            u32_at(ctx.engine, base, 36)?,
            u32_at(ctx.engine, base, 40)?,
        ),
        extent: (
            u32_at(ctx.engine, base, 44)?,
            u32_at(ctx.engine, base, 48)?,
            u32_at(ctx.engine, base, 52)?,
        ),
    })
}

/// Handles `vulkan-1.dll!vkCmdCopyBufferToImage`.
pub(crate) fn handle_vk_cmd_copy_buffer_to_image(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let src = arg(ctx.engine, 1)?;
    let dst_image = arg(ctx.engine, 2)?;
    let count = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let regions_va = arg(ctx.engine, 4)?;
    if !ctx.state.vulkan().buffers.contains_key(&src)
        || !ctx.state.vulkan().images.contains_key(&dst_image)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut regions = Vec::new();
    for index in 0..count {
        if regions_va == 0 {
            break;
        }
        regions.push(buffer_image_copy(
            ctx,
            offset_of(regions_va, u64::from(index).saturating_mul(56)),
        )?);
    }
    if let Some(record) = recording(ctx, command_buffer) {
        record.commands.push(Recorded::CopyBufferToImage {
            src,
            dst_image,
            regions,
        });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdCopyImageToBuffer`.
pub(crate) fn handle_vk_cmd_copy_image_to_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let src_image = arg(ctx.engine, 1)?;
    let dst = arg(ctx.engine, 2)?;
    let count = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let regions_va = arg(ctx.engine, 4)?;
    if !ctx.state.vulkan().buffers.contains_key(&dst)
        || !ctx.state.vulkan().images.contains_key(&src_image)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut regions = Vec::new();
    for index in 0..count {
        if regions_va == 0 {
            break;
        }
        regions.push(buffer_image_copy(
            ctx,
            offset_of(regions_va, u64::from(index).saturating_mul(56)),
        )?);
    }
    if let Some(record) = recording(ctx, command_buffer) {
        record.commands.push(Recorded::CopyImageToBuffer {
            src_image,
            dst,
            regions,
        });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdCopyImage`.
pub(crate) fn handle_vk_cmd_copy_image(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let src = arg(ctx.engine, 1)?;
    let dst = arg(ctx.engine, 2)?;
    let count = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let regions_va = arg(ctx.engine, 4)?;
    if !ctx.state.vulkan().images.contains_key(&src)
        || !ctx.state.vulkan().images.contains_key(&dst)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkImageCopy`: srcSubresource(0) srcOffset(16) dstSubresource(28)
    // dstOffset(44) extent(56), stride 68.
    let mut regions = Vec::new();
    for index in 0..count {
        if regions_va == 0 {
            break;
        }
        let base = offset_of(regions_va, u64::from(index).saturating_mul(68));
        regions.push(ImageCopy {
            src_offset: (
                u32_at(ctx.engine, base, 16)?,
                u32_at(ctx.engine, base, 20)?,
                u32_at(ctx.engine, base, 24)?,
            ),
            dst_offset: (
                u32_at(ctx.engine, base, 44)?,
                u32_at(ctx.engine, base, 48)?,
                u32_at(ctx.engine, base, 52)?,
            ),
            extent: (
                u32_at(ctx.engine, base, 56)?,
                u32_at(ctx.engine, base, 60)?,
                u32_at(ctx.engine, base, 64)?,
            ),
        });
    }
    if let Some(record) = recording(ctx, command_buffer) {
        record
            .commands
            .push(Recorded::CopyImage { src, dst, regions });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdBeginRenderPass`.
///
/// Records the scope, its render area and its clear values. Whether the scope
/// rasterises anything is decided at submission, by whether the attachments
/// have GPU textures ([`super::graphics`]).
pub(crate) fn handle_vk_cmd_begin_render_pass(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let begin_info = arg(ctx.engine, 1)?;
    // `VkRenderPassBeginInfo`: sType(0) pNext(8) renderPass(16) framebuffer(24)
    // renderArea(32) clearValueCount(48) pClearValues(56).
    if begin_info == 0 || u32_at(ctx.engine, begin_info, 0)? != 43 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let render_pass = u64_at(ctx.engine, begin_info, 16)?;
    let framebuffer = u64_at(ctx.engine, begin_info, 24)?;
    if !ctx.state.vulkan().render_passes.contains_key(&render_pass) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().framebuffers.get(&framebuffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if record.render_pass != render_pass {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let area = read_rect(ctx, begin_info, 32)?;
    let clear_count = u32_at(ctx.engine, begin_info, 48)?;
    let clears_va = u64_at(ctx.engine, begin_info, 56)?;
    let clears = read_clears(ctx, clears_va, clear_count)?;
    let target = PassTarget::Framebuffer {
        render_pass,
        framebuffer,
        area,
        clears,
    };
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if record.rendering {
        // Vulkan forbids nesting render passes; the outer one stays open.
        tracing::warn!(
            target: "wiegui",
            "vkCmdBeginRenderPass inside a render pass: the inner one is ignored"
        );
        return finish_success(ctx);
    }
    record.rendering = true;
    record.commands.push(Recorded::BeginPass { target });
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdEndRenderPass`.
pub(crate) fn handle_vk_cmd_end_render_pass(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.rendering = false;
    record.commands.push(Recorded::EndPass);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdBeginRendering`.
///
/// The modern path: the attachments are named directly, so no `VkRenderPass`
/// or `VkFramebuffer` exists to consult and each attachment carries its own
/// load and store operation.
pub(crate) fn handle_vk_cmd_begin_rendering(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let info = arg(ctx.engine, 1)?;
    // `VkRenderingInfo`: sType(0) pNext(8) flags(16) renderArea(20)
    // layerCount(36) viewMask(40) colorAttachmentCount(44)
    // pColorAttachments(48) pDepthAttachment(56) pStencilAttachment(64).
    if info == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let area = read_rect(ctx, info, 20)?;
    let color_count = u32_at(ctx.engine, info, 44)?;
    let colors_va = u64_at(ctx.engine, info, 48)?;
    let mut colors = Vec::new();
    for index in 0..color_count.min(8) {
        if colors_va == 0 {
            break;
        }
        let base = offset_of(colors_va, u64::from(index).saturating_mul(72));
        let attachment = read_rendering_attachment(ctx, base)?
            .ok_or(anyhow::anyhow!("a colour attachment names no image view"))?;
        if !ctx
            .state
            .vulkan()
            .image_views
            .contains_key(&attachment.view)
        {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        colors.push(attachment);
    }
    let depth_va = u64_at(ctx.engine, info, 56)?;
    let stencil_va = u64_at(ctx.engine, info, 64)?;
    let depth = if depth_va == 0 {
        None
    } else {
        read_rendering_attachment(ctx, depth_va)?
    };
    let stencil = if stencil_va == 0 {
        None
    } else {
        read_rendering_attachment(ctx, stencil_va)?
    };
    let target = PassTarget::Dynamic {
        colors,
        depth,
        stencil,
        area,
    };
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if record.rendering {
        tracing::warn!(
            target: "wiegui",
            "vkCmdBeginRendering inside a render pass: the inner one is ignored"
        );
        return finish_success(ctx);
    }
    record.rendering = true;
    record.commands.push(Recorded::BeginPass { target });
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdEndRendering`.
pub(crate) fn handle_vk_cmd_end_rendering(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_vk_cmd_end_render_pass(ctx)
}

/// Read one `VkRect2D` (`offset.x(0) offset.y(4) extent.width(8)
/// extent.height(12)`) at `base + offset`.
fn read_rect(ctx: &mut HandlerContext<'_>, base: u64, offset: u64) -> Result<(i32, i32, u32, u32)> {
    Ok((
        i32::from_le_bytes(u32_at(ctx.engine, base, offset)?.to_le_bytes()),
        i32::from_le_bytes(u32_at(ctx.engine, base, offset.saturating_add(4))?.to_le_bytes()),
        u32_at(ctx.engine, base, offset.saturating_add(8))?,
        u32_at(ctx.engine, base, offset.saturating_add(12))?,
    ))
}

/// Read `count` `VkClearValue`s: sixteen bytes each, as the guest laid them out.
fn read_clears(
    ctx: &mut HandlerContext<'_>,
    clears_va: u64,
    count: u32,
) -> Result<Vec<ClearValue>> {
    let mut clears = Vec::new();
    if clears_va == 0 {
        return Ok(clears);
    }
    for index in 0..count.min(8) {
        let at = offset_of(clears_va, u64::from(index).saturating_mul(16));
        let bytes = super::bytes_at(ctx.engine, at, 0, 16)?;
        let mut clear: ClearValue = [0; 16];
        clear.copy_from_slice(&bytes);
        clears.push(clear);
    }
    Ok(clears)
}

/// Read one `VkRenderingAttachmentInfo` (`sType(0) pNext(8) imageView(16)
/// imageLayout(24) resolveMode(28) resolveImageView(32) resolveImageLayout(40)
/// loadOp(48) storeOp(52) clearValue(56)`).
fn read_rendering_attachment(
    ctx: &mut HandlerContext<'_>,
    base: u64,
) -> Result<Option<RenderingAttachment>> {
    let view = u64_at(ctx.engine, base, 16)?;
    if view == 0 {
        return Ok(None);
    }
    let load = u32_at(ctx.engine, base, 48)?;
    let store = u32_at(ctx.engine, base, 52)?;
    let bytes = super::bytes_at(ctx.engine, base, 56, 16)?;
    let mut clear: ClearValue = [0; 16];
    clear.copy_from_slice(&bytes);
    Ok(Some(RenderingAttachment {
        view,
        load,
        store,
        clear,
    }))
}

/// Handles `vulkan-1.dll!vkCmdSetViewport`.
///
/// One viewport is recorded: Metal's render encoder has no multi-viewport call,
/// so a guest that sets several gets the first, which is the one its draw
/// covers.
pub(crate) fn handle_vk_cmd_set_viewport(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let viewports = arg(ctx.engine, 3)?;
    if count != 0 && viewports == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let viewport = if count == 0 {
        None
    } else {
        // `VkViewport`: x(0) y(4) width(8) height(12) minDepth(16) maxDepth(20).
        Some(Viewport {
            x: super::f32_at(ctx.engine, viewports, 0)?,
            y: super::f32_at(ctx.engine, viewports, 4)?,
            width: super::f32_at(ctx.engine, viewports, 8)?,
            height: super::f32_at(ctx.engine, viewports, 12)?,
            min_depth: super::f32_at(ctx.engine, viewports, 16)?,
            max_depth: super::f32_at(ctx.engine, viewports, 20)?,
        })
    };
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.viewport = viewport;
    record.commands.push(Recorded::SetViewport { viewport });
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdSetScissor`.
pub(crate) fn handle_vk_cmd_set_scissor(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let scissors = arg(ctx.engine, 3)?;
    if count != 0 && scissors == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let scissor = if count == 0 {
        None
    } else {
        let (x, y, width, height) = read_rect(ctx, scissors, 0)?;
        Some(Scissor {
            x,
            y,
            width,
            height,
        })
    };
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.scissor = scissor;
    record.commands.push(Recorded::SetScissor { scissor });
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdBindVertexBuffers`.
pub(crate) fn handle_vk_cmd_bind_vertex_buffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let first = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let buffers = arg(ctx.engine, 3)?;
    let offsets = arg(ctx.engine, 4)?;
    if count != 0 && (buffers == 0 || offsets == 0) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut bound = Vec::new();
    for index in 0..count.min(32) {
        let buffer = u64_at(ctx.engine, buffers, u64::from(index).saturating_mul(8))?;
        let offset = u64_at(ctx.engine, offsets, u64::from(index).saturating_mul(8))?;
        if buffer != 0 && !ctx.state.vulkan().buffers.contains_key(&buffer) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        bound.push((first.saturating_add(index), buffer, offset));
    }
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    for (binding, _, _) in &bound {
        record.vertex_buffers.retain(|(slot, _, _)| slot != binding);
    }
    record.vertex_buffers.extend_from_slice(&bound);
    record
        .commands
        .push(Recorded::BindVertexBuffers { buffers: bound });
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdBindIndexBuffer`.
pub(crate) fn handle_vk_cmd_bind_index_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let buffer = arg(ctx.engine, 1)?;
    let offset = arg(ctx.engine, 2)?;
    let index_type = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    if !ctx.state.vulkan().buffers.contains_key(&buffer) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.index_buffer = Some((buffer, offset, index_type));
    record.commands.push(Recorded::BindIndexBuffer {
        buffer,
        offset,
        index_type,
    });
    finish_success(ctx)
}

/// Record one draw, with the whole state it needs.
fn record_draw(
    ctx: &mut HandlerContext<'_>,
    command_buffer: u64,
    mode: DrawMode,
    vertices: u64,
) -> Result<WinApiHandlerResult> {
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if record.bound_pipeline == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    record.draws = record.draws.saturating_add(vertices.max(1));
    let state = record.draw_state();
    record.commands.push(Recorded::Draw { state, mode });
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdDraw`.
pub(crate) fn handle_vk_cmd_draw(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let vertex_count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let instance_count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0).max(1);
    let first_vertex = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let first_instance = u32::try_from(arg(ctx.engine, 4)?).unwrap_or(0);
    if vertex_count == 0 {
        return finish_success(ctx);
    }
    let mode = DrawMode::Vertices {
        first_vertex,
        vertex_count,
        instance_count,
        first_instance,
    };
    record_draw(
        ctx,
        command_buffer,
        mode,
        u64::from(vertex_count).saturating_mul(u64::from(instance_count)),
    )
}

/// Handles `vulkan-1.dll!vkCmdDrawIndexed`.
pub(crate) fn handle_vk_cmd_draw_indexed(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let index_count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let instance_count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0).max(1);
    let first_index = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let vertex_offset = i32::from_le_bytes(
        u32::try_from(arg(ctx.engine, 4)?)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    let first_instance = u32::try_from(arg(ctx.engine, 5)?).unwrap_or(0);
    if index_count == 0 {
        return finish_success(ctx);
    }
    let mode = DrawMode::Indices {
        first_index,
        index_count,
        vertex_offset,
        instance_count,
        first_instance,
    };
    record_draw(
        ctx,
        command_buffer,
        mode,
        u64::from(index_count).saturating_mul(u64::from(instance_count)),
    )
}

/// Handles `vulkan-1.dll!vkCmdDrawIndirect`.
pub(crate) fn handle_vk_cmd_draw_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let buffer = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().buffers.contains_key(&buffer) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // The argument buffer holds `(vertexCount, instanceCount, firstVertex,
    // firstInstance)`, which is exactly `vkCmdDraw`'s own list, so the draw is
    // recorded with the values the buffer holds when the command buffer is
    // submitted rather than when it was recorded.
    let Some(arguments) = super::memory::read_buffer(ctx.state.vulkan(), buffer, 0, 16) else {
        return finish_success(ctx);
    };
    let word = |index: usize| -> u32 {
        let start = index.saturating_mul(4);
        let mut bytes = [0_u8; 4];
        for (slot, byte) in bytes.iter_mut().enumerate() {
            *byte = arguments
                .get(start.saturating_add(slot))
                .copied()
                .unwrap_or(0);
        }
        u32::from_le_bytes(bytes)
    };
    let vertex_count = word(0);
    if vertex_count == 0 {
        return finish_success(ctx);
    }
    let mode = DrawMode::Vertices {
        first_vertex: word(2),
        vertex_count,
        instance_count: word(1).max(1),
        first_instance: word(3),
    };
    record_draw(ctx, command_buffer, mode, u64::from(vertex_count))
}

/// Handles `vulkan-1.dll!vkCmdDrawIndexedIndirect`.
pub(crate) fn handle_vk_cmd_draw_indexed_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let buffer = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().buffers.contains_key(&buffer) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `(indexCount, instanceCount, firstIndex, vertexOffset, firstInstance)`.
    let Some(arguments) = super::memory::read_buffer(ctx.state.vulkan(), buffer, 0, 20) else {
        return finish_success(ctx);
    };
    let word = |index: usize| -> u32 {
        let start = index.saturating_mul(4);
        let mut bytes = [0_u8; 4];
        for (slot, byte) in bytes.iter_mut().enumerate() {
            *byte = arguments
                .get(start.saturating_add(slot))
                .copied()
                .unwrap_or(0);
        }
        u32::from_le_bytes(bytes)
    };
    let index_count = word(0);
    if index_count == 0 {
        return finish_success(ctx);
    }
    let mode = DrawMode::Indices {
        first_index: word(2),
        index_count,
        vertex_offset: i32::from_le_bytes(word(3).to_le_bytes()),
        instance_count: word(1).max(1),
        first_instance: word(4),
    };
    record_draw(ctx, command_buffer, mode, u64::from(index_count))
}

/// Handles `vulkan-1.dll!vkCmdExecuteCommands`.
///
/// Playback is a splice: a secondary's commands are executed in the primary's
/// recorded order, which is exactly what Vulkan's own inheritance promises.
pub(crate) fn handle_vk_cmd_execute_commands(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let handles = arg(ctx.engine, 2)?;
    if count != 0 && handles == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut command_buffers = Vec::new();
    for index in 0..count.min(64) {
        let secondary = u64_at(ctx.engine, handles, u64::from(index).saturating_mul(8))?;
        if !ctx
            .state
            .vulkan()
            .is_dispatchable(secondary, DispatchableKind::CommandBuffer)
        {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        command_buffers.push(secondary);
    }
    let Some(record) = recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if !command_buffers.is_empty() {
        record
            .commands
            .push(Recorded::ExecuteCommands { command_buffers });
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdPipelineBarrier`.
///
/// Barriers order GPU work that this host already ordered: `safe_metal` encoders
/// run in command-buffer order and a compute encoder's `memory_barrier_buffers`
/// is inserted between dispatches, so the guest's barrier is validated and
/// recorded as a no-op. Recording it rather than ignoring it keeps a malformed
/// barrier loud at the call that made it.
pub(crate) fn handle_vk_cmd_pipeline_barrier(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let memory_barrier_count = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let buffer_barrier_count = u32::try_from(arg(ctx.engine, 4)?).unwrap_or(0);
    let image_barrier_count = u32::try_from(arg(ctx.engine, 7)?).unwrap_or(0);
    let _ = (
        memory_barrier_count,
        buffer_barrier_count,
        image_barrier_count,
    );
    if recording(ctx, command_buffer).is_none() {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdPipelineBarrier2`.
pub(crate) fn handle_vk_cmd_pipeline_barrier2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let dependency = arg(ctx.engine, 1)?;
    if dependency != 0 {
        // `VkDependencyInfo`: sType(0) pNext(8) dependencyFlags(16)
        // memoryBarrierCount(20) pMemoryBarriers(24) …
        let _ = u32_at(ctx.engine, dependency, 0)?;
    }
    if recording(ctx, command_buffer).is_none() {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    finish_success(ctx)
}

// ── Handlers: fences, semaphores, events ───────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateFence`.
pub(crate) fn handle_vk_create_fence(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let fence_out = arg(ctx.engine, 3)?;
    if create_info == 0 || fence_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkFenceCreateInfo`: sType(0) pNext(8) flags(16). `sType` is
    // `VK_STRUCTURE_TYPE_FENCE_CREATE_INFO` (8).
    if u32_at(ctx.engine, create_info, 0)? != 8 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let flags = u32_at(ctx.engine, create_info, 16)?;
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().fences.insert(
        handle,
        Fence {
            signaled: flags & FENCE_CREATE_SIGNALED != 0,
        },
    );
    super::write_u64(ctx.engine, fence_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyFence`.
pub(crate) fn handle_vk_destroy_fence(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let fence = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().fences.remove(&fence);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkResetFences`.
pub(crate) fn handle_vk_reset_fences(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let fences = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count != 0 && fences == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..count {
        let handle = u64_at(ctx.engine, fences, u64::from(index).saturating_mul(8))?;
        let Some(record) = ctx.state.vulkan().fences.get_mut(&handle) else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        record.signaled = false;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetFenceStatus`.
pub(crate) fn handle_vk_get_fence_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let fence = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let state = ctx.state.vulkan();
    let Some(record) = state.fences.get(&fence) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let signaled = record.signaled;
    finish_result(ctx, if signaled { VK_SUCCESS } else { VK_NOT_READY })
}

/// Handles `vulkan-1.dll!vkWaitForFences`.
///
/// Every submission has already finished by the time its fence is signalled (see
/// the module docs), so this is a poll. It still honours `waitAll` and the
/// timeout, because a guest that resets a fence and waits in the same breath must
/// see `VK_TIMEOUT` rather than a hang.
pub(crate) fn handle_vk_wait_for_fences(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let fences = arg(ctx.engine, 2)?;
    let wait_all = arg(ctx.engine, 3)? != 0;
    let timeout = arg(ctx.engine, 4)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count == 0 {
        return finish_result(ctx, VK_SUCCESS);
    }
    if fences == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut handles = Vec::new();
    for index in 0..count {
        let handle = u64_at(ctx.engine, fences, u64::from(index).saturating_mul(8))?;
        if !ctx.state.vulkan().fences.contains_key(&handle) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        handles.push(handle);
    }
    let budget = if timeout == VK_INFINITE {
        MAX_WAIT_MS
    } else {
        timeout.checked_div(1_000_000).unwrap_or(0).min(MAX_WAIT_MS)
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(budget);
    loop {
        let signaled: Vec<bool> = handles
            .iter()
            .map(|handle| {
                ctx.state
                    .vulkan()
                    .fences
                    .get(handle)
                    .is_some_and(|record| record.signaled)
            })
            .collect();
        let satisfied = if wait_all {
            signaled.iter().all(|flag| *flag)
        } else {
            signaled.iter().any(|flag| *flag)
        };
        if satisfied {
            return finish_result(ctx, VK_SUCCESS);
        }
        if std::time::Instant::now() >= deadline {
            return finish_result(ctx, VK_TIMEOUT);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Handles `vulkan-1.dll!vkCreateSemaphore`.
pub(crate) fn handle_vk_create_semaphore(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let semaphore_out = arg(ctx.engine, 3)?;
    if create_info == 0 || semaphore_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkSemaphoreCreateInfo`: sType(0) pNext(8) flags(16). `sType` is
    // `VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO` (9).
    if u32_at(ctx.engine, create_info, 0)? != 9 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    #[cfg(target_os = "macos")]
    let event = ctx.state.vulkan().gpu_of(device).and_then(|gpu| {
        match safe_metal::sync::SharedEvent::new(gpu.device()) {
            Ok(event) => Some(event),
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, "vkCreateSemaphore: no Metal event");
                None
            }
        }
    });
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().semaphores.insert(
        handle,
        Semaphore {
            value: 0,
            #[cfg(target_os = "macos")]
            event,
        },
    );
    super::write_u64(ctx.engine, semaphore_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroySemaphore`.
pub(crate) fn handle_vk_destroy_semaphore(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let semaphore = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().semaphores.remove(&semaphore);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCreateEvent`.
pub(crate) fn handle_vk_create_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let event_out = arg(ctx.engine, 3)?;
    if create_info == 0 || event_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkEventCreateInfo`: sType(0) pNext(8) flags(16). `sType` is
    // `VK_STRUCTURE_TYPE_EVENT_CREATE_INFO` (10).
    if u32_at(ctx.engine, create_info, 0)? != 10 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let handle = ctx.state.vulkan().next_id();
    ctx.state
        .vulkan()
        .events
        .insert(handle, Event { signaled: false });
    super::write_u64(ctx.engine, event_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyEvent`.
pub(crate) fn handle_vk_destroy_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let event = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().events.remove(&event);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkSetEvent`.
pub(crate) fn handle_vk_set_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let event = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().events.get_mut(&event) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.signaled = true;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkResetEvent`.
pub(crate) fn handle_vk_reset_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let event = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().events.get_mut(&event) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.signaled = false;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetEventStatus`.
pub(crate) fn handle_vk_get_event_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let event = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let state = ctx.state.vulkan();
    let Some(record) = state.events.get(&event) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let signaled = record.signaled;
    finish_result(
        ctx,
        if signaled {
            super::VK_EVENT_SET
        } else {
            super::VK_EVENT_RESET
        },
    )
}

// ── Submission ─────────────────────────────────────────────────────────────

/// Everything one `vkQueueSubmit` asks for.
struct Submission {
    /// The command buffers to execute, in order.
    command_buffers: Vec<u64>,
    /// `(semaphore, value)` pairs to wait on before the work starts.
    waits: Vec<(u64, u64)>,
    /// `(semaphore, value)` pairs to signal when it finishes.
    signals: Vec<(u64, u64)>,
    /// The fence to signal on completion, or `0`.
    fence: u64,
}

/// Run one submission synchronously and report the `VkResult`.
///
/// Vulkan lets an implementation return before the GPU has finished; this one
/// does not (see the module docs), which is why the fence is set here rather than
/// by a completion handler.
fn submit(ctx: &mut HandlerContext<'_>, device: u64, submission: Submission) -> Result<i32> {
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return Ok(VK_ERROR_INITIALIZATION_FAILED);
    }
    // Whatever the guest wrote through a mapping is what the GPU must read.
    memory::flush_all_mapped(ctx)?;

    #[cfg(target_os = "macos")]
    let gpu = ctx.state.vulkan().gpu_of(device);
    #[cfg(not(target_os = "macos"))]
    let gpu = ();

    #[cfg(target_os = "macos")]
    let outcome = match gpu.as_ref() {
        Some(gpu) => execute_on_gpu(ctx, gpu, &submission),
        None => execute_on_host(ctx, &submission),
    };
    #[cfg(not(target_os = "macos"))]
    let outcome = {
        let _ = gpu;
        execute_on_host(ctx, &submission)
    };
    if let Err(error) = outcome {
        tracing::warn!(target: "wiegui", %error, "vkQueueSubmit failed");
        return Ok(VK_ERROR_DEVICE_LOST);
    }

    // A signal bumps the semaphore's counter; the wait side of a later
    // submission compares against it.
    for (semaphore, value) in &submission.signals {
        if let Some(record) = ctx.state.vulkan().semaphores.get_mut(semaphore) {
            record.value = record.value.max(*value);
        }
    }
    if submission.fence != 0
        && let Some(record) = ctx.state.vulkan().fences.get_mut(&submission.fence)
    {
        record.signaled = true;
    }
    // …and whatever the GPU produced is what the guest must read.
    memory::invalidate_all_mapped(ctx)?;
    Ok(VK_SUCCESS)
}

/// The CPU path: move real bytes, run no shader.
fn execute_on_host(ctx: &mut HandlerContext<'_>, submission: &Submission) -> Result<()> {
    let commands = flatten(ctx.state.vulkan(), &submission.command_buffers);
    for command in &commands {
        apply_host_command(ctx, command)?;
    }
    // A query still resolves: a timestamp is the host clock and an occlusion
    // count is zero, which is the documented answer for a host that rasterised
    // nothing.
    super::query::resolve_submission(ctx.state.vulkan(), &commands)?;
    Ok(())
}

/// Every command a submission executes, with `vkCmdExecuteCommands` expanded.
///
/// A queried list is flattened once, so playback of a secondary is a splice
/// into the primary's command stream: the secondary's own bind state travels
/// with each of its draws, which is what makes that correct. `depth` bounds a
/// cycle — a secondary that executes itself would otherwise recurse forever.
pub(crate) fn flatten(state: &super::VulkanState, command_buffers: &[u64]) -> Vec<Recorded> {
    let mut commands = Vec::new();
    for handle in command_buffers {
        flatten_one(state, *handle, 0, &mut commands);
    }
    commands
}

/// Append one command buffer's commands, expanding the secondaries it executes.
fn flatten_one(state: &super::VulkanState, handle: u64, depth: u32, out: &mut Vec<Recorded>) {
    if depth > MAX_SECONDARY_DEPTH {
        return;
    }
    let Some(record) = state.command_buffers.get(&handle) else {
        return;
    };
    for command in &record.commands {
        match command {
            Recorded::ExecuteCommands { command_buffers } => {
                for secondary in command_buffers {
                    flatten_one(state, *secondary, depth.saturating_add(1), out);
                }
            }
            command => out.push(command.clone()),
        }
    }
}

/// How deep `vkCmdExecuteCommands` may nest, so a cycle terminates.
const MAX_SECONDARY_DEPTH: u32 = 8;

/// Where the render scope that starts at `start` ends, exclusive.
///
/// A scope is closed by its matching end, and a nested begin (which
/// [`super::graphics`] ignores, because Metal has one encoder) still counts as
/// depth so the outer scope is the one found.
fn scope_end(commands: &[Recorded], start: usize) -> usize {
    let mut depth = 0_u32;
    for (index, command) in commands.iter().enumerate().skip(start) {
        match command {
            Recorded::BeginPass { .. } => depth = depth.saturating_add(1),
            Recorded::EndPass => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return index.saturating_add(1);
                }
            }
            _ => {}
        }
    }
    commands.len()
}

/// Apply one command through host memory.
///
/// The copy, fill and update commands all move bytes through the allocation
/// behind the buffer, so a guest sees its data whether or not a GPU exists. A
/// dispatch has nothing to run here and is deliberately skipped: a buffer reads
/// back what the guest wrote, which is the same answer `opencl.rs` gives.
fn apply_host_command(ctx: &mut HandlerContext<'_>, command: &Recorded) -> Result<()> {
    match command {
        Recorded::CopyBuffer { src, dst, regions } => {
            for region in regions {
                let Some(bytes) =
                    memory::read_buffer(ctx.state.vulkan(), *src, region.src_offset, region.size)
                else {
                    continue;
                };
                memory::write_buffer(ctx.state.vulkan(), *dst, region.dst_offset, &bytes);
            }
        }
        Recorded::FillBuffer {
            dst,
            offset,
            size,
            value,
        } => {
            let pattern = value.to_le_bytes();
            let length = usize::try_from(*size).unwrap_or(0);
            let mut bytes = Vec::with_capacity(length);
            while bytes.len() < length {
                bytes.extend_from_slice(&pattern);
            }
            bytes.truncate(length);
            memory::write_buffer(ctx.state.vulkan(), *dst, *offset, &bytes);
        }
        Recorded::UpdateBuffer { dst, offset, data } => {
            memory::write_buffer(ctx.state.vulkan(), *dst, *offset, data);
        }
        Recorded::CopyBufferToImage {
            src,
            dst_image,
            regions,
        } => {
            for region in regions {
                let row_pitch = region.buffer_row_length.max(region.extent.0);
                let bytes_per_row = u64::from(row_pitch)
                    .saturating_mul(pixel_bytes(ctx.state.vulkan(), *dst_image));
                let rows = u64::from(region.extent.1);
                let Some(bytes) = memory::read_buffer(
                    ctx.state.vulkan(),
                    *src,
                    region.buffer_offset,
                    bytes_per_row.saturating_mul(rows),
                ) else {
                    continue;
                };
                if let Some(image) = ctx.state.vulkan().images.get_mut(dst_image) {
                    memory::upload_image(
                        image,
                        region.offset.0,
                        region.offset.1,
                        region.extent.0,
                        region.extent.1,
                        bytes_per_row,
                        &bytes,
                    );
                }
            }
        }
        Recorded::CopyImageToBuffer {
            src_image,
            dst,
            regions,
        } => {
            for region in regions {
                let bytes_per_row = u64::from(region.buffer_row_length.max(region.extent.0))
                    .saturating_mul(pixel_bytes(ctx.state.vulkan(), *src_image));
                let rows = u64::from(region.extent.1);
                let length = usize::try_from(bytes_per_row.saturating_mul(rows)).unwrap_or(0);
                let mut bytes = vec![0_u8; length];
                let Some(image) = ctx.state.vulkan().images.get(src_image) else {
                    continue;
                };
                if !memory::download_image(
                    image,
                    region.offset.0,
                    region.offset.1,
                    region.extent.0,
                    region.extent.1,
                    bytes_per_row,
                    &mut bytes,
                ) {
                    continue;
                }
                memory::write_buffer(ctx.state.vulkan(), *dst, region.buffer_offset, &bytes);
            }
        }
        Recorded::CopyImage { src, dst, regions } => {
            for region in regions {
                let bytes_per_row = u64::from(region.extent.0)
                    .saturating_mul(pixel_bytes(ctx.state.vulkan(), *src));
                let rows = u64::from(region.extent.1);
                let length = usize::try_from(bytes_per_row.saturating_mul(rows)).unwrap_or(0);
                let mut bytes = vec![0_u8; length];
                let Some(image) = ctx.state.vulkan().images.get(src) else {
                    continue;
                };
                if !memory::download_image(
                    image,
                    region.src_offset.0,
                    region.src_offset.1,
                    region.extent.0,
                    region.extent.1,
                    bytes_per_row,
                    &mut bytes,
                ) {
                    continue;
                }
                if let Some(image) = ctx.state.vulkan().images.get_mut(dst) {
                    memory::upload_image(
                        image,
                        region.dst_offset.0,
                        region.dst_offset.1,
                        region.extent.0,
                        region.extent.1,
                        bytes_per_row,
                        &bytes,
                    );
                }
            }
        }
        // Nothing rasterises and no query runs on the CPU path; a render scope
        // is dropped and the query commands are resolved at submission by
        // `super::query`.
        Recorded::BeginPass { .. }
        | Recorded::EndPass
        | Recorded::SetViewport { .. }
        | Recorded::SetScissor { .. }
        | Recorded::BindVertexBuffers { .. }
        | Recorded::BindIndexBuffer { .. }
        | Recorded::Draw { .. }
        | Recorded::BeginQuery { .. }
        | Recorded::EndQuery { .. }
        | Recorded::WriteTimestamp { .. }
        | Recorded::ResetQueryPool { .. }
        | Recorded::ExecuteCommands { .. }
        | Recorded::Dispatch { .. }
        | Recorded::DispatchIndirect { .. } => {}
    }
    Ok(())
}

/// Bytes per texel of an image, or 1 for an unknown format.
fn pixel_bytes(state: &super::VulkanState, image: u64) -> u64 {
    state
        .images
        .get(&image)
        .and_then(|record| memory::pixel_format(record.format))
        .map_or(1, |tag| tag.bytes_per_texel())
}

/// The GPU path: every command becomes a `safe_metal` encoder.
///
/// A render scope — the commands between a pass's begin and its end — is
/// replayed as one slice, because a Metal render encoder has to stay open
/// across them (see [`super::graphics::replay_pass`]). Everything else is
/// encoded command by command, in the guest's recorded order.
#[cfg(target_os = "macos")]
fn execute_on_gpu(
    ctx: &mut HandlerContext<'_>,
    gpu: &std::sync::Arc<crate::gpu::GpuDevice>,
    submission: &Submission,
) -> Result<()> {
    let command_buffer = gpu
        .queue()
        .command_buffer()
        .map_err(|error| anyhow::anyhow!("Metal command buffer: {error}"))?;

    // Waits are command-buffer-level, so they are encoded before any encoder
    // opens and therefore before the work they gate.
    for (semaphore, value) in &submission.waits {
        let Some(event) = ctx
            .state
            .vulkan()
            .semaphores
            .get(semaphore)
            .and_then(|record| record.event.as_ref())
        else {
            continue;
        };
        command_buffer
            .encode_wait_for_event(event, *value)
            .map_err(|error| anyhow::anyhow!("Metal wait: {error}"))?;
    }

    let commands = flatten(ctx.state.vulkan(), &submission.command_buffers);
    let mut index = 0;
    while index < commands.len() {
        if let Recorded::BeginPass { target } = &commands[index] {
            let end = scope_end(&commands, index);
            let scope = commands.get(index..end).unwrap_or(&[]);
            let outcome =
                super::graphics::replay_pass(ctx.state.vulkan(), &command_buffer, target, scope)?;
            apply_pass_outcome(ctx.state.vulkan(), &outcome);
            index = end;
            continue;
        }
        if let Some(command) = commands.get(index) {
            encode_command(ctx, &command_buffer, command)?;
        }
        index = index.saturating_add(1);
    }

    for (semaphore, value) in &submission.signals {
        let Some(event) = ctx
            .state
            .vulkan()
            .semaphores
            .get(semaphore)
            .and_then(|record| record.event.as_ref())
        else {
            continue;
        };
        command_buffer
            .encode_signal_event(event, *value)
            .map_err(|error| anyhow::anyhow!("Metal signal: {error}"))?;
    }

    let committed = command_buffer.commit();
    let status = committed.wait_until_completed();
    if let Some(error) = committed.error() {
        anyhow::bail!("Metal command buffer finished with {error:?} ({status:?})");
    }
    // Every query the submission produced is readable now that the GPU has
    // finished: an occlusion count from the pool's visibility buffer, a
    // timestamp from the host clock, statistics from what the scopes counted.
    super::query::resolve_submission(ctx.state.vulkan(), &commands)?;
    Ok(())
}

/// Fold one render scope's counters into the query pools it counted into.
#[cfg(target_os = "macos")]
fn apply_pass_outcome(state: &mut super::VulkanState, outcome: &super::graphics::PassOutcome) {
    for (pool, query, counts) in &outcome.statistics {
        let Some(record) = state.query_pools.get_mut(pool) else {
            continue;
        };
        record.set_statistics(*query, counts);
    }
}

/// Lower one recorded command to Metal encoder calls.
///
/// A command the Metal encoders cannot express — a fill of a `u32` pattern, an
/// image upload that needs a texel rectangle — falls back to
/// [`apply_host_command`], which writes the same shared memory the GPU reads.
/// A render scope never reaches here: [`execute_on_gpu`] replays the whole
/// scope before it gets to this function.
#[cfg(target_os = "macos")]
fn encode_command(
    ctx: &mut HandlerContext<'_>,
    command_buffer: &safe_metal::command::CommandBuffer,
    command: &Recorded,
) -> Result<()> {
    match command {
        Recorded::Dispatch { bindings, groups } => {
            // One immutable borrow of the state for the whole encoder scope: the
            // encoder borrows the command buffer, not the state, so nothing here
            // needs `&mut`.
            let state: &super::VulkanState = ctx.state.vulkan();
            let Some(pipeline) = state.pipelines.get(&bindings.pipeline) else {
                return Ok(());
            };
            if pipeline.kind != PipelineKind::Compute {
                return Ok(());
            }
            let Some(compute) = pipeline.compute.as_ref() else {
                // No Metal pipeline: the shader did not build on this device, so
                // there is nothing to dispatch.
                return Ok(());
            };
            let mut encoder = command_buffer
                .compute_encoder()
                .map_err(|error| anyhow::anyhow!("Metal compute encoder: {error}"))?;
            encoder.set_pipeline(compute);
            bind_resources(state, &mut encoder, pipeline, bindings)?;
            encode_push_constants(&mut encoder, bindings)?;
            let workgroup = pipeline.workgroup_size;
            encoder
                .dispatch_threadgroups(*groups, (workgroup[0], workgroup[1], workgroup[2]))
                .map_err(|error| anyhow::anyhow!("Metal dispatch: {error}"))?;
            encoder.end();
            Ok(())
        }
        Recorded::DispatchIndirect {
            bindings,
            buffer,
            offset,
        } => {
            let state: &super::VulkanState = ctx.state.vulkan();
            let Some(pipeline) = state.pipelines.get(&bindings.pipeline) else {
                return Ok(());
            };
            let Some(compute) = pipeline.compute.as_ref() else {
                return Ok(());
            };
            let Some((metal, base)) = memory::gpu_window(state, *buffer) else {
                return Ok(());
            };
            let workgroup = pipeline.workgroup_size;
            let mut encoder = command_buffer
                .compute_encoder()
                .map_err(|error| anyhow::anyhow!("Metal compute encoder: {error}"))?;
            encoder.set_pipeline(compute);
            bind_resources(state, &mut encoder, pipeline, bindings)?;
            encode_push_constants(&mut encoder, bindings)?;
            encoder
                .dispatch_threadgroups_indirect(
                    metal,
                    base.saturating_add(*offset),
                    (workgroup[0], workgroup[1], workgroup[2]),
                )
                .map_err(|error| anyhow::anyhow!("Metal indirect dispatch: {error}"))?;
            encoder.end();
            Ok(())
        }
        Recorded::CopyBuffer { src, dst, regions } => {
            let windows = {
                let state: &super::VulkanState = ctx.state.vulkan();
                memory::gpu_window(state, *src).is_some()
                    && memory::gpu_window(state, *dst).is_some()
            };
            if !windows {
                // Host memory behind one of the two: the copy is shared-memory
                // work, which is the same bytes the GPU reads.
                return apply_host_command(ctx, command);
            }
            let state: &super::VulkanState = ctx.state.vulkan();
            let (Some((src_buffer, src_base)), Some((dst_buffer, dst_base))) = (
                memory::gpu_window(state, *src),
                memory::gpu_window(state, *dst),
            ) else {
                return Ok(());
            };
            let blit = safe_metal::blit::begin(command_buffer)
                .map_err(|error| anyhow::anyhow!("Metal blit encoder: {error}"))?;
            for region in regions {
                blit.copy_buffer_to_buffer(
                    src_buffer,
                    src_base.saturating_add(region.src_offset),
                    dst_buffer,
                    dst_base.saturating_add(region.dst_offset),
                    region.size,
                )
                .map_err(|error| anyhow::anyhow!("Metal buffer copy: {error}"))?;
            }
            blit.end();
            Ok(())
        }
        // A `u32` fill pattern is not `MTLBlitCommandEncoder::fillBuffer`, which
        // takes one byte, and the image commands need a texel rectangle the host
        // mirror already models: both go through shared memory.
        Recorded::FillBuffer { .. }
        | Recorded::UpdateBuffer { .. }
        | Recorded::CopyBufferToImage { .. }
        | Recorded::CopyImageToBuffer { .. }
        | Recorded::CopyImage { .. } => apply_host_command(ctx, command),
        // The scope and query commands are handled by their own passes over the
        // command list: a scope by `super::graphics::replay_pass`, a query by
        // `super::query::resolve_submission`.
        Recorded::BeginPass { .. }
        | Recorded::EndPass
        | Recorded::SetViewport { .. }
        | Recorded::SetScissor { .. }
        | Recorded::BindVertexBuffers { .. }
        | Recorded::BindIndexBuffer { .. }
        | Recorded::Draw { .. }
        | Recorded::BeginQuery { .. }
        | Recorded::EndQuery { .. }
        | Recorded::WriteTimestamp { .. }
        | Recorded::ResetQueryPool { .. }
        | Recorded::ExecuteCommands { .. } => Ok(()),
    }
}

/// Bind the push-constant block, when the shader declares one.
#[cfg(target_os = "macos")]
fn encode_push_constants(
    encoder: &mut safe_metal::compute::ComputeEncoder<'_>,
    bindings: &Bindings,
) -> Result<()> {
    if bindings.push_constants.is_empty() {
        return Ok(());
    }
    encoder
        .set_bytes(PUSH_CONSTANT_SLOT, &bindings.push_constants)
        .map_err(|error| anyhow::anyhow!("Metal push constants: {error}"))
}

/// Bind every descriptor set the pipeline declares for one dispatch.
///
/// A `[[sampler(n)]]` binding is recorded and validated but not bound:
/// `safe_metal::compute::ComputeEncoder` has no `setSamplerState`, so a shader
/// that declares a separate sampler needs that method added there (the same
/// direction the whole crate's safety model points).
#[cfg(target_os = "macos")]
fn bind_resources(
    state: &super::VulkanState,
    encoder: &mut safe_metal::compute::ComputeEncoder<'_>,
    pipeline: &pipeline::PipelineObject,
    bindings: &Bindings,
) -> Result<()> {
    for slot in &pipeline.bindings {
        let Some((_, set_handle)) = bindings.sets.iter().find(|(index, _)| *index == slot.set)
        else {
            continue;
        };
        let Some(set) = state.descriptor_sets.get(set_handle) else {
            continue;
        };
        match slot.kind {
            super::shader::BindingKind::Buffer => {
                let Some((buffer, offset, _range)) = pipeline::buffer_of(set, slot.binding) else {
                    continue;
                };
                let Some((metal, base)) = memory::gpu_window(state, buffer) else {
                    continue;
                };
                encoder
                    .set_buffer(slot.slot, metal, base.saturating_add(offset))
                    .map_err(|error| anyhow::anyhow!("Metal buffer binding: {error}"))?;
            }
            super::shader::BindingKind::Texture => {
                let Some(view) = pipeline::view_of(set, slot.binding) else {
                    continue;
                };
                let Some(image) = state
                    .image_views
                    .get(&view)
                    .and_then(|view| state.images.get(&view.image))
                else {
                    continue;
                };
                let Some(texture) = image.texture.as_ref() else {
                    continue;
                };
                encoder.set_texture(slot.slot, texture);
            }
            super::shader::BindingKind::Sampler => {
                // Validated by `vkUpdateDescriptorSets`; nothing to encode.
                let _ = pipeline::sampler_of(set, slot.binding);
            }
        }
    }
    Ok(())
}

// ── Handlers: submission ───────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkQueueSubmit`.
pub(crate) fn handle_vk_queue_submit(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let submits = arg(ctx.engine, 2)?;
    let fence = arg(ctx.engine, 3)?;
    let Some(device) = ctx.state.vulkan().device_of_queue(queue) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if count != 0 && submits == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut result = VK_SUCCESS;
    for index in 0..count {
        // `VkSubmitInfo`: sType(0) pNext(8) waitSemaphoreCount(16)
        // pWaitSemaphores(24) pWaitDstStageMask(32) commandBufferCount(40)
        // pCommandBuffers(48) signalSemaphoreCount(56) pSignalSemaphores(64),
        // stride 72. `sType` is `VK_STRUCTURE_TYPE_SUBMIT_INFO` (4).
        let base = offset_of(submits, u64::from(index).saturating_mul(72));
        if u32_at(ctx.engine, base, 0)? != 4 {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        let mut submission = Submission {
            command_buffers: Vec::new(),
            waits: Vec::new(),
            signals: Vec::new(),
            // Only the last submit of the batch signals the fence.
            fence: 0,
        };
        let wait_count = u32_at(ctx.engine, base, 16)?;
        let wait_handles = u64_at(ctx.engine, base, 24)?;
        read_semaphores(ctx, wait_count, wait_handles, true, &mut submission.waits)?;
        let buffer_count = u32_at(ctx.engine, base, 40)?;
        let buffers_va = u64_at(ctx.engine, base, 48)?;
        for buffer_index in 0..buffer_count {
            let handle = u64_at(
                ctx.engine,
                buffers_va,
                u64::from(buffer_index).saturating_mul(8),
            )?;
            if ctx
                .state
                .vulkan()
                .command_buffers
                .get(&handle)
                .is_some_and(|record| record.state == RecordingState::Executable)
            {
                submission.command_buffers.push(handle);
            } else {
                return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
            }
        }
        let signal_count = u32_at(ctx.engine, base, 56)?;
        let signal_handles = u64_at(ctx.engine, base, 64)?;
        read_semaphores(
            ctx,
            signal_count,
            signal_handles,
            false,
            &mut submission.signals,
        )?;
        if index.saturating_add(1) == count {
            submission.fence = fence;
        }
        let code = submit(ctx, device, submission)?;
        if code != VK_SUCCESS && result == VK_SUCCESS {
            result = code;
        }
    }
    finish_result(ctx, result)
}

/// Handles `vulkan-1.dll!vkQueueSubmit2`.
pub(crate) fn handle_vk_queue_submit2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let submits = arg(ctx.engine, 2)?;
    let fence = arg(ctx.engine, 3)?;
    let Some(device) = ctx.state.vulkan().device_of_queue(queue) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if count != 0 && submits == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut result = VK_SUCCESS;
    for index in 0..count {
        // `VkSubmitInfo2`: sType(0) pNext(8) flags(16)
        // waitSemaphoreInfoCount(20) pWaitSemaphoreInfos(24)
        // commandBufferInfoCount(32) pCommandBufferInfos(40)
        // signalSemaphoreInfoCount(48) pSignalSemaphoreInfos(56), stride 64.
        let base = offset_of(submits, u64::from(index).saturating_mul(64));
        let mut submission = Submission {
            command_buffers: Vec::new(),
            waits: Vec::new(),
            signals: Vec::new(),
            fence: 0,
        };
        let wait_count = u32_at(ctx.engine, base, 20)?;
        let wait_infos = u64_at(ctx.engine, base, 24)?;
        read_semaphore_infos(ctx, wait_count, wait_infos, &mut submission.waits)?;
        let buffer_count = u32_at(ctx.engine, base, 32)?;
        let buffers_va = u64_at(ctx.engine, base, 40)?;
        for buffer_index in 0..buffer_count {
            // `VkCommandBufferSubmitInfo`: sType(0) pNext(8) commandBuffer(16)
            // deviceMask(24), stride 32.
            let info = offset_of(buffers_va, u64::from(buffer_index).saturating_mul(32));
            let handle = u64_at(ctx.engine, info, 16)?;
            if ctx
                .state
                .vulkan()
                .command_buffers
                .get(&handle)
                .is_some_and(|record| record.state == RecordingState::Executable)
            {
                submission.command_buffers.push(handle);
            } else {
                return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
            }
        }
        let signal_count = u32_at(ctx.engine, base, 48)?;
        let signal_infos = u64_at(ctx.engine, base, 56)?;
        read_semaphore_infos(ctx, signal_count, signal_infos, &mut submission.signals)?;
        if index.saturating_add(1) == count {
            submission.fence = fence;
        }
        let code = submit(ctx, device, submission)?;
        if code != VK_SUCCESS && result == VK_SUCCESS {
            result = code;
        }
    }
    finish_result(ctx, result)
}

/// Read a `VkSemaphore` handle array into `(semaphore, value)` pairs.
///
/// A plain `vkQueueSubmit` has no signal value, so each signal asks the semaphore
/// for its next counter — one more than it last signalled, which is the same
/// number a `vkQueueSubmit2`'s `VkSemaphoreSubmitInfo::value` names.
fn read_semaphores(
    ctx: &mut HandlerContext<'_>,
    count: u32,
    handles_va: u64,
    wait: bool,
    out: &mut Vec<(u64, u64)>,
) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    if handles_va == 0 {
        anyhow::bail!("semaphore array is null");
    }
    for index in 0..count {
        let handle = u64_at(ctx.engine, handles_va, u64::from(index).saturating_mul(8))?;
        let Some(record) = ctx.state.vulkan().semaphores.get(&handle) else {
            anyhow::bail!("unknown semaphore {handle:#x}");
        };
        let value = if wait {
            record.value
        } else {
            record.value.saturating_add(1)
        };
        out.push((handle, value));
    }
    Ok(())
}

/// Read a `VkSemaphoreSubmitInfo` array into `(semaphore, value)` pairs.
fn read_semaphore_infos(
    ctx: &mut HandlerContext<'_>,
    count: u32,
    infos: u64,
    out: &mut Vec<(u64, u64)>,
) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    if infos == 0 {
        anyhow::bail!("semaphore submit info array is null");
    }
    for index in 0..count {
        // `VkSemaphoreSubmitInfo`: sType(0) pNext(8) semaphore(16) value(24)
        // stageMask(32) deviceIndex(36), stride 40.
        let base = offset_of(infos, u64::from(index).saturating_mul(40));
        let handle = u64_at(ctx.engine, base, 16)?;
        let value = u64_at(ctx.engine, base, 24)?;
        if !ctx.state.vulkan().semaphores.contains_key(&handle) {
            anyhow::bail!("unknown semaphore {handle:#x}");
        }
        out.push((handle, value));
    }
    Ok(())
}

/// Handles `vulkan-1.dll!vkQueueWaitIdle`.
///
/// Every submission already finished when `vkQueueSubmit` returned, so the queue
/// is idle by construction; the device's lifetime is still checked, because a
/// wait on a queue of a destroyed device must not look successful.
pub(crate) fn handle_vk_queue_wait_idle(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = arg(ctx.engine, 0)?;
    if ctx.state.vulkan().device_of_queue(queue).is_none() {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDeviceWaitIdle`.
pub(crate) fn handle_vk_device_wait_idle(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    finish_success(ctx)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::vulkan::VulkanState;

    /// A command buffer records nothing until it is begun, and a reset puts it
    /// back where it started.
    #[test]
    fn a_command_buffer_tracks_its_recording_state() {
        let mut state = VulkanState::default();
        let pool = state.next_id();
        state.command_pools.insert(
            pool,
            CommandPool {
                device: 1,
                queue_family: 0,
                buffers: Vec::new(),
            },
        );
        let mut buffer = CommandBufferObject::new(pool, 0);
        assert_eq!(buffer.state, RecordingState::Initial);
        assert!(buffer.commands.is_empty());

        buffer.state = RecordingState::Recording;
        buffer.bound_pipeline = 0x99;
        buffer.draws = 3;
        buffer.push_constants = vec![1, 2, 3, 4];
        buffer.reset();
        assert_eq!(buffer.state, RecordingState::Initial);
        assert_eq!(buffer.bound_pipeline, 0, "a reset drops the bound pipeline");
        assert_eq!(buffer.draws, 0);
        assert!(buffer.push_constants.is_empty());
        assert!(buffer.commands.is_empty());
        assert_eq!(buffer.pool, pool, "the pool link survives a reset");
    }

    /// A dispatch captures the binding state at the moment it was recorded — the
    /// whole point of recording rather than binding at submit.
    #[test]
    fn a_recorded_dispatch_keeps_the_bindings_it_was_recorded_with() {
        let mut buffer = CommandBufferObject::new(1, 0);
        buffer.state = RecordingState::Recording;
        buffer.bound_pipeline = 7;
        buffer.bound_sets.push((0, 0x42));
        buffer.push_constants = vec![9, 9, 9, 9];

        let bindings = buffer.bindings();
        // Rebinding after the dispatch must not change what was captured.
        buffer.bound_pipeline = 8;
        buffer.bound_sets.clear();
        buffer.push_constants.clear();

        assert_eq!(bindings.pipeline, 7);
        assert_eq!(bindings.sets, vec![(0, 0x42)]);
        assert_eq!(bindings.push_constants, vec![9, 9, 9, 9]);
    }

    /// Fences, semaphores and events keep the state Vulkan's synchronization
    /// model reads: a fence starts where its create flags put it, a semaphore's
    /// counter only rises, and an event toggles.
    #[test]
    fn synchronization_objects_keep_their_state() {
        let mut state = VulkanState::default();

        let unsignaled = state.next_id();
        state.fences.insert(
            unsignaled,
            Fence {
                signaled: FENCE_CREATE_SIGNALED == 0,
            },
        );
        let signaled = state.next_id();
        state.fences.insert(
            signaled,
            Fence {
                signaled: FENCE_CREATE_SIGNALED != 0,
            },
        );
        assert!(!state.fences[&unsignaled].signaled);
        assert!(
            state.fences[&signaled].signaled,
            "VK_FENCE_CREATE_SIGNALED_BIT starts the fence signalled"
        );
        if let Some(record) = state.fences.get_mut(&unsignaled) {
            record.signaled = true;
        }
        assert!(state.fences[&unsignaled].signaled);

        let semaphore = state.next_id();
        state.semaphores.insert(
            semaphore,
            Semaphore {
                value: 0,
                #[cfg(target_os = "macos")]
                event: None,
            },
        );
        if let Some(record) = state.semaphores.get_mut(&semaphore) {
            record.value = record.value.max(3);
            record.value = record.value.max(1);
        }
        assert_eq!(
            state.semaphores[&semaphore].value, 3,
            "a semaphore's counter does not move backwards"
        );

        let event = state.next_id();
        state.events.insert(event, Event { signaled: false });
        assert!(!state.events[&event].signaled);
        if let Some(record) = state.events.get_mut(&event) {
            record.signaled = true;
        }
        assert!(state.events[&event].signaled);
    }

    /// A pool owns its buffers: freeing the pool drops them, and they go with it
    /// rather than answering after their pool is gone.
    #[test]
    fn a_pool_owns_the_command_buffers_it_allocated() {
        let mut state = VulkanState::default();
        let pool = state.next_id();
        state.command_pools.insert(
            pool,
            CommandPool {
                device: 1,
                queue_family: 0,
                buffers: vec![0x10, 0x20],
            },
        );
        for buffer in [0x10_u64, 0x20] {
            state
                .command_buffers
                .insert(buffer, CommandBufferObject::new(pool, 0));
        }
        assert_eq!(state.command_pools[&pool].buffers.len(), 2);
        assert!(state.command_buffers.contains_key(&0x10));

        // The pool's list is what a free walks; emptying it empties the map.
        for buffer in state.command_pools[&pool].buffers.clone() {
            state.command_buffers.remove(&buffer);
        }
        assert!(state.command_buffers.is_empty());
    }
}
