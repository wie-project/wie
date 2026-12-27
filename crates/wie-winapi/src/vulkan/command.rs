//! Command pools, command buffers and what a guest records in them.
//!
//! Recording keeps what was asked; [`super::encode`] turns it into Metal
//! commands when the buffer is submitted, which is when every object it names
//! must exist.

use std::collections::VecDeque;

use anyhow::Result;

use super::graphics::viewport;
use super::pass::{PassBegin, Rect, read_begin, read_rendering};
use super::{
    Fields, HandlerContext, VK_ERROR_OUT_OF_HOST_MEMORY, WinApiHandlerResult,
    allocate_dispatchable, arg, bytes_at, finish_result, finish_success, finish_with_id, offset_of,
    release_dispatchable, u32_arg, u64_at, write_u64,
};

/// One region of `vkCmdCopyBufferToImage` and of its inverse.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BufferImageRegion {
    pub(crate) offset: u64,
    /// In texels, 0 when the buffer has no gap.
    pub(crate) row_length: u32,
    pub(crate) image_height: u32,
    pub(crate) image: Layers,
    pub(crate) origin: [u32; 3],
    pub(crate) size: [u32; 3],
}

/// `VkImageSubresourceLayers`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Layers {
    pub(crate) aspects: u32,
    pub(crate) mip: u32,
    pub(crate) layer: u32,
    pub(crate) layers: u32,
}

/// One `VkImageCopy`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageRegion {
    pub(crate) src: Layers,
    pub(crate) src_origin: [u32; 3],
    pub(crate) dst: Layers,
    pub(crate) dst_origin: [u32; 3],
    pub(crate) size: [u32; 3],
}

/// One `VkImageBlit`: a box is two corners, the first past the second when the
/// picture is flipped.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlitRegion {
    pub(crate) src: Layers,
    pub(crate) src_box: [[i32; 3]; 2],
    pub(crate) dst: Layers,
    pub(crate) dst_box: [[i32; 3]; 2],
}

/// One `VkClearAttachment`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClearAttachment {
    pub(crate) aspects: u32,
    pub(crate) color: u32,
    pub(crate) value: [u8; 16],
}

/// Which stencil value a `vkCmdSetStencil*` gives.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StencilField {
    CompareMask,
    WriteMask,
    Reference,
}

/// One set bound by `vkCmdBindDescriptorSets`, with its own dynamic offsets.
#[derive(Debug, Clone, Default)]
pub(crate) struct BoundSet {
    pub(crate) set: u64,
    pub(crate) offsets: Vec<u32>,
}

/// One recorded command. Objects are named by handle.
#[derive(Debug, Clone)]
pub(crate) enum Command {
    BindPipeline(u64),
    BindSets {
        compute: bool,
        first: usize,
        sets: Vec<BoundSet>,
    },
    PushConstants {
        offset: usize,
        data: Vec<u8>,
    },
    Viewport([f32; 6]),
    Scissor(Rect),
    /// Constant, clamp, slope.
    DepthBias([f32; 3]),
    BlendConstants([f32; 4]),
    Stencil {
        field: StencilField,
        faces: u32,
        value: u32,
    },
    VertexBuffers {
        first: usize,
        buffers: Vec<(u64, u64)>,
    },
    IndexBuffer {
        buffer: u64,
        offset: u64,
        wide: bool,
    },
    Draw {
        vertices: u32,
        instances: u32,
        first_vertex: u32,
        first_instance: u32,
    },
    DrawIndexed {
        indices: u32,
        instances: u32,
        first_index: u32,
        base_vertex: i32,
        first_instance: u32,
    },
    DrawIndirect {
        buffer: u64,
        offset: u64,
        draws: u32,
        stride: u32,
        indexed: bool,
    },
    Dispatch([u32; 3]),
    DispatchIndirect {
        buffer: u64,
        offset: u64,
    },
    BeginPass(Box<PassBegin>),
    EndPass,
    ClearAttachments {
        attachments: Vec<ClearAttachment>,
        areas: Vec<Rect>,
    },
    CopyBuffer {
        src: u64,
        dst: u64,
        /// Source offset, destination offset, size.
        regions: Vec<[u64; 3]>,
    },
    FillBuffer {
        buffer: u64,
        offset: u64,
        size: u64,
        value: u32,
    },
    UpdateBuffer {
        buffer: u64,
        offset: u64,
        data: Vec<u8>,
    },
    CopyBufferImage {
        buffer: u64,
        image: u64,
        to_image: bool,
        regions: Vec<BufferImageRegion>,
    },
    CopyImage {
        src: u64,
        dst: u64,
        regions: Vec<ImageRegion>,
    },
    BlitImage {
        src: u64,
        dst: u64,
        linear: bool,
        regions: Vec<BlitRegion>,
    },
    ClearImage {
        image: u64,
        value: [u8; 16],
        ranges: Vec<super::image::SubresourceRange>,
    },
    BeginQuery {
        pool: u64,
        query: u32,
    },
    EndQuery,
    ResetQueries {
        pool: u64,
        first: u32,
        count: u32,
    },
    WriteTimestamp {
        pool: u64,
        query: u32,
    },
    CopyQueryResults {
        request: super::query::Request,
        buffer: u64,
        offset: u64,
    },
    SetEvent {
        event: u64,
        set: bool,
    },
    Execute(Vec<u64>),
}

