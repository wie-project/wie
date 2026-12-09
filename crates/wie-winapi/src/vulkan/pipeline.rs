//! Descriptor sets, pipeline layouts, render passes, framebuffers, and compute
//! and graphics pipelines.
//!
//! # A render pass is what resolves a draw's attachments
//!
//! Subpass zero's colour and depth attachment references, and each
//! attachment's load and store operation, are recorded here; [`super::graphics`]
//! reads them when it opens the Metal pass a scope draws into, which is why the
//! create infos are parsed field by field rather than validated and dropped.
//!
//! # Compute pipelines are real
//!
//! `vkCreateComputePipelines` takes the [`ShaderModule`]'s compiled
//! `safe_metal::library::Library`, looks up the entry point the SPIR-V module
//! translated to, and builds a
//! [`safe_metal::compute::ComputePipeline`]. A shader that Metal refuses is
//! `VK_ERROR_INVALID_SHADER_NV`, which is the code Vulkan reserves for "the
//! shader stage is not valid", rather than a silent success a guest would only
//! notice as a black frame.
#![expect(
    dead_code,
    reason = "Vulkan create-info records: see the Recorded state note above"
)]

use std::fmt;

use super::memory::is_supported_format;
use super::shader::{BindingKind, BindingSlot};
use super::{
    DispatchableKind, HandlerContext, VK_ERROR_INITIALIZATION_FAILED, VK_ERROR_OUT_OF_HOST_MEMORY,
    VK_INCOMPLETE, VK_SUCCESS, WinApiHandlerResult, arg, bytes_at, finish_result, finish_success,
    offset_of, u32_at, u64_at,
};
use anyhow::Result;

/// `VK_ERROR_INVALID_SHADER_NV`: the shader stage could not be built.
pub(crate) const VK_ERROR_INVALID_SHADER_NV: i32 = -1_000_012_000;

/// `VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER`.
const VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER: u32 = 6;
/// `VK_DESCRIPTOR_TYPE_STORAGE_BUFFER`.
const VK_DESCRIPTOR_TYPE_STORAGE_BUFFER: u32 = 7;
/// `VK_DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC`.
const VK_DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC: u32 = 9;

/// One `VkDescriptorSetLayoutBinding`, flattened to what this host validates.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LayoutBinding {
    /// The binding number.
    pub(crate) binding: u32,
    /// `VkDescriptorType`.
    pub(crate) descriptor_type: u32,
    /// `descriptorCount`: arrays are recorded, and each element is written
    /// separately by `vkUpdateDescriptorSets`.
    pub(crate) descriptor_count: u32,
}

impl LayoutBinding {
    /// Whether the layout declares this binding as a buffer.
    pub(crate) const fn is_buffer(self) -> bool {
        matches!(
            self.descriptor_type,
            VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER
                | VK_DESCRIPTOR_TYPE_STORAGE_BUFFER
                | VK_DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC
        )
    }
}

/// One `VkDescriptorSetLayout`.
#[derive(Debug)]
pub(crate) struct DescriptorSetLayout {
    /// The bindings, in the order the guest declared them.
    pub(crate) bindings: Vec<LayoutBinding>,
}

/// One `VkPipelineLayout`.
#[derive(Debug)]
pub(crate) struct PipelineLayout {
    /// The descriptor set layouts, indexed by set number.
    pub(crate) set_layouts: Vec<u64>,
    /// The largest push-constant block any stage declares.
    pub(crate) push_constant_size: u32,
}

/// One `VkDescriptorPool`.
#[derive(Debug)]
pub(crate) struct DescriptorPool {
    /// `maxSets`, from the create info.
    pub(crate) max_sets: u32,
    /// The set layouts already allocated from this pool.
    pub(crate) allocated: Vec<u64>,
}

/// One written `VkDescriptorSet` binding.
///
/// Every field is recorded whatever the type: a `VK_DESCRIPTOR_TYPE_SAMPLER`
/// write fills `sampler` and leaves `buffer` zero, and the shader module's own
/// [`BindingSlot`] decides which of them a dispatch actually binds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DescriptorBinding {
    /// The binding number inside the set.
    pub(crate) binding: u32,
    /// The `VkBuffer`, for a buffer descriptor.
    pub(crate) buffer: u64,
    /// The range's byte offset inside that buffer.
    pub(crate) offset: u64,
    /// The range's length in bytes.
    pub(crate) range: u64,
    /// The `VkImageView`, for an image or combined-image-sampler descriptor.
    pub(crate) image_view: u64,
    /// The `VkSampler`, for a sampler or combined-image-sampler descriptor.
    pub(crate) sampler: u64,
}

/// One `VkDescriptorSet`.
#[derive(Debug)]
pub(crate) struct DescriptorSet {
    /// The layout it was allocated from.
    pub(crate) layout: u64,
    /// The pool it came from, so a reset can free it.
    pub(crate) pool: u64,
    /// What has been written into it.
    pub(crate) bindings: Vec<DescriptorBinding>,
}

impl DescriptorSet {
    /// The binding `binding` currently holds.
    pub(crate) fn get(&self, binding: u32) -> Option<&DescriptorBinding> {
        self.bindings.iter().find(|entry| entry.binding == binding)
    }
}

