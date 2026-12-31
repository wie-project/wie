//! `vulkan-1.dll`: Vulkan 1.1 on Metal.
//!
//! WIE is the driver here, with no loader in between and no layer. The shape of
//! it, from the guest down:
//!
//! - [`command`] keeps what a guest records, [`encode`] turns it into Metal
//!   commands when it is submitted, and [`sync`] tells the guest when the GPU is
//!   done. [`meta`] has the draws Metal needs for what it has no command for.
//! - [`graphics`] makes the pipelines and [`shader`] the functions in them: SPIR-V
//!   goes through `naga` and comes out as Metal's language, after [`spirv`] has
//!   taken the combined image samplers apart.
//! - [`memory`] is host pages that the guest, the host and the GPU all see at
//!   once. [`image`] has the textures, [`descriptor`] and [`pass`] the tables
//!   that name both.
//! - [`wsi`] shows an image in a window.
//!
//! A guest's five dispatchable handles are blocks of its own heap, because a
//! loader may read their first word. Every other handle is a number.
//!
//! Not there: triangle fans, geometry and tessellation shaders, arrays of
//! descriptors other than images, texel buffers and sparse memory. The features
//! and limits say so, except for the fans, which Vulkan does not let a device
//! refuse.

use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use foldhash::HashMap;
use safe_metal::sampler::SamplerState;
use wie_cpu::CpuEngine;

use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::guest_string::read_ansi_lossy;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

mod command;
mod descriptor;
mod encode;
pub(crate) mod format;
pub(crate) mod graphics;
pub(crate) mod image;
mod memory;
pub(crate) mod meta;
mod pass;
mod query;
mod rewrite;
pub(crate) mod shader;
mod spirv;
pub(crate) mod sync;
mod wsi;

// ── Result codes ───────────────────────────────────────────────────────────

const VK_SUCCESS: i32 = 0;
const VK_NOT_READY: i32 = 1;
const VK_TIMEOUT: i32 = 2;
const VK_EVENT_SET: i32 = 3;
const VK_EVENT_RESET: i32 = 4;
const VK_INCOMPLETE: i32 = 5;
const VK_ERROR_OUT_OF_HOST_MEMORY: i32 = -1;
const VK_ERROR_OUT_OF_DEVICE_MEMORY: i32 = -2;
const VK_ERROR_INITIALIZATION_FAILED: i32 = -3;
const VK_ERROR_DEVICE_LOST: i32 = -4;
const VK_ERROR_MEMORY_MAP_FAILED: i32 = -5;
const VK_ERROR_EXTENSION_NOT_PRESENT: i32 = -7;
const VK_ERROR_FEATURE_NOT_PRESENT: i32 = -8;
const VK_ERROR_FORMAT_NOT_SUPPORTED: i32 = -11;
const VK_ERROR_UNKNOWN: i32 = -13;
const VK_ERROR_SURFACE_LOST_KHR: i32 = -1_000_000_000;
const VK_ERROR_OUT_OF_DATE_KHR: i32 = -1_000_001_004;
const VK_ERROR_INVALID_EXTERNAL_HANDLE: i32 = -1_000_072_003;

/// Vulkan 1.1. Vulkan 1.2 would promise more than Metal does easily.
const API_VERSION: u32 = (1 << 22) | (1 << 12);
const DRIVER_VERSION: u32 = 1 << 22;
/// Apple's PCI vendor number, which is what programs know its GPUs by.
const VENDOR_APPLE: u32 = 0x106B;
const DEVICE_ID: u32 = 1;
/// The identity a pipeline cache is checked against. No cache has data.
const CACHE_ID: &[u8; 16] = b"WIE Vulkan cache";

/// `maxPushConstantsSize`. Metal is always given this much, so that a shader
/// that reads more than was pushed reads zeros.
const MAX_PUSH_CONSTANTS: u32 = 256;

// ── Small helpers every submodule uses ─────────────────────────────────────

/// End a handler with a `VkResult`.
fn finish_result(ctx: &mut HandlerContext<'_>, code: i32) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(code.cast_unsigned()))
}

fn finish_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_result(ctx, VK_SUCCESS)
}

/// End a `vkCreate*` handler: the new object goes to `out`.
fn finish_with_id(ctx: &mut HandlerContext<'_>, out: u64, id: u64) -> Result<WinApiHandlerResult> {
    write_u64(ctx.engine, out, id)?;
    finish_success(ctx)
}

/// Integer argument `index`, when it is 32 bits wide: the rest of its slot is
/// undefined.
fn u32_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u32> {
    Ok(u32::try_from(arg(ctx.engine, index)? & 0xFFFF_FFFF)?)
}

/// A field's address, wrapping as the guest's own arithmetic would.
fn offset_of(base: u64, offset: u64) -> u64 {
    base.wrapping_add(offset)
}

fn u32_at(engine: &mut dyn CpuEngine, base: u64, offset: u64) -> Result<u32> {
    read_u32(engine, offset_of(base, offset))
}

fn u64_at(engine: &mut dyn CpuEngine, base: u64, offset: u64) -> Result<u64> {
    read_u64(engine, offset_of(base, offset))
}

fn bytes_at(engine: &mut dyn CpuEngine, base: u64, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![0_u8; len];
    if len != 0 {
        read_bytes(engine, offset_of(base, offset), &mut bytes)?;
    }
    Ok(bytes)
}

/// The bytes of a guest struct, read or written in one go. A field past the end
/// reads as zero and is not written.
struct Fields<const N: usize>([u8; N]);

impl<const N: usize> Fields<N> {
    fn read(engine: &mut dyn CpuEngine, address: u64) -> Result<Self> {
        let mut bytes = [0_u8; N];
        read_bytes(engine, address, &mut bytes)
            .with_context(|| format!("failed to read the {N}-byte struct at {address:#x}"))?;
        Ok(Self(bytes))
    }

    fn sub<const M: usize>(&self, offset: usize) -> [u8; M] {
        let field = offset.checked_add(M).map(|end| self.0.get(offset..end));
        let field = field.flatten().and_then(|field| field.try_into().ok());
        field.unwrap_or([0; M])
    }

    fn u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.sub(offset))
    }

    fn u64(&self, offset: usize) -> u64 {
        u64::from_le_bytes(self.sub(offset))
    }

    fn f32(&self, offset: usize) -> f32 {
        f32::from_le_bytes(self.sub(offset))
    }

    /// A `VkRect2D`.
    fn rect(&self, offset: usize) -> pass::Rect {
        pass::Rect {
            x: self.u32(offset).cast_signed(),
            y: self.u32(offset + 4).cast_signed(),
            width: self.u32(offset + 8),
            height: self.u32(offset + 12),
        }
    }

    fn bytes(&self) -> [u8; N] {
        self.0
    }

    fn put(&mut self, offset: usize, bytes: &[u8]) {
        let end = offset.saturating_add(bytes.len());
        if let Some(field) = self.0.get_mut(offset..end) {
            field.copy_from_slice(bytes);
        }
    }

    fn put_u32(&mut self, offset: usize, value: u32) {
        self.put(offset, &value.to_le_bytes());
    }

    fn put_u64(&mut self, offset: usize, value: u64) {
        self.put(offset, &value.to_le_bytes());
    }

    fn put_f32(&mut self, offset: usize, value: f32) {
        self.put(offset, &value.to_le_bytes());
    }

    fn write(&self, engine: &mut dyn CpuEngine, address: u64) -> Result<()> {
        write_bytes(engine, address, &self.0)
    }
}