/// One `VkCommandPool`: its buffers.
#[derive(Debug, Default)]
pub(crate) struct CommandPool {
    buffers: Vec<u64>,
}

/// One `VkCommandBuffer`.
#[derive(Debug, Default)]
pub(crate) struct CommandBufferObject {
    pub(crate) commands: Vec<Command>,
    /// The subpasses `vkCmdNextSubpass` has still to begin.
    subpasses: VecDeque<PassBegin>,
}

impl CommandBufferObject {
    fn reset(&mut self) {
        self.commands.clear();
        self.subpasses.clear();
    }
}

// ── Pools and buffers ──────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateCommandPool`.
pub(crate) fn handle_vk_create_command_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 3)?;
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.command_pools.insert(id, CommandPool::default());
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkDestroyCommandPool`.
pub(crate) fn handle_vk_destroy_command_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let pool = arg(ctx.engine, 1)?;
    if let Some(pool) = ctx.state.vulkan().command_pools.remove(&pool) {
        for buffer in pool.buffers {
            free_buffer(ctx, buffer);
        }
    }
    finish_success(ctx)
}

fn free_buffer(ctx: &mut HandlerContext<'_>, buffer: u64) {
    if ctx.state.vulkan().command_buffers.remove(&buffer).is_some() {
        release_dispatchable(ctx.engine, &ctx.heap, buffer);
    }
}

/// Handles `vulkan-1.dll!vkResetCommandPool`.
pub(crate) fn handle_vk_reset_command_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let pool = arg(ctx.engine, 1)?;
    let state = ctx.state.vulkan();
    if let Some(pool) = state.command_pools.get(&pool) {
        for buffer in &pool.buffers {
            if let Some(buffer) = state.command_buffers.get_mut(buffer) {
                buffer.reset();
            }
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkAllocateCommandBuffers`.
pub(crate) fn handle_vk_allocate_command_buffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let info = Fields::<32>::read(ctx.engine, info)?;
    let (pool, count) = (info.u64(16), info.u32(28));
    for index in 0..u64::from(count) {
        let handle = allocate_dispatchable(ctx.engine, &ctx.heap)?;
        if handle == 0 {
            return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
        }
        let state = ctx.state.vulkan();
        state
            .command_buffers
            .insert(handle, CommandBufferObject::default());
        if let Some(pool) = state.command_pools.get_mut(&pool) {
            pool.buffers.push(handle);
        }
        write_u64(ctx.engine, offset_of(out, index * 8), handle)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkFreeCommandBuffers`.
pub(crate) fn handle_vk_free_command_buffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (pool, count, list) = (arg(ctx.engine, 1)?, u32_arg(ctx, 2)?, arg(ctx.engine, 3)?);
    for index in 0..u64::from(count) {
        let buffer = u64_at(ctx.engine, list, index * 8)?;
        if let Some(pool) = ctx.state.vulkan().command_pools.get_mut(&pool) {
            pool.buffers.retain(|kept| *kept != buffer);
        }
        free_buffer(ctx, buffer);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkBeginCommandBuffer` and `vkResetCommandBuffer`.
pub(crate) fn handle_vk_begin_command_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let buffer = arg(ctx.engine, 0)?;
    if let Some(buffer) = ctx.state.vulkan().command_buffers.get_mut(&buffer) {
        buffer.reset();
    }
    finish_success(ctx)
}