/// One `VkRenderPass`.
#[derive(Debug)]
pub(crate) struct RenderPass {
    /// Each attachment's `VkFormat`.
    pub(crate) attachment_formats: Vec<u32>,
    /// Each attachment's `VkAttachmentLoadOp`: 0 load, 1 clear, 2 don't care.
    pub(crate) load_ops: Vec<u32>,
    /// Each attachment's `VkAttachmentStoreOp`: 0 store, 1 don't care.
    pub(crate) store_ops: Vec<u32>,
    /// The colour attachment indices subpass zero references, in order.
    pub(crate) color_refs: Vec<u32>,
    /// The depth (and stencil) attachment index subpass zero references.
    pub(crate) depth_ref: Option<u32>,
    /// How many subpasses were declared.
    pub(crate) subpasses: u32,
}

impl RenderPass {
    /// The load operation of `attachment`, when the pass declared that index.
    pub(crate) fn load_op(&self, attachment: u32) -> Option<u32> {
        self.load_ops
            .get(usize::try_from(attachment).unwrap_or(usize::MAX))
            .copied()
    }

    /// The store operation of `attachment`, when the pass declared that index.
    pub(crate) fn store_op(&self, attachment: u32) -> Option<u32> {
        self.store_ops
            .get(usize::try_from(attachment).unwrap_or(usize::MAX))
            .copied()
    }

    /// The formats of the colour attachments subpass zero draws into.
    ///
    /// A graphics pipeline built against this pass needs exactly these, in this
    /// order, because that is the order Metal binds its colour attachment
    /// state in.
    pub(crate) fn color_formats(&self) -> Vec<u32> {
        self.color_refs
            .iter()
            .filter_map(|reference| {
                self.attachment_formats
                    .get(usize::try_from(*reference).unwrap_or(usize::MAX))
                    .copied()
            })
            .collect()
    }

    /// The format of the depth attachment subpass zero references.
    pub(crate) fn depth_format(&self) -> Option<u32> {
        self.depth_ref.and_then(|reference| {
            self.attachment_formats
                .get(usize::try_from(reference).unwrap_or(usize::MAX))
                .copied()
        })
    }
}

/// One `VkFramebuffer`.
#[derive(Debug)]
pub(crate) struct Framebuffer {
    /// The render pass it was created for.
    pub(crate) render_pass: u64,
    /// The `VkImageView` per attachment.
    pub(crate) attachments: Vec<u64>,
    /// Width, in pixels.
    pub(crate) width: u32,
    /// Height, in pixels.
    pub(crate) height: u32,
    /// Array layers.
    pub(crate) layers: u32,
}

/// One `VkPipelineCache`.
///
/// Holds the bytes a guest handed it and nothing else: Metal has no
/// `VkPipelineCache` equivalent that survives a process, so
/// `vkGetPipelineCacheData` answers with what was stored and a guest that
/// persists it round-trips its own bytes.
#[derive(Debug)]
pub(crate) struct PipelineCache {
    /// The blob passed at creation and merged in since.
    pub(crate) data: Vec<u8>,
}

/// What kind of pipeline a [`PipelineObject`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipelineKind {
    /// A compute pipeline: lowered to Metal on dispatch.
    Compute,
    /// A graphics pipeline: rasterised when a scope binds it.
    Graphics,
}

/// One `VkPipeline`.
pub(crate) struct PipelineObject {
    /// The pipeline layout it was created with.
    pub(crate) layout: u64,
    /// The `VkShaderModule` its stages came from.
    pub(crate) shader: u64,
    /// The entry point, by its SPIR-V name.
    pub(crate) entry_point: String,
    /// Compute or graphics.
    pub(crate) kind: PipelineKind,
    /// The descriptor mapping copied from the shader module, so a dispatch can
    /// resolve `(set, binding)` without the module still being alive.
    pub(crate) bindings: Vec<BindingSlot>,
    /// Whether the shader reads a push-constant block.
    pub(crate) has_push_constants: bool,
    /// The push-constant block size, from the pipeline layout.
    pub(crate) push_constant_size: u32,
    /// The compute entry point's workgroup size, from the SPIR-V `LocalSize`.
    pub(crate) workgroup_size: [u32; 3],
    /// The compiled kernel, when this is a compute pipeline on a host with a GPU.
    #[cfg(target_os = "macos")]
    pub(crate) compute: Option<safe_metal::compute::ComputePipeline>,
    /// The compiled render state, when this is a graphics pipeline on a host
    /// with a GPU and Metal could build it.
    #[cfg(target_os = "macos")]
    pub(crate) graphics: Option<super::graphics::GraphicsPipeline>,
}

impl fmt::Debug for PipelineObject {
    /// Names what the pipeline is rather than its Metal handle, which
    /// `ComputePipeline` does not even expose.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipelineObject")
            .field("kind", &self.kind)
            .field("entry_point", &self.entry_point)
            .field("layout", &self.layout)
            .field("shader", &self.shader)
            .field("bindings", &self.bindings.len())
            .finish_non_exhaustive()
    }
}