/// The struct with this `sType` in the `pNext` chain of the one at `address`.
fn find_in_chain(
    engine: &mut dyn CpuEngine,
    address: u64,
    structure_type: u32,
) -> Result<Option<u64>> {
    let found = chain(engine, address)?;
    let mut found = found
        .into_iter()
        .filter(|(kind, _)| *kind == structure_type);
    Ok(found.next().map(|(_, address)| address))
}

/// The type and address of every struct a `pNext` chain adds to one.
fn chain(engine: &mut dyn CpuEngine, address: u64) -> Result<Vec<(u32, u64)>> {
    /// No chain is near; it keeps a loop in one from being followed for ever.
    const LONGEST: usize = 64;
    let mut found = Vec::new();
    let mut next = u64_at(engine, address, 8)?;
    while next != 0 && found.len() < LONGEST {
        let head = Fields::<16>::read(engine, next)?;
        found.push((head.u32(0), next));
        next = head.u64(8);
    }
    Ok(found)
}

/// Answer one of Vulkan's two-call lists: only the count when `out` is null, and
/// otherwise as many items as the caller has room for.
fn write_list<T>(
    engine: &mut dyn CpuEngine,
    count: u64,
    out: u64,
    size: u64,
    items: &[T],
    mut write: impl FnMut(&mut dyn CpuEngine, u64, &T) -> Result<()>,
) -> Result<i32> {
    let total = u32::try_from(items.len())?;
    let room = if out == 0 {
        total
    } else {
        read_u32(engine, count)?.min(total)
    };
    if out != 0 {
        for (index, item) in (0..u64::from(room)).zip(items) {
            write(engine, offset_of(out, index * size), item)?;
        }
    }
    write_u32(engine, count, room)?;
    Ok(if room < total {
        VK_INCOMPLETE
    } else {
        VK_SUCCESS
    })
}

/// `name` in a `char` field of `N` bytes, cut to leave a NUL.
fn fixed_name<const N: usize>(name: &str) -> [u8; N] {
    let mut field = [0_u8; N];
    for (slot, byte) in field.iter_mut().take(N.saturating_sub(1)).zip(name.bytes()) {
        *slot = byte;
    }
    field
}

// ── State ──────────────────────────────────────────────────────────────────

/// Every Vulkan object of the process, one table a kind.
#[derive(Default)]
pub struct VulkanState {
    next_id: u64,
    /// The physical device of each instance, and the queue of each device.
    instances: HashMap<u64, u64>,
    devices: HashMap<u64, u64>,
    timeline: Arc<sync::Timeline>,
    memories: HashMap<u64, memory::DeviceMemory>,
    buffers: HashMap<u64, memory::BufferObject>,
    images: HashMap<u64, image::ImageObject>,
    image_views: HashMap<u64, image::ImageView>,
    samplers: HashMap<u64, Arc<SamplerState>>,
    shader_modules: HashMap<u64, Arc<shader::ShaderModule>>,
    set_layouts: HashMap<u64, Arc<descriptor::SetLayout>>,
    descriptor_pools: HashMap<u64, descriptor::DescriptorPool>,
    descriptor_sets: HashMap<u64, descriptor::DescriptorSet>,
    render_passes: HashMap<u64, pass::RenderPass>,
    framebuffers: HashMap<u64, pass::Framebuffer>,
    pipelines: HashMap<u64, graphics::Pipeline>,
    query_pools: HashMap<u64, Arc<query::QueryPool>>,
    command_pools: HashMap<u64, command::CommandPool>,
    command_buffers: HashMap<u64, command::CommandBufferObject>,
    fences: HashMap<u64, sync::Flag>,
    events: HashMap<u64, sync::Flag>,
    /// The window of each surface.
    surfaces: HashMap<u64, u64>,
    swapchains: HashMap<u64, wsi::Swapchain>,
}

impl std::fmt::Debug for VulkanState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VulkanState")
            .field("devices", &self.devices.len())
            .field("buffers", &self.buffers.len())
            .field("images", &self.images.len())
            .field("pipelines", &self.pipelines.len())
            .finish_non_exhaustive()
    }
}

impl VulkanState {
    /// The next handle that is a number. 0 is `VK_NULL_HANDLE`.
    fn next_id(&mut self) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        self.next_id
    }
}

// ── Dispatchable handles ───────────────────────────────────────────────────

type Heap = Arc<Mutex<crate::GuestHeap>>;

/// A dispatchable handle: a guest block whose first word is the one a Vulkan
/// loader checks and then replaces. 0 when the heap is full.
fn allocate_dispatchable(engine: &mut dyn CpuEngine, heap: &Heap) -> Result<u64> {
    const ICD_LOADER_MAGIC: u64 = 0x01CD_C0DE;
    let mut heap = heap.lock().unwrap_or_else(PoisonError::into_inner);
    let block = heap.alloc_coherent(engine, 16);
    if block != 0 {
        write_u64(engine, block, ICD_LOADER_MAGIC)?;
    }
    Ok(block)
}

fn release_dispatchable(engine: &mut dyn CpuEngine, heap: &Heap, handle: u64) {
    let mut heap = heap.lock().unwrap_or_else(PoisonError::into_inner);
    heap.free_coherent(engine, handle);
}

// ── Instance ───────────────────────────────────────────────────────────────

const INSTANCE_EXTENSIONS: &[&str] = &[
    "VK_KHR_surface",
    "VK_KHR_win32_surface",
    "VK_KHR_get_physical_device_properties2",
];

const DEVICE_EXTENSIONS: &[&str] = &[
    "VK_KHR_swapchain",
    "VK_KHR_maintenance1",
    "VK_KHR_maintenance2",
    "VK_KHR_maintenance3",
    "VK_KHR_get_memory_requirements2",
    "VK_KHR_dedicated_allocation",
    "VK_KHR_bind_memory2",
    "VK_KHR_storage_buffer_storage_class",
    "VK_KHR_relaxed_block_layout",
    "VK_KHR_create_renderpass2",
    "VK_KHR_driver_properties",
    "VK_KHR_dynamic_rendering",
    "VK_KHR_synchronization2",
];

fn enumerate_extensions(
    ctx: &mut HandlerContext<'_>,
    names: &[&str],
    first_arg: usize,
) -> Result<WinApiHandlerResult> {
    let layer = arg(ctx.engine, first_arg - 1)?;
    let (count, out) = (arg(ctx.engine, first_arg)?, arg(ctx.engine, first_arg + 1)?);
    // There are no layers, so none has extensions.
    let names = if layer == 0 { names } else { &[] };
    let code = write_list(ctx.engine, count, out, 260, names, |engine, at, name| {
        write_bytes(engine, at, &fixed_name::<256>(name))?;
        write_u32(engine, offset_of(at, 256), 1)
    })?;
    finish_result(ctx, code)
}