// ── Recording ──────────────────────────────────────────────────────────────

/// Add a command to the buffer that is the first argument.
fn record(ctx: &mut HandlerContext<'_>, command: Command) -> Result<WinApiHandlerResult> {
    let buffer = arg(ctx.engine, 0)?;
    if let Some(buffer) = ctx.state.vulkan().command_buffers.get_mut(&buffer) {
        buffer.commands.push(command);
    }
    finish_success(ctx)
}

/// Read an array of structs of `N` bytes, each through `read`.
fn read_array<const N: usize, T>(
    ctx: &mut HandlerContext<'_>,
    count: u32,
    list: u64,
    read: impl Fn(&Fields<N>) -> T,
) -> Result<Vec<T>> {
    let size = u64::try_from(N).unwrap_or(0);
    let mut items = Vec::new();
    for index in 0..u64::from(count) {
        let entry = Fields::<N>::read(ctx.engine, offset_of(list, index * size))?;
        items.push(read(&entry));
    }
    Ok(items)
}

fn float_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<f32> {
    crate::opengl32::read_xmm_f32(ctx.engine, index)
}

/// Handles `vulkan-1.dll!vkCmdBindPipeline`.
pub(crate) fn handle_vk_cmd_bind_pipeline(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let pipeline = arg(ctx.engine, 2)?;
    record(ctx, Command::BindPipeline(pipeline))
}

/// Handles `vulkan-1.dll!vkCmdBindDescriptorSets`.
pub(crate) fn handle_vk_cmd_bind_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let compute = u32_arg(ctx, 1)? == 1;
    let (first, count, list) = (u32_arg(ctx, 3)?, u32_arg(ctx, 4)?, arg(ctx.engine, 5)?);
    let (offset_count, offsets) = (u32_arg(ctx, 6)?, arg(ctx.engine, 7)?);
    let offsets = read_array::<4, _>(ctx, offset_count, offsets, |entry| entry.u32(0))?;
    let mut offsets = offsets.into_iter();
    let mut sets = Vec::new();
    for set in read_array::<8, _>(ctx, count, list, |entry| entry.u64(0))? {
        // The offsets of every set follow each other.
        let record = ctx.state.vulkan().descriptor_sets.get(&set);
        let own = record.map_or(0, |set| set.layout.dynamic_offsets);
        let own = usize::try_from(own).unwrap_or(0);
        sets.push(BoundSet {
            set,
            offsets: offsets.by_ref().take(own).collect(),
        });
    }
    let first = usize::try_from(first)?;
    record(
        ctx,
        Command::BindSets {
            compute,
            first,
            sets,
        },
    )
}

/// Handles `vulkan-1.dll!vkCmdPushConstants`.
pub(crate) fn handle_vk_cmd_push_constants(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (offset, size, values) = (u32_arg(ctx, 3)?, u32_arg(ctx, 4)?, arg(ctx.engine, 5)?);
    let size = size.min(super::MAX_PUSH_CONSTANTS);
    let data = bytes_at(ctx.engine, values, 0, usize::try_from(size)?)?;
    let offset = usize::try_from(offset)?;
    record(ctx, Command::PushConstants { offset, data })
}

/// Handles `vulkan-1.dll!vkCmdSetViewport`. There is one viewport.
pub(crate) fn handle_vk_cmd_set_viewport(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let list = arg(ctx.engine, 3)?;
    if u32_arg(ctx, 1)? != 0 {
        return finish_success(ctx);
    }
    let fields = Fields::<24>::read(ctx.engine, list)?;
    record(ctx, Command::Viewport(viewport(&fields)))
}