impl PipelineObject {
    /// The Metal slot `(set, binding)` maps to, restricted to one kind.
    pub(crate) fn slot_of(&self, set: u32, binding: u32, kind: BindingKind) -> Option<u32> {
        self.bindings
            .iter()
            .find(|entry| entry.set == set && entry.binding == binding && entry.kind == kind)
            .map(|entry| entry.slot)
    }
}

// ── Handlers: descriptor set layouts ───────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateDescriptorSetLayout`.
pub(crate) fn handle_vk_create_descriptor_set_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let layout_out = arg(ctx.engine, 3)?;
    if create_info == 0 || layout_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkDescriptorSetLayoutCreateInfo`: sType(0) pNext(8) flags(16)
    // bindingCount(20) pBindings(24). `sType` is
    // `VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO` (32).
    if u32_at(ctx.engine, create_info, 0)? != 32 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let count = u32_at(ctx.engine, create_info, 20)?;
    let bindings_va = u64_at(ctx.engine, create_info, 24)?;
    let mut bindings = Vec::new();
    for index in 0..count {
        // `VkDescriptorSetLayoutBinding`: binding(0) descriptorType(4)
        // descriptorCount(8) stageFlags(12) pImmutableSamplers(16), stride 24.
        let base = offset_of(bindings_va, u64::from(index).saturating_mul(24));
        if bindings_va == 0 {
            break;
        }
        bindings.push(LayoutBinding {
            binding: u32_at(ctx.engine, base, 0)?,
            descriptor_type: u32_at(ctx.engine, base, 4)?,
            descriptor_count: u32_at(ctx.engine, base, 8)?.max(1),
        });
    }
    let handle = ctx.state.vulkan().next_id();
    ctx.state
        .vulkan()
        .set_layouts
        .insert(handle, DescriptorSetLayout { bindings });
    super::write_u64(ctx.engine, layout_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyDescriptorSetLayout`.
pub(crate) fn handle_vk_destroy_descriptor_set_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let layout = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().set_layouts.remove(&layout);
    finish_success(ctx)
}

// ── Handlers: pipeline layouts ─────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreatePipelineLayout`.
pub(crate) fn handle_vk_create_pipeline_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let layout_out = arg(ctx.engine, 3)?;
    if create_info == 0 || layout_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkPipelineLayoutCreateInfo`: sType(0) pNext(8) flags(16)
    // setLayoutCount(20) pSetLayouts(24) pushConstantRangeCount(32)
    // pPushConstantRanges(40). `sType` is
    // `VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO` (30).
    if u32_at(ctx.engine, create_info, 0)? != 30 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let set_count = u32_at(ctx.engine, create_info, 20)?;
    let sets_va = u64_at(ctx.engine, create_info, 24)?;
    let mut set_layouts = Vec::new();
    for index in 0..set_count.min(8) {
        let slot = offset_of(sets_va, u64::from(index).saturating_mul(8));
        if sets_va == 0 {
            break;
        }
        let layout = u64_at(ctx.engine, slot, 0)?;
        if !ctx.state.vulkan().set_layouts.contains_key(&layout) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        set_layouts.push(layout);
    }
    // `VkPushConstantRange`: stageFlags(0) offset(4) size(8), stride 12.
    let range_count = u32_at(ctx.engine, create_info, 32)?;
    let ranges_va = u64_at(ctx.engine, create_info, 40)?;
    let mut push_constant_size = 0_u32;
    for index in 0..range_count.min(8) {
        if ranges_va == 0 {
            break;
        }
        let base = offset_of(ranges_va, u64::from(index).saturating_mul(12));
        let offset = u32_at(ctx.engine, base, 4)?;
        let size = u32_at(ctx.engine, base, 8)?;
        push_constant_size = push_constant_size.max(offset.saturating_add(size));
    }
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().pipeline_layouts.insert(
        handle,
        PipelineLayout {
            set_layouts,
            push_constant_size,
        },
    );
    super::write_u64(ctx.engine, layout_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyPipelineLayout`.
pub(crate) fn handle_vk_destroy_pipeline_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let layout = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().pipeline_layouts.remove(&layout);
    finish_success(ctx)
}