/// The first name of a guest list that is not one of `known`.
fn unknown_extension(
    engine: &mut dyn CpuEngine,
    count: u32,
    list: u64,
    known: &[&str],
) -> Result<Option<String>> {
    for index in 0..u64::from(count) {
        let name = u64_at(engine, list, index * 8)?;
        let name = read_ansi_lossy(engine, name, 256)?;
        if !known.contains(&name.as_str()) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Handles `vulkan-1.dll!vkEnumerateInstanceVersion`.
fn handle_vk_enumerate_instance_version(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 0)?;
    write_u32(ctx.engine, out, API_VERSION)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkEnumerateInstanceExtensionProperties`.
fn handle_vk_enumerate_instance_extension_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    enumerate_extensions(ctx, INSTANCE_EXTENSIONS, 1)
}

/// Handles `vulkan-1.dll!vkEnumerateDeviceExtensionProperties`.
fn handle_vk_enumerate_device_extension_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    enumerate_extensions(ctx, DEVICE_EXTENSIONS, 2)
}

/// Handles `vulkan-1.dll!vkEnumerateInstanceLayerProperties`: there are none.
fn handle_vk_enumerate_instance_layer_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count = arg(ctx.engine, 0)?;
    write_u32(ctx.engine, count, 0)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkEnumerateDeviceLayerProperties`.
fn handle_vk_enumerate_device_layer_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count = arg(ctx.engine, 1)?;
    write_u32(ctx.engine, count, 0)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCreateInstance`. A program may ask for a newer Vulkan
/// than there is: it then finds out from the device.
fn handle_vk_create_instance(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 0)?, arg(ctx.engine, 2)?);
    let info = Fields::<64>::read(ctx.engine, info)?;
    let (count, list) = (info.u32(48), info.u64(56));
    if let Some(extension) = unknown_extension(ctx.engine, count, list, INSTANCE_EXTENSIONS)? {
        tracing::warn!(target: "wiegui", extension, "vkCreateInstance: no such extension");
        return finish_result(ctx, VK_ERROR_EXTENSION_NOT_PRESENT);
    }
    let instance = allocate_dispatchable(ctx.engine, &ctx.heap)?;
    let physical = allocate_dispatchable(ctx.engine, &ctx.heap)?;
    if instance == 0 || physical == 0 {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    ctx.state.vulkan().instances.insert(instance, physical);
    finish_with_id(ctx, out, instance)
}

/// Handles `vulkan-1.dll!vkDestroyInstance`.
fn handle_vk_destroy_instance(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let instance = arg(ctx.engine, 0)?;
    if let Some(physical) = ctx.state.vulkan().instances.remove(&instance) {
        release_dispatchable(ctx.engine, &ctx.heap, instance);
        release_dispatchable(ctx.engine, &ctx.heap, physical);
    }
    finish_success(ctx)
}

// ── Physical device ────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkEnumeratePhysicalDevices`.
fn handle_vk_enumerate_physical_devices(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (instance, count, out) = (
        arg(ctx.engine, 0)?,
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
    );
    let offered = std::env::var_os("WIE_VULKAN").is_none_or(|value| value != "0");
    let physical = ctx.state.vulkan().instances.get(&instance).copied();
    let devices: Vec<u64> = physical
        .filter(|_| offered && crate::gpu::shared_gpu().is_some())
        .into_iter()
        .collect();
    let code = write_list(ctx.engine, count, out, 8, &devices, |engine, at, device| {
        write_u64(engine, at, *device)
    })?;
    finish_result(ctx, code)
}

/// The name of the GPU and its largest allocation.
fn describe_gpu() -> (String, u64) {
    crate::gpu::shared_gpu().map_or((String::new(), 0), |gpu| {
        let device = gpu.device();
        (device.name(), device.max_buffer_length())
    })
}

fn largest_image() -> u32 {
    crate::gpu::shared_gpu().map_or(4096, |gpu| gpu.max_texture_size_2d())
}

/// `VkPhysicalDeviceProperties`.
fn properties(name: &str) -> Fields<824> {
    const INTEGRATED_GPU: u32 = 1;
    let mut out = Fields([0_u8; 824]);
    out.put_u32(0, API_VERSION);
    out.put_u32(4, DRIVER_VERSION);
    out.put_u32(8, VENDOR_APPLE);
    out.put_u32(12, DEVICE_ID);
    out.put_u32(16, INTEGRATED_GPU);
    out.put(20, &fixed_name::<256>(name));
    out.put(276, CACHE_ID);
    put_limits(&mut out, 296, largest_image());
    out
}

/// The numbers of samples every Mac takes, as `VkSampleCountFlags`.
const SAMPLE_COUNTS: u32 = 1 | 2 | 4;

/// Write a `VkPhysicalDeviceLimits` at `base`. What is left at zero is a count of
/// something there is none of.
fn put_limits(out: &mut Fields<824>, base: usize, image: u32) {
    // What one stage and one pipeline can bind: Metal's argument tables, less
    // the slots that vertex buffers and WIE itself take.
    let (buffers, textures, samplers, storage_images) =
        (12, safe_metal::render::MAX_TEXTURE_SLOTS, 16, 8);
    for (offset, value) in [
        (0, image),       // maxImageDimension1D
        (4, image),       // maxImageDimension2D
        (8, 2048),        // maxImageDimension3D
        (12, image),      // maxImageDimensionCube
        (16, 2048),       // maxImageArrayLayers
        (20, 65_536),     // maxTexelBufferElements
        (24, 65_536),     // maxUniformBufferRange
        (28, 0x800_0000), // maxStorageBufferRange
        (32, MAX_PUSH_CONSTANTS),
        (36, 4096), // maxMemoryAllocationCount
        (40, 4000), // maxSamplerAllocationCount
        (64, 8),    // maxBoundDescriptorSets
        (68, samplers),
        (72, buffers),
        (76, buffers),
        (80, textures),
        (84, storage_images),
        (88, 8),   // maxPerStageDescriptorInputAttachments
        (92, 160), // maxPerStageResources
        (96, samplers * 3),
        (100, buffers * 3),
        (104, 8), // maxDescriptorSetUniformBuffersDynamic
        (108, buffers * 3),
        (112, 8), // maxDescriptorSetStorageBuffersDynamic
        (116, textures * 3),
        (120, storage_images * 3),
        (124, 8),    // maxDescriptorSetInputAttachments
        (128, 31),   // maxVertexInputAttributes
        (132, 16),   // maxVertexInputBindings
        (136, 2047), // maxVertexInputAttributeOffset
        (140, 2048), // maxVertexInputBindingStride
        (144, 124),  // maxVertexOutputComponents
        (200, 124),  // maxFragmentInputComponents
        (204, 8),    // maxFragmentOutputAttachments
        (208, 1),    // maxFragmentDualSrcAttachments
        (212, 28),   // maxFragmentCombinedOutputResources
        (216, 32_768),
        (220, 65_535),
        (224, 65_535),
        (228, 65_535),
        (232, 1024),
        (236, 1024),
        (240, 1024),
        (244, 1024),
        (248, 4), // subPixelPrecisionBits
        (252, 8),
        (256, 8),
        (260, u32::MAX),
        (264, u32::MAX),
        (276, 1), // maxViewports
        (280, image),
        (284, image),
        (296, 8),     // viewportSubPixelBits
        (340, 7),     // maxTexelOffset
        (348, 7),     // maxTexelGatherOffset
        (360, 4),     // subPixelInterpolationOffsetBits
        (364, image), // maxFramebufferWidth
        (368, image),
        (372, 2048),
        (392, 8), // maxColorAttachments
        (416, 1), // maxSampleMaskWords
        (420, 1), // timestampComputeAndGraphics
        (428, 8), // maxClipDistances
        (436, 8),
        (440, 2), // discreteQueuePriorities
        (472, 1), // standardSampleLocations
    ] {
        out.put_u32(base + offset, value);
    }
    // Attachments, passes without any, and sampled images of every kind.
    for offset in [376, 380, 384, 388, 396, 400, 404, 408] {
        out.put_u32(base + offset, SAMPLE_COUNTS);
    }
    out.put_u32(base + 412, 1); // storageImageSampleCounts
    // The texel offsets that go below zero.
    for offset in [336, 344] {
        out.put_u32(base + offset, (-8_i32).cast_unsigned());
    }
    let limit = f32::from(u16::try_from(image).unwrap_or(u16::MAX));
    for (offset, value) in [
        (268, 0.0),          // maxSamplerLodBias
        (272, 16.0),         // maxSamplerAnisotropy
        (288, -2.0 * limit), // viewportBoundsRange
        (292, 2.0 * limit - 1.0),
        (352, -0.5), // minInterpolationOffset
        (356, 0.5),
        (424, 1.0), // timestampPeriod, in nanoseconds
        (444, 1.0), // pointSizeRange
        (448, 511.0),
        (452, 1.0), // lineWidthRange
        (456, 1.0),
        (460, 1.0),
    ] {
        out.put_f32(base + offset, value);
    }
    for (offset, value) in [
        (48, 1),   // bufferImageGranularity
        (304, 64), // minMemoryMapAlignment
        (312, 16), // minTexelBufferOffsetAlignment
        (320, 16), // minUniformBufferOffsetAlignment
        (328, 16), // minStorageBufferOffsetAlignment
        (480, 16), // optimalBufferCopyOffsetAlignment
        (488, 4),
        (496, 64), // nonCoherentAtomSize
    ] {
        out.put_u64(base + offset, value);
    }
}

/// `VkPhysicalDeviceFeatures`, with the fields that are true.
fn features() -> Fields<220> {
    let mut out = Fields([0_u8; 220]);
    for index in [
        0,  // robustBufferAccess
        1,  // fullDrawIndexUint32
        2,  // imageCubeArray
        3,  // independentBlend
        7,  // dualSrcBlend
        9,  // multiDrawIndirect
        10, // drawIndirectFirstInstance
        11, // depthClamp
        12, // depthBiasClamp
        13, // fillModeNonSolid
        19, // samplerAnisotropy
        22, // textureCompressionBC
        23, // occlusionQueryPrecise
        25, // vertexPipelineStoresAndAtomics
        26, // fragmentStoresAndAtomics
        37, // shaderClipDistance
    ] {
        out.put_u32(index * 4, 1);
    }
    out
}

/// `VkPhysicalDeviceMemoryProperties`: one heap, and memory the guest can map
/// or not. The second kind is what a driver with memory of its own would have,
/// and programs look for it.
fn memory_properties(size: u64) -> Fields<520> {
    const DEVICE_LOCAL: u32 = 0x1;
    const HOST: u32 = 0x2 | 0x4 | 0x8;
    let mut out = Fields([0_u8; 520]);
    out.put_u32(0, 2);
    out.put_u32(4, DEVICE_LOCAL);
    out.put_u32(12, DEVICE_LOCAL | HOST);
    out.put_u32(260, 1);
    out.put_u64(264, size);
    out.put_u32(272, DEVICE_LOCAL);
    out
}

/// `VkQueueFamilyProperties`: one queue that does everything.
fn queue_family() -> Fields<24> {
    const GRAPHICS_COMPUTE_TRANSFER: u32 = 0x7;
    let mut out = Fields([0_u8; 24]);
    for (offset, value) in [
        (0, GRAPHICS_COMPUTE_TRANSFER),
        (4, 1),
        (8, 64),
        (12, 1),
        (16, 1),
        (20, 1),
    ] {
        out.put_u32(offset, value);
    }
    out
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceProperties`.
fn handle_vk_get_physical_device_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 1)?;
    properties(&describe_gpu().0).write(ctx.engine, out)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceProperties2`. A struct of the chain
/// that WIE does not know is left as it is.
fn handle_vk_get_physical_device_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const ID: u32 = 1_000_071_004;
    const SUBGROUP: u32 = 1_000_094_000;
    const MAINTENANCE_3: u32 = 1_000_168_000;
    const DRIVER: u32 = 1_000_196_000;
    let out = arg(ctx.engine, 1)?;
    let (name, memory) = describe_gpu();
    properties(&name).write(ctx.engine, offset_of(out, 16))?;
    for (kind, address) in chain(ctx.engine, out)? {
        let body = offset_of(address, 16);
        match kind {
            ID => {
                let mut ids = Fields([0_u8; 48]);
                ids.put(0, b"WIE Vulkan gpu 0");
                ids.put(16, b"WIE Vulkan 1.1.0");
                // No LUID: it would have to be that of the DXGI adapter.
                ids.write(ctx.engine, body)?;
            }
            SUBGROUP => {
                let mut subgroup = Fields([0_u8; 16]);
                subgroup.put_u32(0, 32);
                // Basic operations, in compute shaders.
                subgroup.put_u32(4, 0x20);
                subgroup.put_u32(8, 1);
                subgroup.write(ctx.engine, body)?;
            }
            MAINTENANCE_3 => {
                write_u32(ctx.engine, body, 1024)?;
                write_u64(ctx.engine, offset_of(body, 8), memory)?;
            }
            DRIVER => {
                write_u32(ctx.engine, body, 0)?;
                write_bytes(ctx.engine, offset_of(body, 4), &fixed_name::<256>("WIE"))?;
                write_bytes(ctx.engine, offset_of(body, 260), &[0_u8; 260])?;
            }
            _ => {}
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceFeatures`.
fn handle_vk_get_physical_device_features(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 1)?;
    features().write(ctx.engine, out)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceFeatures2`.
fn handle_vk_get_physical_device_features2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const DYNAMIC_RENDERING: u32 = 1_000_044_003;
    const SYNCHRONIZATION_2: u32 = 1_000_314_007;
    let out = arg(ctx.engine, 1)?;
    features().write(ctx.engine, offset_of(out, 16))?;
    for (kind, address) in chain(ctx.engine, out)? {
        if matches!(kind, DYNAMIC_RENDERING | SYNCHRONIZATION_2) {
            write_u32(ctx.engine, offset_of(address, 16), 1)?;
        }
    }
    finish_success(ctx)
}

fn format_properties(
    ctx: &mut HandlerContext<'_>,
    format: u32,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let (images, buffers) = format::features(format);
    // Images are never linear.
    for (offset, flags) in [(0, 0), (4, images), (8, buffers)] {
        write_u32(ctx.engine, offset_of(out, offset), flags)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceFormatProperties`.
fn handle_vk_get_physical_device_format_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (format, out) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    format_properties(ctx, format, out)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceFormatProperties2`.
fn handle_vk_get_physical_device_format_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (format, out) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    format_properties(ctx, format, offset_of(out, 16))
}

/// The body both versions share: `format`, `type`, `tiling` and `usage`.
fn image_format_properties(
    ctx: &mut HandlerContext<'_>,
    [format, dimensions, tiling, usage]: [u32; 4],
    out: u64,
) -> Result<WinApiHandlerResult> {
    const OPTIMAL: u32 = 0;
    const FLAT: u32 = 1;
    const STORAGE: u32 = 0x8;
    const ATTACHMENT: u32 = 0x10 | 0x20;
    let (features, _) = format::features(format);
    // The usage bits that need a feature: sampled, storage, colour, depth.
    let needed = [(0x4, 0x1), (0x8, 0x2), (0x10, 0x80), (0x20, 0x200)];
    let missing = needed
        .iter()
        .any(|(bit, feature)| usage & bit != 0 && features & feature == 0);
    if features == 0 || missing || tiling != OPTIMAL {
        return finish_result(ctx, VK_ERROR_FORMAT_NOT_SUPPORTED);
    }
    let image = largest_image();
    let ([width, height, depth], layers) = match dimensions {
        0 => ([image, 1, 1], 2048),
        2 => ([2048; 3], 1),
        _ => ([image, image, 1], 2048),
    };
    let multisampled = dimensions == FLAT && usage & ATTACHMENT != 0 && usage & STORAGE == 0;
    let mut answer = Fields([0_u8; 32]);
    let levels = width.checked_ilog2().unwrap_or(0) + 1;
    for (offset, value) in [
        (0, width),
        (4, height),
        (8, depth),
        (12, levels),
        (16, layers),
        (20, if multisampled { SAMPLE_COUNTS } else { 1 }),
    ] {
        answer.put_u32(offset, value);
    }
    answer.put_u64(24, 1 << 32);
    answer.write(ctx.engine, out)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceImageFormatProperties`.
fn handle_vk_get_physical_device_image_format_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let asked = [
        u32_arg(ctx, 1)?,
        u32_arg(ctx, 2)?,
        u32_arg(ctx, 3)?,
        u32_arg(ctx, 4)?,
    ];
    let out = arg(ctx.engine, 6)?;
    image_format_properties(ctx, asked, out)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceImageFormatProperties2`.
fn handle_vk_get_physical_device_image_format_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let info = Fields::<40>::read(ctx.engine, info)?;
    let asked = [info.u32(16), info.u32(20), info.u32(24), info.u32(28)];
    image_format_properties(ctx, asked, offset_of(out, 16))
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSparseImageFormatProperties`: no
/// format is sparse.
fn handle_vk_get_physical_device_sparse_image_format_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count = arg(ctx.engine, 6)?;
    write_u32(ctx.engine, count, 0)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetImageSparseMemoryRequirements`.
fn handle_vk_get_image_sparse_memory_requirements(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count = arg(ctx.engine, 2)?;
    write_u32(ctx.engine, count, 0)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceMemoryProperties`.
fn handle_vk_get_physical_device_memory_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 1)?;
    memory_properties(describe_gpu().1).write(ctx.engine, out)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceMemoryProperties2`.
fn handle_vk_get_physical_device_memory_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 1)?;
    memory_properties(describe_gpu().1).write(ctx.engine, offset_of(out, 16))?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceQueueFamilyProperties`.
fn handle_vk_get_physical_device_queue_family_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let families = [queue_family()];
    let _code = write_list(
        ctx.engine,
        count,
        out,
        24,
        &families,
        |engine, at, family| family.write(engine, at),
    )?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceQueueFamilyProperties2`.
fn handle_vk_get_physical_device_queue_family_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let families = [queue_family()];
    let _code = write_list(
        ctx.engine,
        count,
        out,
        40,
        &families,
        |engine, at, family| family.write(engine, offset_of(at, 16)),
    )?;
    finish_success(ctx)
}

// ── Device ─────────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateDevice`.
fn handle_vk_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<72>::read(ctx.engine, info)?;
    let (count, list) = (info.u32(48), info.u64(56));
    if let Some(extension) = unknown_extension(ctx.engine, count, list, DEVICE_EXTENSIONS)? {
        tracing::warn!(target: "wiegui", extension, "vkCreateDevice: no such extension");
        return finish_result(ctx, VK_ERROR_EXTENSION_NOT_PRESENT);
    }
    let device = allocate_dispatchable(ctx.engine, &ctx.heap)?;
    let queue = allocate_dispatchable(ctx.engine, &ctx.heap)?;
    if device == 0 || queue == 0 {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    ctx.state.vulkan().devices.insert(device, queue);
    finish_with_id(ctx, out, device)
}

/// Handles `vulkan-1.dll!vkDestroyDevice`.
fn handle_vk_destroy_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    if let Some(queue) = ctx.state.vulkan().devices.remove(&device) {
        release_dispatchable(ctx.engine, &ctx.heap, device);
        release_dispatchable(ctx.engine, &ctx.heap, queue);
    }
    finish_success(ctx)
}

fn device_queue(ctx: &mut HandlerContext<'_>, out: u64) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let queue = ctx.state.vulkan().devices.get(&device).copied();
    finish_with_id(ctx, out, queue.unwrap_or(0))
}

/// Handles `vulkan-1.dll!vkGetDeviceQueue`.
fn handle_vk_get_device_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 3)?;
    device_queue(ctx, out)
}

/// Handles `vulkan-1.dll!vkGetDeviceQueue2`.
fn handle_vk_get_device_queue2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 2)?;
    device_queue(ctx, out)
}