/// Handles `vulkan-1.dll!vkCmdSetScissor`.
pub(crate) fn handle_vk_cmd_set_scissor(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let list = arg(ctx.engine, 3)?;
    if u32_arg(ctx, 1)? != 0 {
        return finish_success(ctx);
    }
    let area = Fields::<16>::read(ctx.engine, list)?.rect(0);
    record(ctx, Command::Scissor(area))
}

/// Handles `vulkan-1.dll!vkCmdSetDepthBias`.
pub(crate) fn handle_vk_cmd_set_depth_bias(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let bias = [float_arg(ctx, 1)?, float_arg(ctx, 2)?, float_arg(ctx, 3)?];
    record(ctx, Command::DepthBias(bias))
}

/// Handles `vulkan-1.dll!vkCmdSetBlendConstants`.
pub(crate) fn handle_vk_cmd_set_blend_constants(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let values = arg(ctx.engine, 1)?;
    let values = Fields::<16>::read(ctx.engine, values)?;
    let values = [values.f32(0), values.f32(4), values.f32(8), values.f32(12)];
    record(ctx, Command::BlendConstants(values))
}

fn set_stencil(ctx: &mut HandlerContext<'_>, field: StencilField) -> Result<WinApiHandlerResult> {
    let (faces, value) = (u32_arg(ctx, 1)?, u32_arg(ctx, 2)?);
    record(
        ctx,
        Command::Stencil {
            field,
            faces,
            value,
        },
    )
}

/// Handles `vulkan-1.dll!vkCmdSetStencilCompareMask`.
pub(crate) fn handle_vk_cmd_set_stencil_compare_mask(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    set_stencil(ctx, StencilField::CompareMask)
}

/// Handles `vulkan-1.dll!vkCmdSetStencilWriteMask`.
pub(crate) fn handle_vk_cmd_set_stencil_write_mask(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    set_stencil(ctx, StencilField::WriteMask)
}

/// Handles `vulkan-1.dll!vkCmdSetStencilReference`.
pub(crate) fn handle_vk_cmd_set_stencil_reference(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    set_stencil(ctx, StencilField::Reference)
}

/// Handles `vulkan-1.dll!vkCmdBindVertexBuffers`.
pub(crate) fn handle_vk_cmd_bind_vertex_buffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (first, count) = (u32_arg(ctx, 1)?, u32_arg(ctx, 2)?);
    let (list, offsets) = (arg(ctx.engine, 3)?, arg(ctx.engine, 4)?);
    let list = read_array::<8, _>(ctx, count, list, |entry| entry.u64(0))?;
    let offsets = read_array::<8, _>(ctx, count, offsets, |entry| entry.u64(0))?;
    let buffers = list.into_iter().zip(offsets).collect();
    let first = usize::try_from(first)?;
    record(ctx, Command::VertexBuffers { first, buffers })
}

/// Handles `vulkan-1.dll!vkCmdBindIndexBuffer`.
pub(crate) fn handle_vk_cmd_bind_index_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (buffer, offset) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let wide = u32_arg(ctx, 3)? == 1;
    record(
        ctx,
        Command::IndexBuffer {
            buffer,
            offset,
            wide,
        },
    )
}

/// Handles `vulkan-1.dll!vkCmdDraw`.
pub(crate) fn handle_vk_cmd_draw(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let command = Command::Draw {
        vertices: u32_arg(ctx, 1)?,
        instances: u32_arg(ctx, 2)?,
        first_vertex: u32_arg(ctx, 3)?,
        first_instance: u32_arg(ctx, 4)?,
    };
    record(ctx, command)
}

/// Handles `vulkan-1.dll!vkCmdDrawIndexed`.
pub(crate) fn handle_vk_cmd_draw_indexed(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command = Command::DrawIndexed {
        indices: u32_arg(ctx, 1)?,
        instances: u32_arg(ctx, 2)?,
        first_index: u32_arg(ctx, 3)?,
        base_vertex: u32_arg(ctx, 4)?.cast_signed(),
        first_instance: u32_arg(ctx, 5)?,
    };
    record(ctx, command)
}