// ── Handlers: descriptor pools and sets ────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateDescriptorPool`.
pub(crate) fn handle_vk_create_descriptor_pool(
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
    // `VkDescriptorPoolCreateInfo`: sType(0) pNext(8) flags(16) maxSets(20)
    // poolSizeCount(24) pPoolSizes(32). `sType` is
    // `VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO` (33).
    if u32_at(ctx.engine, create_info, 0)? != 33 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let max_sets = u32_at(ctx.engine, create_info, 20)?;
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().descriptor_pools.insert(
        handle,
        DescriptorPool {
            max_sets,
            allocated: Vec::new(),
        },
    );
    super::write_u64(ctx.engine, pool_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyDescriptorPool`.
pub(crate) fn handle_vk_destroy_descriptor_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    free_pool_sets(ctx, pool);
    ctx.state.vulkan().descriptor_pools.remove(&pool);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkResetDescriptorPool`.
pub(crate) fn handle_vk_reset_descriptor_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().descriptor_pools.contains_key(&pool) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    free_pool_sets(ctx, pool);
    finish_success(ctx)
}

/// Drop every set a pool allocated.
fn free_pool_sets(ctx: &mut HandlerContext<'_>, pool: u64) {
    let state = ctx.state.vulkan();
    state.descriptor_sets.retain(|_, set| set.pool != pool);
    if let Some(record) = state.descriptor_pools.get_mut(&pool) {
        record.allocated.clear();
    }
}

/// Handles `vulkan-1.dll!vkAllocateDescriptorSets`.
pub(crate) fn handle_vk_allocate_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let allocate_info = arg(ctx.engine, 1)?;
    let sets_out = arg(ctx.engine, 2)?;
    if allocate_info == 0 || sets_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkDescriptorSetAllocateInfo`: sType(0) pNext(8) descriptorPool(16)
    // descriptorSetCount(24) pSetLayouts(32). `sType` is
    // `VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO` (34).
    if u32_at(ctx.engine, allocate_info, 0)? != 34 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let pool = u64_at(ctx.engine, allocate_info, 16)?;
    let count = u32_at(ctx.engine, allocate_info, 24)?;
    let layouts_va = u64_at(ctx.engine, allocate_info, 32)?;
    let Some(pool_record) = ctx.state.vulkan().descriptor_pools.get(&pool) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let free = pool_record
        .max_sets
        .saturating_sub(u32::try_from(pool_record.allocated.len()).unwrap_or(u32::MAX));
    if count > free {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    if count != 0 && layouts_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..count {
        let layout = u64_at(ctx.engine, layouts_va, u64::from(index).saturating_mul(8))?;
        if !ctx.state.vulkan().set_layouts.contains_key(&layout) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        let handle = ctx.state.vulkan().next_id();
        ctx.state.vulkan().descriptor_sets.insert(
            handle,
            DescriptorSet {
                layout,
                pool,
                bindings: Vec::new(),
            },
        );
        if let Some(record) = ctx.state.vulkan().descriptor_pools.get_mut(&pool) {
            record.allocated.push(handle);
        }
        super::write_u64(
            ctx.engine,
            offset_of(sets_out, u64::from(index).saturating_mul(8)),
            handle,
        )?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkFreeDescriptorSets`.
pub(crate) fn handle_vk_free_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let sets = arg(ctx.engine, 3)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..count {
        let handle = u64_at(ctx.engine, sets, u64::from(index).saturating_mul(8))?;
        let Some(record) = ctx.state.vulkan().descriptor_sets.get(&handle) else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        if record.pool != pool {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        ctx.state.vulkan().descriptor_sets.remove(&handle);
        if let Some(record) = ctx.state.vulkan().descriptor_pools.get_mut(&pool) {
            record.allocated.retain(|allocated| *allocated != handle);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkUpdateDescriptorSets`.
///
/// A write replaces whatever that binding held. A `descriptorCount` above one is
/// stored as its first element only, which is the same answer a Metal binding
/// gives (one slot per argument) and is why a shader that indexes a descriptor
/// array reads element 0 for every index.
pub(crate) fn handle_vk_update_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let write_count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let writes = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if write_count != 0 && writes == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..write_count.min(1024) {
        // `VkWriteDescriptorSet`: sType(0) pNext(8) dstSet(16) dstBinding(24)
        // dstArrayElement(28) descriptorCount(32) descriptorType(36)
        // pImageInfo(40) pBufferInfo(48) pTexelBufferView(56), stride 64.
        let base = offset_of(writes, u64::from(index).saturating_mul(64));
        let set = u64_at(ctx.engine, base, 16)?;
        let binding = u32_at(ctx.engine, base, 24)?;
        let image_info = u64_at(ctx.engine, base, 40)?;
        let buffer_info = u64_at(ctx.engine, base, 48)?;
        if !ctx.state.vulkan().descriptor_sets.contains_key(&set) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        let mut written = DescriptorBinding {
            binding,
            buffer: 0,
            offset: 0,
            range: 0,
            image_view: 0,
            sampler: 0,
        };
        if buffer_info != 0 {
            // `VkDescriptorBufferInfo`: buffer(0) offset(8) range(16).
            written.buffer = u64_at(ctx.engine, buffer_info, 0)?;
            written.offset = u64_at(ctx.engine, buffer_info, 8)?;
            written.range = u64_at(ctx.engine, buffer_info, 16)?;
            if !ctx.state.vulkan().buffers.contains_key(&written.buffer) {
                return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
            }
        }
        if image_info != 0 {
            // `VkDescriptorImageInfo`: sampler(0) imageView(8) imageLayout(16).
            written.sampler = u64_at(ctx.engine, image_info, 0)?;
            written.image_view = u64_at(ctx.engine, image_info, 8)?;
            if written.sampler != 0 && !ctx.state.vulkan().samplers.contains_key(&written.sampler) {
                return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
            }
            if written.image_view != 0
                && !ctx
                    .state
                    .vulkan()
                    .image_views
                    .contains_key(&written.image_view)
            {
                return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
            }
        }
        if let Some(record) = ctx.state.vulkan().descriptor_sets.get_mut(&set) {
            record.bindings.retain(|entry| entry.binding != binding);
            record.bindings.push(written);
        }
    }
    finish_success(ctx)
}

/// The `VkImageView` a set's `binding` names, for a texture slot.
pub(crate) fn view_of(set: &DescriptorSet, binding: u32) -> Option<u64> {
    set.get(binding)
        .map(|entry| entry.image_view)
        .filter(|view| *view != 0)
}

/// The `VkSampler` a set's `binding` names, for a sampler slot.
pub(crate) fn sampler_of(set: &DescriptorSet, binding: u32) -> Option<u64> {
    set.get(binding)
        .map(|entry| entry.sampler)
        .filter(|sampler| *sampler != 0)
}

/// `(buffer, offset, len)` a set's `binding` names, for a buffer slot.
pub(crate) fn buffer_of(set: &DescriptorSet, binding: u32) -> Option<(u64, u64, u64)> {
    let entry = set.get(binding)?;
    if entry.buffer == 0 {
        return None;
    }
    Some((entry.buffer, entry.offset, entry.range))
}

// ── Handlers: render passes and framebuffers ───────────────────────────────

/// Handles `vulkan-1.dll!vkCreateRenderPass`.
pub(crate) fn handle_vk_create_render_pass(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    create_render_pass(ctx, 38)
}

/// Handles `vulkan-1.dll!vkCreateRenderPass2`.
pub(crate) fn handle_vk_create_render_pass2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    create_render_pass(ctx, 100_010_001)
}

/// The body `vkCreateRenderPass` and its `…2` twin share.
///
/// `s_type` is the one legal `sType` for each. The two differ only in the
/// attachment struct's size and its first field, so the shared body reads the
/// format out of whichever one the guest passed.
fn create_render_pass(ctx: &mut HandlerContext<'_>, s_type: u32) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let pass_out = arg(ctx.engine, 3)?;
    if create_info == 0 || pass_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if u32_at(ctx.engine, create_info, 0)? != s_type {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // Both create infos open with: sType(0) pNext(8) flags(16)
    // attachmentCount(20) pAttachments(24) subpassCount(32).
    let attachment_count = u32_at(ctx.engine, create_info, 20)?;
    let attachments_va = u64_at(ctx.engine, create_info, 24)?;
    let subpass_count = u32_at(ctx.engine, create_info, 32)?;
    let subpasses_va = u64_at(ctx.engine, create_info, 40)?;
    let is_v2 = s_type == 100_010_001;
    let stride = if is_v2 { 56 } else { 36 };
    let format_offset = if is_v2 { 20 } else { 4 };
    // `VkAttachmentDescription`'s load and store operations follow the
    // format, samples apart: loadOp then storeOp, two `u32` each.
    let load_op_offset = format_offset + 8;
    let mut attachment_formats = Vec::new();
    let mut load_ops = Vec::new();
    let mut store_ops = Vec::new();
    for index in 0..attachment_count.min(8) {
        if attachments_va == 0 {
            break;
        }
        let base = offset_of(attachments_va, u64::from(index).saturating_mul(stride));
        let format = u32_at(ctx.engine, base, format_offset)?;
        if !is_supported_format(format) {
            return finish_result(ctx, super::VK_ERROR_FORMAT_NOT_SUPPORTED);
        }
        attachment_formats.push(format);
        load_ops.push(u32_at(ctx.engine, base, load_op_offset)?);
        store_ops.push(u32_at(ctx.engine, base, load_op_offset.saturating_add(4))?);
    }

    // Subpass zero: `VkSubpassDescription` (v1) or `…2`, whose colour and
    // depth references are the ones a draw runs against.
    let color_count_offset = if is_v2 { 40 } else { 24 };
    let colors_offset = if is_v2 { 48 } else { 32 };
    let depth_offset = if is_v2 { 64 } else { 48 };
    let mut color_refs = Vec::new();
    let mut depth_ref = None;
    if subpass_count != 0 && subpasses_va != 0 {
        let color_count = u32_at(ctx.engine, subpasses_va, color_count_offset)?;
        let colors_va = u64_at(ctx.engine, subpasses_va, colors_offset)?;
        for index in 0..color_count.min(8) {
            if colors_va == 0 {
                break;
            }
            // `VkAttachmentReference`: attachment(0) layout(4), stride 8.
            color_refs.push(u32_at(
                ctx.engine,
                colors_va,
                u64::from(index).saturating_mul(8),
            )?);
        }
        let depth_va = u64_at(ctx.engine, subpasses_va, depth_offset)?;
        if depth_va != 0 {
            depth_ref = Some(u32_at(ctx.engine, depth_va, 0)?);
        }
    }

    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().render_passes.insert(
        handle,
        RenderPass {
            attachment_formats,
            load_ops,
            store_ops,
            color_refs,
            depth_ref,
            subpasses: subpass_count,
        },
    );
    super::write_u64(ctx.engine, pass_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyRenderPass`.
pub(crate) fn handle_vk_destroy_render_pass(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pass = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().render_passes.remove(&pass);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCreateFramebuffer`.
pub(crate) fn handle_vk_create_framebuffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let framebuffer_out = arg(ctx.engine, 3)?;
    if create_info == 0 || framebuffer_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkFramebufferCreateInfo`: sType(0) pNext(8) flags(16) renderPass(24)
    // attachmentCount(32) pAttachments(40) width(48) height(52) layers(56).
    // `sType` is `VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO` (37).
    if u32_at(ctx.engine, create_info, 0)? != 37 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let render_pass = u64_at(ctx.engine, create_info, 24)?;
    let count = u32_at(ctx.engine, create_info, 32)?;
    let attachments_va = u64_at(ctx.engine, create_info, 40)?;
    let width = u32_at(ctx.engine, create_info, 48)?;
    let height = u32_at(ctx.engine, create_info, 52)?;
    let layers = u32_at(ctx.engine, create_info, 56)?;
    if !ctx.state.vulkan().render_passes.contains_key(&render_pass) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut attachments = Vec::new();
    for index in 0..count.min(8) {
        if attachments_va == 0 {
            break;
        }
        let view = u64_at(
            ctx.engine,
            attachments_va,
            u64::from(index).saturating_mul(8),
        )?;
        if !ctx.state.vulkan().image_views.contains_key(&view) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        attachments.push(view);
    }
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().framebuffers.insert(
        handle,
        Framebuffer {
            render_pass,
            attachments,
            width,
            height,
            layers,
        },
    );
    super::write_u64(ctx.engine, framebuffer_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyFramebuffer`.
pub(crate) fn handle_vk_destroy_framebuffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let framebuffer = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().framebuffers.remove(&framebuffer);
    finish_success(ctx)
}

// ── Handlers: pipeline caches ──────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreatePipelineCache`.
pub(crate) fn handle_vk_create_pipeline_cache(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let cache_out = arg(ctx.engine, 3)?;
    if create_info == 0 || cache_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkPipelineCacheCreateInfo`: sType(0) pNext(8) flags(16)
    // initialDataSize(24) pInitialData(32). `sType` is
    // `VK_STRUCTURE_TYPE_PIPELINE_CACHE_CREATE_INFO` (17).
    if u32_at(ctx.engine, create_info, 0)? != 17 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let size = u64_at(ctx.engine, create_info, 24)?;
    let data_va = u64_at(ctx.engine, create_info, 32)?;
    let data = if size == 0 || data_va == 0 {
        Vec::new()
    } else {
        if size > 16 << 20 {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
        bytes_at(ctx.engine, data_va, 0, usize::try_from(size).unwrap_or(0))?
    };
    let handle = ctx.state.vulkan().next_id();
    ctx.state
        .vulkan()
        .pipeline_caches
        .insert(handle, PipelineCache { data });
    super::write_u64(ctx.engine, cache_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyPipelineCache`.
pub(crate) fn handle_vk_destroy_pipeline_cache(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let cache = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().pipeline_caches.remove(&cache);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPipelineCacheData`.
pub(crate) fn handle_vk_get_pipeline_cache_data(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let cache = arg(ctx.engine, 1)?;
    let size_va = arg(ctx.engine, 2)?;
    let data_va = arg(ctx.engine, 3)?;
    let state = ctx.state.vulkan();
    let Some(record) = state.pipeline_caches.get(&cache) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let total = u64::try_from(record.data.len()).unwrap_or(0);
    if !state.devices.contains_key(&device) || size_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if data_va == 0 {
        super::write_u64(ctx.engine, size_va, total)?;
        return finish_success(ctx);
    }
    let capacity = u64_at(ctx.engine, size_va, 0)?;
    let written = capacity.min(total);
    let data = record
        .data
        .get(..usize::try_from(written).unwrap_or(0))
        .unwrap_or(&[]);
    crate::guest_memory::write_bytes(ctx.engine, data_va, data)?;
    super::write_u64(ctx.engine, size_va, written)?;
    finish_result(
        ctx,
        if written < total {
            VK_INCOMPLETE
        } else {
            VK_SUCCESS
        },
    )
}

/// Handles `vulkan-1.dll!vkMergePipelineCaches`.
///
/// Appends the source blobs: Metal has no cache to merge, so the stored bytes are
/// the only thing a later `vkGetPipelineCacheData` could report, and silently
/// dropping them would make a guest's round-trip lose data.
pub(crate) fn handle_vk_merge_pipeline_caches(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let destination = arg(ctx.engine, 1)?;
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let sources = arg(ctx.engine, 3)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count != 0 && sources == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..count.min(64) {
        let source = u64_at(ctx.engine, sources, u64::from(index).saturating_mul(8))?;
        let Some(data) = ctx
            .state
            .vulkan()
            .pipeline_caches
            .get(&source)
            .map(|record| record.data.clone())
        else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        if let Some(record) = ctx.state.vulkan().pipeline_caches.get_mut(&destination) {
            record.data.extend_from_slice(&data);
        }
    }
    finish_success(ctx)
}

// ── Handlers: pipelines ────────────────────────────────────────────────────

/// The pieces one `VkPipelineShaderStageCreateInfo` contributes.
struct Stage {
    /// The `VkShaderModule`.
    module: u64,
    /// The entry point's SPIR-V name.
    name: String,
}

/// Read one `VkPipelineShaderStageCreateInfo`.
///
/// The struct is `sType(0) pNext(8) flags(16) stage(20) module(24) pName(32)
/// pSpecializationInfo(40)`.
fn read_stage(ctx: &mut HandlerContext<'_>, stage: u64) -> Result<Stage> {
    let module = u64_at(ctx.engine, stage, 24)?;
    let name_va = u64_at(ctx.engine, stage, 32)?;
    let name = if name_va == 0 {
        String::new()
    } else {
        crate::guest_string::read_ansi_lossy(ctx.engine, name_va, 128)?
    };
    Ok(Stage { module, name })
}

/// Handles `vulkan-1.dll!vkCreateComputePipelines`.
pub(crate) fn handle_vk_create_compute_pipelines(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let create_infos = arg(ctx.engine, 3)?;
    let pipelines_out = arg(ctx.engine, 5)?;
    if count != 0 && (create_infos == 0 || pipelines_out == 0) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    let mut result = VK_SUCCESS;
    for index in 0..count {
        // `VkComputePipelineCreateInfo`: sType(0) pNext(8) flags(16) stage(24)
        // layout(72) basePipelineHandle(80) basePipelineIndex(88), stride 96.
        let base = offset_of(create_infos, u64::from(index).saturating_mul(96));
        let stage = read_stage(ctx, offset_of(base, 24))?;
        let layout = u64_at(ctx.engine, base, 72)?;
        let Some(layout_record) = ctx.state.vulkan().pipeline_layouts.get(&layout) else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        let push_constant_size = layout_record.push_constant_size;
        let Some(module) = ctx.state.vulkan().shader_modules.get(&stage.module) else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        // An empty `pName` means "the module's only entry point"; a non-empty one
        // must name an entry point the module has.
        let entry = if stage.name.is_empty() {
            module.sole_entry_point().cloned()
        } else {
            module.entry_point(&stage.name).cloned()
        };
        let bindings = module.bindings.clone();
        let has_push_constants = module.has_push_constants;
        let Some(entry) = entry.filter(|entry| entry.stage == "Compute") else {
            tracing::warn!(
                target: "wiegui",
                entry_point = %stage.name,
                "vkCreateComputePipelines named no compute entry point this module has"
            );
            crate::guest_memory::write_u64(
                ctx.engine,
                offset_of(pipelines_out, u64::from(index).saturating_mul(8)),
                0,
            )?;
            if result == VK_SUCCESS {
                result = VK_ERROR_INVALID_SHADER_NV;
            }
            continue;
        };

        // The GPU handle is cloned out of the state, so the shader-module
        // borrow below is the only live one when the kernel is compiled.
        #[cfg(target_os = "macos")]
        let gpu = ctx.state.vulkan().gpu_of(device);
        #[cfg(target_os = "macos")]
        let compute = match (
            gpu.as_ref(),
            ctx.state.vulkan().shader_modules.get(&stage.module),
        ) {
            (Some(gpu), Some(module)) => {
                match super::shader::compile_kernel(module, &entry, gpu.device()) {
                    Ok(pipeline) => Some(pipeline),
                    Err(error) => {
                        tracing::warn!(
                            target: "wiegui",
                            %error,
                            entry_point = %entry.msl_name,
                            "vkCreateComputePipelines could not build a Metal pipeline"
                        );
                        None
                    }
                }
            }
            // No GPU, or the module went away between the two lookups: the
            // pipeline is still created, and a dispatch moves its bytes on the
            // CPU path.
            _ => None,
        };
        #[cfg(target_os = "macos")]
        let failed = compute.is_none() && gpu.is_some();
        #[cfg(not(target_os = "macos"))]
        let failed = false;

        let handle = ctx.state.vulkan().next_id();
        ctx.state.vulkan().pipelines.insert(
            handle,
            PipelineObject {
                layout,
                shader: stage.module,
                entry_point: entry.spv_name,
                kind: PipelineKind::Compute,
                bindings,
                has_push_constants,
                push_constant_size,
                workgroup_size: entry.workgroup_size,
                #[cfg(target_os = "macos")]
                compute,
                #[cfg(target_os = "macos")]
                graphics: None,
            },
        );
        crate::guest_memory::write_u64(
            ctx.engine,
            offset_of(pipelines_out, u64::from(index).saturating_mul(8)),
            handle,
        )?;
        if failed && result == VK_SUCCESS {
            result = VK_ERROR_INVALID_SHADER_NV;
        }
    }
    finish_result(ctx, result)
}

/// Handles `vulkan-1.dll!vkCreateGraphicsPipelines`.
///
/// Builds the object and, on a host with a GPU, the Metal render pipeline a
/// draw runs: the vertex and fragment stages come from their SPIR-V modules
/// ([`super::shader`]), the vertex fetch description and the blend state from
/// the create info, and the attachment formats from the render pass the
/// pipeline is created against.
///
/// A stage Metal refuses does not fail the call: the object is still created,
/// with no Metal pipeline, and the draws that would use it are skipped — see
/// [`super::graphics`] for why. `VK_ERROR_INVALID_SHADER_NV` is returned
/// alongside the created handle, because Vulkan lets a driver report a pipeline
/// compile failure that way while leaving the handle usable.
pub(crate) fn handle_vk_create_graphics_pipelines(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let create_infos = arg(ctx.engine, 3)?;
    let pipelines_out = arg(ctx.engine, 5)?;
    if count != 0 && (create_infos == 0 || pipelines_out == 0) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut result = VK_SUCCESS;
    for index in 0..count {
        // `VkGraphicsPipelineCreateInfo`, stride 144.
        let base = offset_of(create_infos, u64::from(index).saturating_mul(144));
        let Some(mut spec) = super::graphics::read_spec(ctx, base)? else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        let Some(layout_record) = ctx.state.vulkan().pipeline_layouts.get(&spec.layout) else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        let push_constant_size = layout_record.push_constant_size;

        // The attachment formats are what tells Metal which pixel formats the
        // pipeline is compatible with: a `VkRenderPass` answers them for a
        // pipeline created against one, and the `pNext` rendering info answers
        // them for a dynamic-rendering pipeline.
        if spec.render_pass != 0 {
            let Some(pass) = ctx.state.vulkan().render_passes.get(&spec.render_pass) else {
                return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
            };
            if spec.subpass != 0 {
                // Attachments are taken from subpass zero, which is the only
                // one a Metal pass can model: a later subpass reads a different
                // attachment set, so a pipeline for one draws with the wrong
                // formats rather than failing.
                tracing::warn!(
                    target: "wiegui",
                    subpass = spec.subpass,
                    "vkCreateGraphicsPipelines targets a subpass past zero; subpass zero's \
                     attachment formats are used"
                );
            }
            spec.color_formats = pass.color_formats();
            spec.depth_format = pass.depth_format();
        } else if let Some((formats, depth)) = super::graphics::read_rendering_formats(ctx, base)? {
            spec.color_formats = formats;
            spec.depth_format = depth;
        }

        // The descriptor mapping and push-constant flag come from the stages'
        // modules, exactly as a compute pipeline's do. Both stages' maps are
        // concatenated: a vertex module and a fragment module translate
        // independently, so the same `(set, binding)` can be a different slot
        // in each, and binding both is what makes either one right.
        let mut module_handle = 0;
        let mut entry_point = String::new();
        let mut bindings = Vec::new();
        let mut has_push_constants = false;
        for stage in [spec.vertex.as_ref(), spec.fragment.as_ref()]
            .into_iter()
            .flatten()
        {
            let Some(module) = ctx.state.vulkan().shader_modules.get(&stage.module) else {
                return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
            };
            if module_handle == 0 {
                module_handle = stage.module;
                entry_point = module
                    .entry_point(&stage.entry)
                    .map(|entry| entry.spv_name.clone())
                    .unwrap_or_else(|| stage.entry.clone());
            }
            has_push_constants |= module.has_push_constants;
            for binding in &module.bindings {
                if !bindings.contains(binding) {
                    bindings.push(binding.clone());
                }
            }
        }

        #[cfg(target_os = "macos")]
        let gpu = ctx.state.vulkan().gpu_of(device);
        #[cfg(target_os = "macos")]
        let graphics_state = match gpu.as_ref() {
            Some(gpu) => {
                let modules = &ctx.state.vulkan().shader_modules;
                match super::graphics::build(&spec, modules, gpu.device()) {
                    Ok(state) => Some(state),
                    Err(error) => {
                        tracing::warn!(
                            target: "wiegui",
                            %error,
                            entry_point = %entry_point,
                            "vkCreateGraphicsPipelines could not build a Metal pipeline"
                        );
                        if result == VK_SUCCESS {
                            result = VK_ERROR_INVALID_SHADER_NV;
                        }
                        None
                    }
                }
            }
            // No GPU: the object is created and every draw is skipped, which is
            // the documented CPU fallback.
            None => None,
        };

        let handle = ctx.state.vulkan().next_id();
        ctx.state.vulkan().pipelines.insert(
            handle,
            PipelineObject {
                layout: spec.layout,
                shader: module_handle,
                entry_point,
                kind: PipelineKind::Graphics,
                bindings,
                has_push_constants,
                push_constant_size,
                workgroup_size: [1, 1, 1],
                #[cfg(target_os = "macos")]
                compute: None,
                #[cfg(target_os = "macos")]
                graphics: graphics_state,
            },
        );
        crate::guest_memory::write_u64(
            ctx.engine,
            offset_of(pipelines_out, u64::from(index).saturating_mul(8)),
            handle,
        )?;
    }
    finish_result(ctx, result)
}

/// Handles `vulkan-1.dll!vkDestroyPipeline`.
pub(crate) fn handle_vk_destroy_pipeline(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pipeline = arg(ctx.engine, 1)?;
    if !ctx
        .state
        .vulkan()
        .is_dispatchable(device, DispatchableKind::Device)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().pipelines.remove(&pipeline);
    finish_success(ctx)
}