/// Handles `vulkan-1.dll!vkGetRenderAreaGranularity`: any area will do.
fn handle_vk_get_render_area_granularity(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 2)?;
    write_u32(ctx.engine, out, 1)?;
    write_u32(ctx.engine, offset_of(out, 4), 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetDescriptorSetLayoutSupport`.
fn handle_vk_get_descriptor_set_layout_support(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 2)?;
    write_u32(ctx.engine, offset_of(out, 16), 1)?;
    finish_success(ctx)
}

/// Handles the calls that make an object WIE keeps nothing about. A pipeline
/// layout says what the shaders say again, Metal and WIE each cache what they
/// compile, and one queue needs no semaphores.
fn handle_vk_create_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 3)?;
    let id = ctx.state.vulkan().next_id();
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkGetPipelineCacheData`: the header that every cache
/// starts with, and nothing after it.
fn handle_vk_get_pipeline_cache_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const LENGTH: u32 = 32;
    const VERSION_ONE: u32 = 1;
    let (size, data) = (arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    if data != 0 {
        if u64_at(ctx.engine, size, 0)? < u64::from(LENGTH) {
            write_u64(ctx.engine, size, 0)?;
            return finish_result(ctx, VK_INCOMPLETE);
        }
        let mut header = Fields([0_u8; 32]);
        header.put_u32(0, LENGTH);
        header.put_u32(4, VERSION_ONE);
        header.put_u32(8, VENDOR_APPLE);
        header.put_u32(12, DEVICE_ID);
        header.put(16, CACHE_ID);
        header.write(ctx.engine, data)?;
    }
    write_u64(ctx.engine, size, LENGTH.into())?;
    finish_success(ctx)
}

/// Handles the calls that have nothing to do. Memory is coherent and stays
/// mapped, an image's bytes are in its texture, and Metal orders the commands of
/// a queue by itself.
fn handle_vk_nothing(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_success(ctx)
}

/// Handlers that only take their second argument out of a table.
macro_rules! destroy {
    ($($handler:ident => $table:ident),+ $(,)?) => {
        $(fn $handler(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
            let object = arg(ctx.engine, 1)?;
            ctx.state.vulkan().$table.remove(&object);
            finish_success(ctx)
        })+
    };
}

destroy! {
    handle_vk_destroy_buffer => buffers,
    handle_vk_destroy_image => images,
    handle_vk_destroy_image_view => image_views,
    handle_vk_destroy_sampler => samplers,
    handle_vk_destroy_shader_module => shader_modules,
    handle_vk_destroy_descriptor_set_layout => set_layouts,
    handle_vk_destroy_render_pass => render_passes,
    handle_vk_destroy_framebuffer => framebuffers,
    handle_vk_destroy_pipeline => pipelines,
    handle_vk_destroy_query_pool => query_pools,
    handle_vk_destroy_fence => fences,
    handle_vk_destroy_event => events,
    handle_vk_destroy_surface_khr => surfaces,
}

// ── Function-address resolution ────────────────────────────────────────────

/// The export a guest means by `name`: an extension's function that became part
/// of Vulkan itself is the same one.
fn export_name(name: &str) -> Option<String> {
    let name = name.to_ascii_lowercase();
    let known = |name: &str| EXPORTS.contains(&name);
    if known(&name) {
        return Some(name);
    }
    let core = name.strip_suffix("khr")?;
    known(core).then(|| core.to_owned())
}

/// Handles `vulkan-1.dll!vkGetInstanceProcAddr` and `vkGetDeviceProcAddr`.
fn handle_vk_get_proc_addr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name = arg(ctx.engine, 1)?;
    let name = read_ansi_lossy(ctx.engine, name, 128)?;
    let (Some(export), Some(mut resolver)) = (
        export_name(&name),
        ctx.state.module_state.import_resolver.clone(),
    ) else {
        tracing::debug!(target: "wiegui", name, "Vulkan: no such function");
        return ctx.finish(0);
    };
    let address = resolver.resolve("vulkan-1.dll", &export, 0);
    ctx.finish(address.unwrap_or(0))
}