fn draw_indirect(ctx: &mut HandlerContext<'_>, indexed: bool) -> Result<WinApiHandlerResult> {
    let command = Command::DrawIndirect {
        buffer: arg(ctx.engine, 1)?,
        offset: arg(ctx.engine, 2)?,
        draws: u32_arg(ctx, 3)?,
        stride: u32_arg(ctx, 4)?,
        indexed,
    };
    record(ctx, command)
}

/// Handles `vulkan-1.dll!vkCmdDrawIndirect`.
pub(crate) fn handle_vk_cmd_draw_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    draw_indirect(ctx, false)
}

/// Handles `vulkan-1.dll!vkCmdDrawIndexedIndirect`.
pub(crate) fn handle_vk_cmd_draw_indexed_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    draw_indirect(ctx, true)
}

/// Handles `vulkan-1.dll!vkCmdDispatch`.
pub(crate) fn handle_vk_cmd_dispatch(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let groups = [u32_arg(ctx, 1)?, u32_arg(ctx, 2)?, u32_arg(ctx, 3)?];
    record(ctx, Command::Dispatch(groups))
}

/// Handles `vulkan-1.dll!vkCmdDispatchIndirect`.
pub(crate) fn handle_vk_cmd_dispatch_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (buffer, offset) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    record(ctx, Command::DispatchIndirect { buffer, offset })
}

// ── Passes ─────────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCmdBeginRenderPass` and its second version.
pub(crate) fn handle_vk_cmd_begin_render_pass(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (buffer, info) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let mut passes = VecDeque::from(read_begin(ctx, info)?);
    let first = passes.pop_front().unwrap_or_default();
    if let Some(buffer) = ctx.state.vulkan().command_buffers.get_mut(&buffer) {
        buffer.subpasses = passes;
    }
    record(ctx, Command::BeginPass(Box::new(first)))
}