// ── Export table ───────────────────────────────────────────────────────────

crate::soft_dispatch::soft_exports! {
    // Instance and physical device
    ("vkenumerateinstanceversion", handle_vk_enumerate_instance_version),
    ("vkcreateinstance", handle_vk_create_instance),
    ("vkdestroyinstance", handle_vk_destroy_instance),
    ("vkenumerateinstanceextensionproperties", handle_vk_enumerate_instance_extension_properties),
    ("vkenumerateinstancelayerproperties", handle_vk_enumerate_instance_layer_properties),
    ("vkenumeratedeviceextensionproperties", handle_vk_enumerate_device_extension_properties),
    ("vkenumeratedevicelayerproperties", handle_vk_enumerate_device_layer_properties),
    ("vkgetinstanceprocaddr", handle_vk_get_proc_addr),
    ("vkgetdeviceprocaddr", handle_vk_get_proc_addr),
    ("vkenumeratephysicaldevices", handle_vk_enumerate_physical_devices),
    ("vkgetphysicaldeviceproperties", handle_vk_get_physical_device_properties),
    ("vkgetphysicaldeviceproperties2", handle_vk_get_physical_device_properties2),
    ("vkgetphysicaldevicefeatures", handle_vk_get_physical_device_features),
    ("vkgetphysicaldevicefeatures2", handle_vk_get_physical_device_features2),
    ("vkgetphysicaldeviceformatproperties", handle_vk_get_physical_device_format_properties),
    ("vkgetphysicaldeviceformatproperties2", handle_vk_get_physical_device_format_properties2),
    ("vkgetphysicaldeviceimageformatproperties", handle_vk_get_physical_device_image_format_properties),
    ("vkgetphysicaldeviceimageformatproperties2", handle_vk_get_physical_device_image_format_properties2),
    ("vkgetphysicaldevicememoryproperties", handle_vk_get_physical_device_memory_properties),
    ("vkgetphysicaldevicememoryproperties2", handle_vk_get_physical_device_memory_properties2),
    ("vkgetphysicaldevicequeuefamilyproperties", handle_vk_get_physical_device_queue_family_properties),
    ("vkgetphysicaldevicequeuefamilyproperties2", handle_vk_get_physical_device_queue_family_properties2),
    ("vkgetphysicaldevicesparseimageformatproperties", handle_vk_get_physical_device_sparse_image_format_properties),
    // Device
    ("vkcreatedevice", handle_vk_create_device),
    ("vkdestroydevice", handle_vk_destroy_device),
    ("vkgetdevicequeue", handle_vk_get_device_queue),
    ("vkgetdevicequeue2", handle_vk_get_device_queue2),
    ("vkdevicewaitidle", sync::handle_vk_wait_idle),
    ("vkgetrenderareagranularity", handle_vk_get_render_area_granularity),
    // Memory, buffers and images
    ("vkallocatememory", memory::handle_vk_allocate_memory),
    ("vkfreememory", memory::handle_vk_free_memory),
    ("vkmapmemory", memory::handle_vk_map_memory),
    ("vkunmapmemory", handle_vk_nothing),
    ("vkflushmappedmemoryranges", handle_vk_nothing),
    ("vkinvalidatemappedmemoryranges", handle_vk_nothing),
    ("vkgetdevicememorycommitment", memory::handle_vk_get_device_memory_commitment),
    ("vkcreatebuffer", memory::handle_vk_create_buffer),
    ("vkdestroybuffer", handle_vk_destroy_buffer),
    // Shaders cannot read texels from a buffer: naga has no such type.
    ("vkcreatebufferview", handle_vk_create_name),
    ("vkdestroybufferview", handle_vk_nothing),
    ("vkbindbuffermemory", memory::handle_vk_bind_buffer_memory),
    ("vkbindbuffermemory2", memory::handle_vk_bind_buffer_memory2),
    ("vkgetbuffermemoryrequirements", memory::handle_vk_get_buffer_memory_requirements),
    ("vkgetbuffermemoryrequirements2", memory::handle_vk_get_buffer_memory_requirements2),
    ("vkcreateimage", image::handle_vk_create_image),
    ("vkdestroyimage", handle_vk_destroy_image),
    ("vkbindimagememory", handle_vk_nothing),
    ("vkbindimagememory2", handle_vk_nothing),
    ("vkgetimagememoryrequirements", image::handle_vk_get_image_memory_requirements),
    ("vkgetimagememoryrequirements2", image::handle_vk_get_image_memory_requirements2),
    ("vkgetimagesparsememoryrequirements", handle_vk_get_image_sparse_memory_requirements),
    ("vkgetimagesubresourcelayout", image::handle_vk_get_image_subresource_layout),
    ("vkcreateimageview", image::handle_vk_create_image_view),
    ("vkdestroyimageview", handle_vk_destroy_image_view),
    ("vkcreatesampler", image::handle_vk_create_sampler),
    ("vkdestroysampler", handle_vk_destroy_sampler),
    // Shaders, descriptors, passes and pipelines
    ("vkcreateshadermodule", shader::handle_vk_create_shader_module),
    ("vkdestroyshadermodule", handle_vk_destroy_shader_module),
    ("vkcreatedescriptorsetlayout", descriptor::handle_vk_create_descriptor_set_layout),
    ("vkdestroydescriptorsetlayout", handle_vk_destroy_descriptor_set_layout),
    ("vkgetdescriptorsetlayoutsupport", handle_vk_get_descriptor_set_layout_support),
    ("vkcreatepipelinelayout", handle_vk_create_name),
    ("vkdestroypipelinelayout", handle_vk_nothing),
    ("vkcreatedescriptorpool", descriptor::handle_vk_create_descriptor_pool),
    ("vkdestroydescriptorpool", descriptor::handle_vk_destroy_descriptor_pool),
    ("vkresetdescriptorpool", descriptor::handle_vk_reset_descriptor_pool),
    ("vkallocatedescriptorsets", descriptor::handle_vk_allocate_descriptor_sets),
    ("vkfreedescriptorsets", descriptor::handle_vk_free_descriptor_sets),
    ("vkupdatedescriptorsets", descriptor::handle_vk_update_descriptor_sets),
    ("vkcreaterenderpass", pass::handle_vk_create_render_pass),
    ("vkcreaterenderpass2", pass::handle_vk_create_render_pass2),
    ("vkdestroyrenderpass", handle_vk_destroy_render_pass),
    ("vkcreateframebuffer", pass::handle_vk_create_framebuffer),
    ("vkdestroyframebuffer", handle_vk_destroy_framebuffer),
    ("vkcreatepipelinecache", handle_vk_create_name),
    ("vkdestroypipelinecache", handle_vk_nothing),
    ("vkgetpipelinecachedata", handle_vk_get_pipeline_cache_data),
    ("vkmergepipelinecaches", handle_vk_nothing),
    ("vkcreatecomputepipelines", graphics::handle_vk_create_compute_pipelines),
    ("vkcreategraphicspipelines", graphics::handle_vk_create_graphics_pipelines),
    ("vkdestroypipeline", handle_vk_destroy_pipeline),
    // Queries
    ("vkcreatequerypool", query::handle_vk_create_query_pool),
    ("vkdestroyquerypool", handle_vk_destroy_query_pool),
    ("vkgetquerypoolresults", query::handle_vk_get_query_pool_results),
    ("vkcmdresetquerypool", command::handle_vk_cmd_reset_query_pool),
    ("vkcmdbeginquery", command::handle_vk_cmd_begin_query),
    ("vkcmdendquery", command::handle_vk_cmd_end_query),
    ("vkcmdwritetimestamp", command::handle_vk_cmd_write_timestamp),
    ("vkcmdcopyquerypoolresults", command::handle_vk_cmd_copy_query_pool_results),
    // Command pools and buffers
    ("vkcreatecommandpool", command::handle_vk_create_command_pool),
    ("vkdestroycommandpool", command::handle_vk_destroy_command_pool),
    ("vkresetcommandpool", command::handle_vk_reset_command_pool),
    ("vktrimcommandpool", handle_vk_nothing),
    ("vkallocatecommandbuffers", command::handle_vk_allocate_command_buffers),
    ("vkfreecommandbuffers", command::handle_vk_free_command_buffers),
    ("vkbegincommandbuffer", command::handle_vk_begin_command_buffer),
    ("vkendcommandbuffer", handle_vk_nothing),
    ("vkresetcommandbuffer", command::handle_vk_begin_command_buffer),
    // State
    ("vkcmdbindpipeline", command::handle_vk_cmd_bind_pipeline),
    ("vkcmdbinddescriptorsets", command::handle_vk_cmd_bind_descriptor_sets),
    ("vkcmdpushconstants", command::handle_vk_cmd_push_constants),
    ("vkcmdsetviewport", command::handle_vk_cmd_set_viewport),
    ("vkcmdsetscissor", command::handle_vk_cmd_set_scissor),
    ("vkcmdsetdepthbias", command::handle_vk_cmd_set_depth_bias),
    ("vkcmdsetblendconstants", command::handle_vk_cmd_set_blend_constants),
    ("vkcmdsetstencilcomparemask", command::handle_vk_cmd_set_stencil_compare_mask),
    ("vkcmdsetstencilwritemask", command::handle_vk_cmd_set_stencil_write_mask),
    ("vkcmdsetstencilreference", command::handle_vk_cmd_set_stencil_reference),
    // Lines are one pixel wide and depth has no bounds, as the features say.
    ("vkcmdsetlinewidth", handle_vk_nothing),
    ("vkcmdsetdepthbounds", handle_vk_nothing),
    ("vkcmdbindvertexbuffers", command::handle_vk_cmd_bind_vertex_buffers),
    ("vkcmdbindindexbuffer", command::handle_vk_cmd_bind_index_buffer),
    // Draws, dispatches and copies
    ("vkcmddraw", command::handle_vk_cmd_draw),
    ("vkcmddrawindexed", command::handle_vk_cmd_draw_indexed),
    ("vkcmddrawindirect", command::handle_vk_cmd_draw_indirect),
    ("vkcmddrawindexedindirect", command::handle_vk_cmd_draw_indexed_indirect),
    ("vkcmddispatch", command::handle_vk_cmd_dispatch),
    ("vkcmddispatchindirect", command::handle_vk_cmd_dispatch_indirect),
    ("vkcmdcopybuffer", command::handle_vk_cmd_copy_buffer),
    ("vkcmdfillbuffer", command::handle_vk_cmd_fill_buffer),
    ("vkcmdupdatebuffer", command::handle_vk_cmd_update_buffer),
    ("vkcmdcopybuffertoimage", command::handle_vk_cmd_copy_buffer_to_image),
    ("vkcmdcopyimagetobuffer", command::handle_vk_cmd_copy_image_to_buffer),
    ("vkcmdcopyimage", command::handle_vk_cmd_copy_image),
    ("vkcmdblitimage", command::handle_vk_cmd_blit_image),
    // It takes a multisampled image, and there are none.
    ("vkcmdresolveimage", command::handle_vk_cmd_copy_image),
    ("vkcmdclearcolorimage", command::handle_vk_cmd_clear_image),
    ("vkcmdcleardepthstencilimage", command::handle_vk_cmd_clear_image),
    ("vkcmdclearattachments", command::handle_vk_cmd_clear_attachments),
    // Passes
    ("vkcmdbeginrenderpass", command::handle_vk_cmd_begin_render_pass),
    ("vkcmdbeginrenderpass2", command::handle_vk_cmd_begin_render_pass),
    ("vkcmdnextsubpass", command::handle_vk_cmd_next_subpass),
    ("vkcmdnextsubpass2", command::handle_vk_cmd_next_subpass),
    ("vkcmdendrenderpass", command::handle_vk_cmd_end_pass),
    ("vkcmdendrenderpass2", command::handle_vk_cmd_end_pass),
    ("vkcmdbeginrendering", command::handle_vk_cmd_begin_rendering),
    ("vkcmdendrendering", command::handle_vk_cmd_end_pass),
    ("vkcmdexecutecommands", command::handle_vk_cmd_execute_commands),
    // Synchronization
    ("vkcmdpipelinebarrier", handle_vk_nothing),
    ("vkcmdpipelinebarrier2", handle_vk_nothing),
    ("vkcmdsetevent", command::handle_vk_cmd_set_event),
    ("vkcmdsetevent2", command::handle_vk_cmd_set_event),
    ("vkcmdresetevent", command::handle_vk_cmd_reset_event),
    ("vkcmdresetevent2", command::handle_vk_cmd_reset_event),
    ("vkcmdwaitevents", handle_vk_nothing),
    ("vkcmdwaitevents2", handle_vk_nothing),
    ("vkcreatefence", sync::handle_vk_create_fence),
    ("vkdestroyfence", handle_vk_destroy_fence),
    ("vkresetfences", sync::handle_vk_reset_fences),
    ("vkgetfencestatus", sync::handle_vk_get_fence_status),
    ("vkwaitforfences", sync::handle_vk_wait_for_fences),
    ("vkcreatesemaphore", handle_vk_create_name),
    ("vkdestroysemaphore", handle_vk_nothing),
    ("vkcreateevent", sync::handle_vk_create_event),
    ("vkdestroyevent", handle_vk_destroy_event),
    ("vksetevent", sync::handle_vk_set_event),
    ("vkresetevent", sync::handle_vk_reset_event),
    ("vkgeteventstatus", sync::handle_vk_get_event_status),
    ("vkqueuesubmit", sync::handle_vk_queue_submit),
    ("vkqueuesubmit2", sync::handle_vk_queue_submit2),
    ("vkqueuewaitidle", sync::handle_vk_wait_idle),
    ("vkqueuebindsparse", handle_vk_nothing),
    // Windows
    ("vkcreatewin32surfacekhr", wsi::handle_vk_create_win32_surface_khr),
    ("vkdestroysurfacekhr", handle_vk_destroy_surface_khr),
    ("vkgetphysicaldevicesurfacesupportkhr", wsi::handle_vk_get_physical_device_surface_support_khr),
    ("vkgetphysicaldevicesurfacecapabilitieskhr", wsi::handle_vk_get_physical_device_surface_capabilities_khr),
    ("vkgetphysicaldevicesurfaceformatskhr", wsi::handle_vk_get_physical_device_surface_formats_khr),
    ("vkgetphysicaldevicesurfacepresentmodeskhr", wsi::handle_vk_get_physical_device_surface_present_modes_khr),
    ("vkgetphysicaldevicewin32presentationsupportkhr", wsi::handle_vk_get_physical_device_win32_presentation_support_khr),
    ("vkcreateswapchainkhr", wsi::handle_vk_create_swapchain_khr),
    ("vkdestroyswapchainkhr", wsi::handle_vk_destroy_swapchain_khr),
    ("vkgetswapchainimageskhr", wsi::handle_vk_get_swapchain_images_khr),
    ("vkacquirenextimagekhr", wsi::handle_vk_acquire_next_image_khr),
    ("vkqueuepresentkhr", wsi::handle_vk_queue_present_khr),
    // VK_KHR_display: WIE presents through Win32 surfaces, never direct-to-display.
    ("vkgetphysicaldevicedisplaypropertieskhr", handle_vk_empty_display_list::<1>),
    ("vkgetphysicaldevicedisplayplanepropertieskhr", handle_vk_empty_display_list::<1>),
    ("vkgetdisplayplanesupporteddisplayskhr", handle_vk_empty_display_list::<2>),
    ("vkgetdisplaymodepropertieskhr", handle_vk_empty_display_list::<2>),
    ("vkcreatedisplayplanesurfacekhr", handle_vk_create_display_plane_surface_khr),
}

/// `VK_KHR_display` enumeration calls: write 0 to `*pCount` at argument `COUNT_ARG`.
fn handle_vk_empty_display_list<const COUNT_ARG: usize>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_out = arg(ctx.engine, COUNT_ARG)?;
    if count_out != 0 {
        write_u32(ctx.engine, count_out, 0)?;
    }
    finish_success(ctx)
}

/// `vkCreateDisplayPlaneSurfaceKHR`: no direct-to-display surface is available.
fn handle_vk_create_display_plane_surface_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let surface_out = arg(ctx.engine, 3)?;
    if surface_out != 0 {
        write_u64(ctx.engine, surface_out, 0)?;
    }
    finish_result(ctx, VK_ERROR_EXTENSION_NOT_PRESENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_khr_name_finds_the_core_function() {
        let core = Some("vkcreaterenderpass2".to_owned());
        assert_eq!(export_name("vkCreateRenderPass2"), core);
        assert_eq!(export_name("vkCreateRenderPass2KHR"), core);
        let present = Some("vkqueuepresentkhr".to_owned());
        assert_eq!(export_name("vkQueuePresentKHR"), present);
        assert_eq!(export_name("vkCreateRenderPass2EXT"), None);
        // `GetProcAddress` and the loader's own two must resolve.
        for name in [
            "vkGetInstanceProcAddr",
            "vkGetDeviceProcAddr",
            "vkCreateInstance",
        ] {
            assert!(export_name(name).is_some(), "{name}");
        }
    }

    /// Offsets of vulkan_core.h: a program reads its limits from these.
    #[test]
    fn properties_are_where_the_header_puts_them() {
        let out = properties("GPU");
        assert_eq!(out.u32(0), API_VERSION);
        assert_eq!(&out.0[20..24], b"GPU\0");
        assert_eq!(out.u32(296 + 4), largest_image(), "maxImageDimension2D");
        assert_eq!(
            out.u32(296 + 32),
            MAX_PUSH_CONSTANTS,
            "maxPushConstantsSize"
        );
        assert_eq!(out.u32(296 + 64), 8, "maxBoundDescriptorSets");
        assert!(
            out.u64(296 + 48).is_power_of_two(),
            "bufferImageGranularity"
        );
    }

    #[test]
    fn a_long_name_keeps_its_terminator() {
        assert_eq!(fixed_name::<4>("abcdef"), *b"abc\0");
        assert_eq!(fixed_name::<4>("ab"), *b"ab\0\0");
    }
}