/// Handles `vulkan-1.dll!vkCmdNextSubpass` and its second version.
pub(crate) fn handle_vk_cmd_next_subpass(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let buffer = arg(ctx.engine, 0)?;
    if let Some(buffer) = ctx.state.vulkan().command_buffers.get_mut(&buffer) {
        let next = buffer.subpasses.pop_front().unwrap_or_default();
        buffer.commands.push(Command::EndPass);
        buffer.commands.push(Command::BeginPass(Box::new(next)));
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdBeginRendering`.
pub(crate) fn handle_vk_cmd_begin_rendering(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let info = arg(ctx.engine, 1)?;
    let pass = read_rendering(ctx, info)?;
    record(ctx, Command::BeginPass(Box::new(pass)))
}

/// Handles `vulkan-1.dll!vkCmdEndRenderPass`, `vkCmdEndRenderPass2` and
/// `vkCmdEndRendering`.
pub(crate) fn handle_vk_cmd_end_pass(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    record(ctx, Command::EndPass)
}

/// Handles `vulkan-1.dll!vkCmdClearAttachments`.
pub(crate) fn handle_vk_cmd_clear_attachments(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, list) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    let (area_count, area_list) = (u32_arg(ctx, 3)?, arg(ctx.engine, 4)?);
    let attachments = read_array::<24, _>(ctx, count, list, |entry| ClearAttachment {
        aspects: entry.u32(0),
        color: entry.u32(4),
        value: entry.sub(8),
    })?;
    let areas = read_array::<24, _>(ctx, area_count, area_list, |entry| entry.rect(0))?;
    record(ctx, Command::ClearAttachments { attachments, areas })
}

// ── Copies ─────────────────────────────────────────────────────────────────

fn layers<const N: usize>(entry: &Fields<N>, base: usize) -> Layers {
    Layers {
        aspects: entry.u32(base),
        mip: entry.u32(base + 4),
        layer: entry.u32(base + 8),
        layers: entry.u32(base + 12),
    }
}

fn triple<const N: usize>(entry: &Fields<N>, base: usize) -> [u32; 3] {
    [entry.u32(base), entry.u32(base + 4), entry.u32(base + 8)]
}

/// Handles `vulkan-1.dll!vkCmdCopyBuffer`.
pub(crate) fn handle_vk_cmd_copy_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (src, dst) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let (count, list) = (u32_arg(ctx, 3)?, arg(ctx.engine, 4)?);
    let regions = read_array::<24, _>(ctx, count, list, |entry| {
        [entry.u64(0), entry.u64(8), entry.u64(16)]
    })?;
    record(ctx, Command::CopyBuffer { src, dst, regions })
}

/// Handles `vulkan-1.dll!vkCmdFillBuffer`.
pub(crate) fn handle_vk_cmd_fill_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command = Command::FillBuffer {
        buffer: arg(ctx.engine, 1)?,
        offset: arg(ctx.engine, 2)?,
        size: arg(ctx.engine, 3)?,
        value: u32_arg(ctx, 4)?,
    };
    record(ctx, command)
}

/// Handles `vulkan-1.dll!vkCmdUpdateBuffer`.
pub(crate) fn handle_vk_cmd_update_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// The specification's limit.
    const LARGEST: u64 = 65_536;
    let (buffer, offset) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let (size, values) = (arg(ctx.engine, 3)?, arg(ctx.engine, 4)?);
    let size = usize::try_from(size.min(LARGEST))?;
    let data = bytes_at(ctx.engine, values, 0, size)?;
    record(
        ctx,
        Command::UpdateBuffer {
            buffer,
            offset,
            data,
        },
    )
}

fn read_buffer_image(
    ctx: &mut HandlerContext<'_>,
    count: u32,
    list: u64,
) -> Result<Vec<BufferImageRegion>> {
    read_array::<56, _>(ctx, count, list, |entry| BufferImageRegion {
        offset: entry.u64(0),
        row_length: entry.u32(8),
        image_height: entry.u32(12),
        image: layers(entry, 16),
        origin: triple(entry, 32),
        size: triple(entry, 44),
    })
}

/// Handles `vulkan-1.dll!vkCmdCopyBufferToImage`.
pub(crate) fn handle_vk_cmd_copy_buffer_to_image(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (buffer, image) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let (count, list) = (u32_arg(ctx, 4)?, arg(ctx.engine, 5)?);
    let regions = read_buffer_image(ctx, count, list)?;
    record(
        ctx,
        Command::CopyBufferImage {
            buffer,
            image,
            to_image: true,
            regions,
        },
    )
}

/// Handles `vulkan-1.dll!vkCmdCopyImageToBuffer`.
pub(crate) fn handle_vk_cmd_copy_image_to_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (image, buffer) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let (count, list) = (u32_arg(ctx, 4)?, arg(ctx.engine, 5)?);
    let regions = read_buffer_image(ctx, count, list)?;
    record(
        ctx,
        Command::CopyBufferImage {
            buffer,
            image,
            to_image: false,
            regions,
        },
    )
}

/// Handles `vulkan-1.dll!vkCmdCopyImage` and `vkCmdResolveImage`, which differ
/// in the samples of their source.
pub(crate) fn handle_vk_cmd_copy_image(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (src, dst) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let (count, list) = (u32_arg(ctx, 5)?, arg(ctx.engine, 6)?);
    let regions = read_array::<68, _>(ctx, count, list, |entry| ImageRegion {
        src: layers(entry, 0),
        src_origin: triple(entry, 16),
        dst: layers(entry, 28),
        dst_origin: triple(entry, 44),
        size: triple(entry, 56),
    })?;
    record(ctx, Command::CopyImage { src, dst, regions })
}

/// Handles `vulkan-1.dll!vkCmdBlitImage`.
pub(crate) fn handle_vk_cmd_blit_image(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (src, dst) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let (count, list) = (u32_arg(ctx, 5)?, arg(ctx.engine, 6)?);
    let linear = u32_arg(ctx, 7)? == 1;
    let corner = |entry: &Fields<80>, base| triple(entry, base).map(u32::cast_signed);
    let regions = read_array::<80, _>(ctx, count, list, |entry| BlitRegion {
        src: layers(entry, 0),
        src_box: [corner(entry, 16), corner(entry, 28)],
        dst: layers(entry, 40),
        dst_box: [corner(entry, 56), corner(entry, 68)],
    })?;
    record(
        ctx,
        Command::BlitImage {
            src,
            dst,
            linear,
            regions,
        },
    )
}

/// Handles `vulkan-1.dll!vkCmdClearColorImage` and
/// `vkCmdClearDepthStencilImage`, which take the same arguments.
pub(crate) fn handle_vk_cmd_clear_image(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (image, value) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let (count, list) = (u32_arg(ctx, 4)?, arg(ctx.engine, 5)?);
    let ranges = read_array::<20, _>(ctx, count, list, |entry| super::image::SubresourceRange {
        aspects: entry.u32(0),
        mip: entry.u32(4),
        mips: entry.u32(8),
        layer: entry.u32(12),
        layers: entry.u32(16),
    })?;
    // A `VkClearDepthStencilValue` is 8 bytes, a colour 16.
    let depth = ranges.first().is_some_and(|range| range.aspects != 1);
    let mut bytes = [0_u8; 16];
    let read = bytes_at(ctx.engine, value, 0, if depth { 8 } else { 16 })?;
    for (byte, value) in bytes.iter_mut().zip(read) {
        *byte = value;
    }
    record(
        ctx,
        Command::ClearImage {
            image,
            value: bytes,
            ranges,
        },
    )
}

// ── Queries, events, secondary buffers ─────────────────────────────────────

/// Handles `vulkan-1.dll!vkCmdBeginQuery`.
pub(crate) fn handle_vk_cmd_begin_query(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (pool, query) = (arg(ctx.engine, 1)?, u32_arg(ctx, 2)?);
    record(ctx, Command::BeginQuery { pool, query })
}

/// Handles `vulkan-1.dll!vkCmdEndQuery`. One query is active at a time, because
/// every pool a program can make counts the same thing.
pub(crate) fn handle_vk_cmd_end_query(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    record(ctx, Command::EndQuery)
}

/// Handles `vulkan-1.dll!vkCmdResetQueryPool`.
pub(crate) fn handle_vk_cmd_reset_query_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command = Command::ResetQueries {
        pool: arg(ctx.engine, 1)?,
        first: u32_arg(ctx, 2)?,
        count: u32_arg(ctx, 3)?,
    };
    record(ctx, command)
}

/// Handles `vulkan-1.dll!vkCmdWriteTimestamp`.
pub(crate) fn handle_vk_cmd_write_timestamp(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (pool, query) = (arg(ctx.engine, 2)?, u32_arg(ctx, 3)?);
    record(ctx, Command::WriteTimestamp { pool, query })
}

/// Handles `vulkan-1.dll!vkCmdCopyQueryPoolResults`.
pub(crate) fn handle_vk_cmd_copy_query_pool_results(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let request = super::query::Request {
        pool: arg(ctx.engine, 1)?,
        first: u32_arg(ctx, 2)?,
        count: u32_arg(ctx, 3)?,
        stride: arg(ctx.engine, 6)?,
        flags: u32_arg(ctx, 7)?,
    };
    let (buffer, offset) = (arg(ctx.engine, 4)?, arg(ctx.engine, 5)?);
    record(
        ctx,
        Command::CopyQueryResults {
            request,
            buffer,
            offset,
        },
    )
}

/// Handles `vulkan-1.dll!vkCmdSetEvent` and `vkCmdSetEvent2`.
pub(crate) fn handle_vk_cmd_set_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let event = arg(ctx.engine, 1)?;
    record(ctx, Command::SetEvent { event, set: true })
}

/// Handles `vulkan-1.dll!vkCmdResetEvent` and `vkCmdResetEvent2`.
pub(crate) fn handle_vk_cmd_reset_event(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let event = arg(ctx.engine, 1)?;
    record(ctx, Command::SetEvent { event, set: false })
}

/// Handles `vulkan-1.dll!vkCmdExecuteCommands`.
pub(crate) fn handle_vk_cmd_execute_commands(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, list) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    let buffers = read_array::<8, _>(ctx, count, list, |entry| entry.u64(0))?;
    record(ctx, Command::Execute(buffers))
}
