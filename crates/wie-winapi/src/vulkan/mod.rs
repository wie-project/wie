//! Handles `vulkan-1.dll` and `winevulkan.dll` — the Vulkan 1.2 loader surface.
//!
//! Host strategy: pure Rust (zero `unsafe`, zero C/C++ libraries, no MoltenVK,
//! no `objc2-metal` import). Every GPU operation goes through [`crate::gpu`] →
//! `safe-metal`, and every SPIR-V module is translated to the Metal shading
//! language by `naga` before Metal's own compiler sees it.
//!
//! # The four layers
//!
//! - **Handles.** Vulkan's dispatchable handles are pointer-shaped and some
//!   loaders dereference them (the object-lifetime checks read the ICD magic
//!   word), so `VkInstance`, `VkPhysicalDevice`, `VkDevice`, `VkQueue` and
//!   `VkCommandBuffer` are 16-byte guest-heap blocks whose first eight bytes hold
//!   [`ICD_LOADER_MAGIC`]. Everything non-dispatchable is an opaque non-zero id,
//!   because nothing in the Vulkan API lets a guest dereference one.
//! - **State.** [`VulkanState`] is the process's object tables: one map per
//!   object kind, plus the id source. An id stays valid until its `vkDestroy*`
//!   arrives; the reference counting Vulkan asks of an *application* is the
//!   guest's own.
//! - **Shaders.** `vkCreateShaderModule` parses the SPIR-V with
//!   `naga::front::spv`, translates it with `naga::back::msl`, and hands the
//!   result to `safe_metal::library::Library::from_source`. See [`shader`].
//! - **Execution.** `vkQueueSubmit` walks the command buffer's recorded list and
//!   encodes it into one `safe_metal` command buffer: a render scope becomes a
//!   `RenderEncoder` ([`graphics`]), compute dispatches and blits become a
//!   `ComputeEncoder` / `BlitEncoder`, and the mapped `VkDeviceMemory` is read
//!   back into the guest heap afterwards. See [`command`].
//! - **Rasterisation.** `vkCreateGraphicsPipelines` builds a real
//!   `safe_metal::pipeline::RenderPipelineState` from the vertex and fragment
//!   SPIR-V stages, and `vkCmdDraw` / `vkCmdDrawIndexed` inside a
//!   `vkCmdBeginRenderPass` (or `vkCmdBeginRendering`) scope produce pixels in
//!   the attachment — an offscreen `VkImage`, or the swapchain's own surface,
//!   which `vkQueuePresentKHR` then publishes. See [`graphics`].
//!
//! # What is deliberately not modelled
//!
//! - **Subpasses past zero.** Attachments are resolved from subpass zero, so a
//!   program that draws in a later subpass gets that subpass's formats.
//! - **Query pools are counted, not measured.** Occlusion queries use Metal's
//!   visibility result buffer and pipeline statistics are counted by the host;
//!   a timestamp is the host clock at submission, because `safe_metal` has no
//!   `sampleCountersInBuffer`. See [`query`].
//! - **No sparse resources.** `vkGetPhysicalDeviceSparseImageFormatProperties`
//!   answers with an empty set rather than a fabricated one.
//! - **No device groups.** `vkEnumeratePhysicalDeviceGroups` is not exported.
//!
//! # Why every failure is a `VkResult` and not a `panic!`
//!
//! A handler that panics kills the guest session (the crate's lint policy), so
//! every failure path here returns the documented code — `VK_ERROR_*` for a
//! malformed call, `VK_SUCCESS` for the calls Vulkan says cannot fail.

use std::fmt;
use std::sync::Arc;

use anyhow::{Context, Result};
use foldhash::HashMap;
use wie_cpu::CpuEngine;

use crate::guest_memory::{read_bytes, read_u32, read_u64, write_u32, write_u64};
use crate::guest_string::read_ansi_lossy;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

pub(crate) mod command;
pub(crate) mod graphics;
pub(crate) mod memory;
pub(crate) mod pipeline;
pub(crate) mod query;
pub(crate) mod shader;
pub(crate) mod wsi;

pub(crate) use command::{CommandBufferObject, CommandPool, Event, Fence, Semaphore};
pub(crate) use memory::{BufferObject, DeviceMemory, ImageObject, ImageView, Sampler};
pub(crate) use pipeline::{
    DescriptorPool, DescriptorSet, DescriptorSetLayout, Framebuffer, PipelineCache, PipelineLayout,
    PipelineObject, RenderPass,
};
pub(crate) use query::QueryPool;
pub(crate) use shader::ShaderModule;
pub(crate) use wsi::{Surface, Swapchain};

// ── Handle encoding ────────────────────────────────────────────────────────

/// The word the Vulkan loader expects at the head of a dispatchable handle.
///
/// `vk_loader_common.h` defines `ICD_LOADER_MAGIC` as `0x01CDC0DE`; the loader's
/// object-lifetime checks compare the first pointer-sized word of a handle
/// against it. A handle that fails the comparison makes the loader skip its
/// bookkeeping rather than fault, but the guest then loses the diagnostics it
/// asked for, so the word is stamped rather than left zero.
pub const ICD_LOADER_MAGIC: u64 = 0x01CD_C0DE;

/// Size of one dispatchable-handle block: the magic word and the object kind.
///
/// Vulkan's own handles are one pointer wide. The extra eight bytes carry the
/// kind, so a host-side trace can tell a queue from an instance without a state
/// lookup.
const HANDLE_BLOCK_SIZE: u64 = 16;

/// The five kinds of dispatchable object Vulkan has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchableKind {
    /// `VkInstance`.
    Instance = 1,
    /// `VkPhysicalDevice`.
    PhysicalDevice = 2,
    /// `VkDevice`.
    Device = 3,
    /// `VkQueue`.
    Queue = 4,
    /// `VkCommandBuffer`.
    CommandBuffer = 5,
}

// ── Result codes ───────────────────────────────────────────────────────────

pub(crate) const VK_SUCCESS: i32 = 0;
pub(crate) const VK_NOT_READY: i32 = 1;
pub(crate) const VK_TIMEOUT: i32 = 2;
pub(crate) const VK_EVENT_SET: i32 = 3;
pub(crate) const VK_EVENT_RESET: i32 = 4;
pub(crate) const VK_INCOMPLETE: i32 = 5;
pub(crate) const VK_ERROR_OUT_OF_HOST_MEMORY: i32 = -1;
pub(crate) const VK_ERROR_OUT_OF_DEVICE_MEMORY: i32 = -2;
pub(crate) const VK_ERROR_INITIALIZATION_FAILED: i32 = -3;
pub(crate) const VK_ERROR_DEVICE_LOST: i32 = -4;
pub(crate) const VK_ERROR_MEMORY_MAP_FAILED: i32 = -5;
pub(crate) const VK_ERROR_EXTENSION_NOT_PRESENT: i32 = -7;
pub(crate) const VK_ERROR_INCOMPATIBLE_DRIVER: i32 = -9;
pub(crate) const VK_ERROR_FORMAT_NOT_SUPPORTED: i32 = -11;
pub(crate) const VK_ERROR_UNKNOWN: i32 = -13;
pub(crate) const VK_ERROR_SURFACE_LOST_KHR: i32 = -1_000_000_000;

/// The Vulkan version this host reports: 1.2.0, the newest the state below
/// models end to end (`vkCmdPipelineBarrier2` and `vkCmdBeginRendering` are the
/// two newest things it dispatches).
pub(crate) const API_VERSION: u32 = (1 << 22) | (2 << 12);

/// The driver version, shaped the way a Vulkan driver reports it so a log reads
/// as a driver rather than as zero.
const DRIVER_VERSION: u32 = (1 << 22) | 1;

// ── Small helpers every submodule uses ─────────────────────────────────────

/// A `VkResult` as the guest sees it: the two's-complement 32-bit pattern,
/// zero-extended so `EAX` carries the code and the sign bit survives.
pub(crate) fn vk_result(code: i32) -> u64 {
    u64::from(u32::from_le_bytes(code.to_le_bytes()))
}

/// Canonical tail for a handler that reports a `VkResult`.
pub(crate) fn finish_result(
    ctx: &mut HandlerContext<'_>,
    code: i32,
) -> Result<WinApiHandlerResult> {
    ctx.finish(vk_result(code))
}

/// The `VK_SUCCESS` tail — most mutations have nothing to hand back.
pub(crate) fn finish_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_result(ctx, VK_SUCCESS)
}

/// One field address, wrapping exactly as the guest's own pointer arithmetic
/// would rather than faulting the host on an offset a guest chose.
pub(crate) fn offset_of(base: u64, offset: u64) -> u64 {
    base.wrapping_add(offset)
}

/// A `u32` field of the guest struct at `base`.
pub(crate) fn u32_at(engine: &mut dyn CpuEngine, base: u64, offset: u64) -> Result<u32> {
    read_u32(engine, offset_of(base, offset))
        .with_context(|| format!("failed to read +{offset:#x} of the struct at {base:#x}"))
}

/// A `u64` field (or a `size_t`, or a handle) of the guest struct at `base`.
pub(crate) fn u64_at(engine: &mut dyn CpuEngine, base: u64, offset: u64) -> Result<u64> {
    read_u64(engine, offset_of(base, offset))
        .with_context(|| format!("failed to read +{offset:#x} of the struct at {base:#x}"))
}

/// An `f32` field of the guest struct at `base`.
pub(crate) fn f32_at(engine: &mut dyn CpuEngine, base: u64, offset: u64) -> Result<f32> {
    let mut bytes = [0_u8; 4];
    read_bytes(engine, offset_of(base, offset), &mut bytes)?;
    Ok(f32::from_le_bytes(bytes))
}

/// `len` bytes of the guest struct at `base`, starting at `offset`.
pub(crate) fn bytes_at(
    engine: &mut dyn CpuEngine,
    base: u64,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>> {
    let mut bytes = vec![0_u8; len];
    read_bytes(engine, offset_of(base, offset), &mut bytes)?;
    Ok(bytes)
}

/// A fixed-size `char` field holding a NUL-terminated string, as text.
fn fixed_name(engine: &mut dyn CpuEngine, base: u64, offset: u64, capacity: usize) -> String {
    match bytes_at(engine, base, offset, capacity) {
        Ok(bytes) => {
            let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(capacity);
            String::from_utf8_lossy(bytes.get(..end).unwrap_or(&[])).into_owned()
        }
        Err(_) => String::new(),
    }
}

/// Write a fixed-size `char` field: the name, NUL-padded to `capacity`.
fn write_fixed_name(
    engine: &mut dyn CpuEngine,
    base: u64,
    offset: u64,
    capacity: usize,
    name: &str,
) -> Result<()> {
    let mut bytes = vec![0_u8; capacity];
    let source = name.as_bytes();
    let copy = source.len().min(capacity.saturating_sub(1));
    bytes
        .get_mut(..copy)
        .context("name does not fit its guest field")?
        .copy_from_slice(source.get(..copy).unwrap_or(&[]));
    crate::guest_memory::write_bytes(engine, offset_of(base, offset), &bytes)
}

/// Write a flat array of `VkBool32` flags as `1` / `0`.
fn write_flags(engine: &mut dyn CpuEngine, base: u64, offset: u64, flags: &[u32]) -> Result<()> {
    for (index, flag) in flags.iter().enumerate() {
        let slot = u64::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(4))
            .context("VkBool32 array offset overflow")?;
        write_u32(engine, offset_of(base, offset.saturating_add(slot)), *flag)?;
    }
    Ok(())
}

// ── State ──────────────────────────────────────────────────────────────────

/// One `VkInstance` and the physical device it reflects.
///
/// `api_version`, `application` and `extensions` are the record of what the guest
/// asked for: they are what a later `vkEnumerateInstanceExtensionProperties`
/// echo or a trace line reports, and no entry point consults them today.
#[derive(Debug)]
#[expect(
    dead_code,
    reason = "the record of a guest's VkInstanceCreateInfo; see the type docs"
)]
pub(crate) struct Instance {
    /// The `apiVersion` the guest asked for, clamped to [`API_VERSION`].
    pub(crate) api_version: u32,
    /// `pApplicationName`, for the debug log only.
    pub(crate) application: String,
    /// The extensions the guest enabled, lower-cased.
    pub(crate) extensions: Vec<String>,
    /// The physical device handle this instance answers with.
    pub(crate) physical_device: u64,
}

/// The one `VkPhysicalDevice` a process gets.
#[derive(Debug)]
pub(crate) struct PhysicalDevice {
    /// The instance that owns it.
    pub(crate) instance: u64,
    /// `deviceName`, from Metal's device when there is one.
    pub(crate) name: String,
    /// `VkPhysicalDeviceType`: 2 is `DISCRETE_GPU`, which is how a Vulkan
    /// application must treat a unified-memory part it cannot place in a slot.
    pub(crate) device_type: u32,
    /// The largest single allocation, for `VkMemoryHeap.size`.
    pub(crate) memory_size: u64,
}

/// One `VkDevice` and its queue.
pub(crate) struct DeviceObject {
    /// The physical device it was created from.
    pub(crate) physical: u64,
    /// The one `VkQueue` handle.
    pub(crate) queue: u64,
    /// The queue family the guest asked for.
    pub(crate) queue_family: u32,
    /// The process's GPU, when the host has one. `None` means every buffer is
    /// host memory and every dispatch still moves bytes but computes nothing —
    /// the documented CPU fallback.
    #[cfg(target_os = "macos")]
    pub(crate) gpu: Option<Arc<crate::gpu::GpuDevice>>,
}

impl fmt::Debug for DeviceObject {
    /// `GpuDevice` owns a Metal device and its queue, neither of which has a
    /// `Debug` output worth printing; the interesting facts are the handles.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("DeviceObject");
        debug
            .field("physical", &self.physical)
            .field("queue", &self.queue)
            .field("queue_family", &self.queue_family);
        #[cfg(target_os = "macos")]
        debug.field("gpu", &self.gpu.is_some());
        debug.finish()
    }
}

impl DeviceObject {
    /// The GPU this `VkDevice` records into, if any.
    #[cfg(target_os = "macos")]
    pub(crate) fn gpu(&self) -> Option<&Arc<crate::gpu::GpuDevice>> {
        self.gpu.as_ref()
    }
}

/// The process's Vulkan object tables.
///
/// One map per object kind rather than one heterogeneous map: a handler knows
/// which kind it was handed, and `vkGetBufferMemoryRequirements` on an image id
/// must be a *miss*, not a downcast.
#[derive(Default)]
pub struct VulkanState {
    /// Dispatchable handles handed to the guest, and the kind each one names.
    dispatchable: HashMap<u64, DispatchableKind>,
    /// Source of non-dispatchable ids. Starts at 1 so no id is
    /// `VK_NULL_HANDLE`.
    next_id: u64,
    pub(crate) instances: HashMap<u64, Instance>,
    pub(crate) physical_devices: HashMap<u64, PhysicalDevice>,
    pub(crate) devices: HashMap<u64, DeviceObject>,
    pub(crate) shader_modules: HashMap<u64, ShaderModule>,
    pub(crate) memories: HashMap<u64, DeviceMemory>,
    pub(crate) buffers: HashMap<u64, BufferObject>,
    pub(crate) images: HashMap<u64, ImageObject>,
    pub(crate) image_views: HashMap<u64, ImageView>,
    pub(crate) samplers: HashMap<u64, Sampler>,
    pub(crate) set_layouts: HashMap<u64, DescriptorSetLayout>,
    pub(crate) pipeline_layouts: HashMap<u64, PipelineLayout>,
    pub(crate) descriptor_pools: HashMap<u64, DescriptorPool>,
    pub(crate) descriptor_sets: HashMap<u64, DescriptorSet>,
    pub(crate) render_passes: HashMap<u64, RenderPass>,
    pub(crate) framebuffers: HashMap<u64, Framebuffer>,
    pub(crate) pipeline_caches: HashMap<u64, PipelineCache>,
    pub(crate) pipelines: HashMap<u64, PipelineObject>,
    pub(crate) query_pools: HashMap<u64, QueryPool>,
    pub(crate) command_pools: HashMap<u64, CommandPool>,
    pub(crate) command_buffers: HashMap<u64, CommandBufferObject>,
    pub(crate) fences: HashMap<u64, Fence>,
    pub(crate) semaphores: HashMap<u64, Semaphore>,
    pub(crate) events: HashMap<u64, Event>,
    pub(crate) surfaces: HashMap<u64, Surface>,
    pub(crate) swapchains: HashMap<u64, Swapchain>,
}

impl fmt::Debug for VulkanState {
    /// Counts rather than contents: the tables hold GPU objects whose own
    /// `Debug` output is a Metal handle address, which is noise in a trace and
    /// says nothing a `VkResult` log does not.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanState")
            .field("instances", &self.instances.len())
            .field("physical_devices", &self.physical_devices.len())
            .field("devices", &self.devices.len())
            .field("shader_modules", &self.shader_modules.len())
            .field("memories", &self.memories.len())
            .field("buffers", &self.buffers.len())
            .field("images", &self.images.len())
            .field("pipelines", &self.pipelines.len())
            .field("command_buffers", &self.command_buffers.len())
            .field("query_pools", &self.query_pools.len())
            .field("fences", &self.fences.len())
            .field("swapchains", &self.swapchains.len())
            .finish_non_exhaustive()
    }
}

impl VulkanState {
    /// The next non-dispatchable object id.
    pub(crate) fn next_id(&mut self) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        self.next_id
    }

    /// Record a dispatchable handle's kind.
    pub(crate) fn record_dispatchable(&mut self, handle: u64, kind: DispatchableKind) {
        self.dispatchable.insert(handle, kind);
    }

    /// The kind of `handle`, or `None` when it was never created here.
    pub(crate) fn dispatchable_kind(&self, handle: u64) -> Option<DispatchableKind> {
        self.dispatchable.get(&handle).copied()
    }

    /// Forget a dispatchable handle.
    pub(crate) fn forget_dispatchable(&mut self, handle: u64) -> Option<DispatchableKind> {
        self.dispatchable.remove(&handle)
    }

    /// Whether `handle` names a live object of `kind`.
    pub(crate) fn is_dispatchable(&self, handle: u64, kind: DispatchableKind) -> bool {
        self.dispatchable_kind(handle) == Some(kind)
    }

    /// Every live id in one table, in ascending order.
    ///
    /// `vkEnumerate*` promises nothing, but a stable order makes a guest's
    /// second enumeration agree with its first — which a caller relying on
    /// `VK_INCOMPLETE` requires.
    pub(crate) fn collect_ids<K>(table: &HashMap<u64, K>) -> Vec<u64> {
        let mut ids: Vec<u64> = table.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// The device a queue handle belongs to.
    pub(crate) fn device_of_queue(&self, queue: u64) -> Option<u64> {
        self.devices
            .iter()
            .find(|(_, device)| device.queue == queue)
            .map(|(handle, _)| *handle)
    }

    /// The GPU a device handle records into.
    #[cfg(target_os = "macos")]
    pub(crate) fn gpu_of(&self, device: u64) -> Option<Arc<crate::gpu::GpuDevice>> {
        self.devices
            .get(&device)
            .and_then(|record| record.gpu())
            .cloned()
    }

    /// Drop every object an instance owned, as `vkDestroyInstance` must.
    ///
    /// Vulkan requires an application to destroy what it created before the
    /// instance; this is the cleanup of one that did not, so ids a later
    /// instance never sees cannot stay live behind it.
    fn forget_instance_objects(&mut self, instance: u64) {
        let physical: Vec<u64> = self
            .physical_devices
            .iter()
            .filter(|(_, device)| device.instance == instance)
            .map(|(handle, _)| *handle)
            .collect();
        for handle in &physical {
            self.physical_devices.remove(handle);
            self.dispatchable.remove(handle);
        }
        let devices: Vec<u64> = self
            .devices
            .iter()
            .filter(|(_, device)| physical.contains(&device.physical))
            .map(|(handle, _)| *handle)
            .collect();
        for handle in devices {
            self.devices.remove(&handle);
        }
    }
}

// ── Dispatchable handle allocation ─────────────────────────────────────────

/// Allocate one dispatchable handle on the guest heap and stamp its magic word.
///
/// The block is 16 bytes of guest-addressable memory: the first eight hold
/// [`ICD_LOADER_MAGIC`], the next four the object kind. `0` (`VK_NULL_HANDLE`)
/// is the answer when the heap is exhausted, which every caller turns into
/// `VK_ERROR_OUT_OF_HOST_MEMORY`.
pub(crate) fn allocate_dispatchable(
    engine: &mut dyn CpuEngine,
    heap: &Arc<std::sync::Mutex<crate::GuestHeap>>,
    kind: DispatchableKind,
) -> Result<u64> {
    let block = {
        let mut heap = heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        heap.alloc_coherent(engine, HANDLE_BLOCK_SIZE)
    };
    if block == 0 {
        return Ok(0);
    }
    write_u64(engine, block, ICD_LOADER_MAGIC)
        .context("failed to stamp the ICD loader magic word")?;
    write_u32(engine, offset_of(block, 8), u32::from(kind as u8))
        .context("failed to stamp the dispatchable handle kind")?;
    Ok(block)
}

/// Return a dispatchable handle's block to the guest heap.
///
/// A handle this host never allocated must not be freed: the guest heap is the
/// guest's too, and a double free of a block the guest still owns corrupts it.
pub(crate) fn release_dispatchable(
    engine: &mut dyn CpuEngine,
    heap: &Arc<std::sync::Mutex<crate::GuestHeap>>,
    handle: u64,
) {
    if handle == 0 {
        return;
    }
    let mut heap = heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    heap.free_coherent(engine, handle);
}

// ── Extensions ─────────────────────────────────────────────────────────────

/// The instance extensions this host answers for.
///
/// `VK_KHR_get_surface_capabilities2` is deliberately absent: its `…2` entry
/// point is not exported, so advertising the extension would make a guest call
/// a function that is not here.
const INSTANCE_EXTENSIONS: &[&str] = &[
    "VK_KHR_surface",
    "VK_KHR_win32_surface",
    "VK_KHR_get_physical_device_properties2",
];

/// The device extensions this host answers for.
const DEVICE_EXTENSIONS: &[&str] = &[
    "VK_KHR_swapchain",
    "VK_KHR_dynamic_rendering",
    "VK_KHR_synchronization2",
    "VK_KHR_maintenance1",
];

/// `sizeof(VkExtensionProperties)`.
const EXTENSION_PROPERTIES_SIZE: u64 = 260;

/// Write one `VkExtensionProperties` (`extensionName[256]`, `specVersion`).
fn write_extension_properties(
    engine: &mut dyn CpuEngine,
    address: u64,
    name: &str,
    spec_version: u32,
) -> Result<()> {
    write_fixed_name(engine, address, 0, 256, name)?;
    write_u32(engine, offset_of(address, 256), spec_version)
}

/// The `vkEnumerate*ExtensionProperties` body both levels share.
fn enumerate_extensions(
    engine: &mut dyn CpuEngine,
    available: &[&str],
    count_va: u64,
    properties_va: u64,
) -> Result<i32> {
    if count_va == 0 {
        anyhow::bail!("vkEnumerate*ExtensionProperties called with a null pPropertyCount");
    }
    let total = u32::try_from(available.len()).unwrap_or(u32::MAX);
    if properties_va == 0 {
        write_u32(engine, count_va, total)?;
        return Ok(VK_SUCCESS);
    }
    let asked = u32_at(engine, count_va, 0).unwrap_or(0);
    let written = asked.min(total);
    for index in 0..written {
        let Some(name) = available.get(usize::try_from(index).unwrap_or(usize::MAX)) else {
            continue;
        };
        let address = offset_of(
            properties_va,
            u64::from(index).saturating_mul(EXTENSION_PROPERTIES_SIZE),
        );
        write_extension_properties(engine, address, name, 1)?;
    }
    write_u32(engine, count_va, written)?;
    // Vulkan's rule: fewer items written than exist means the caller's buffer was
    // too small, and the answer is `VK_INCOMPLETE` with the count the call wrote.
    Ok(if written < total {
        VK_INCOMPLETE
    } else {
        VK_SUCCESS
    })
}

/// Read `count` guest pointers to NUL-terminated ANSI strings.
fn read_string_array(engine: &mut dyn CpuEngine, count: u32, array_va: u64) -> Result<Vec<String>> {
    let mut names = Vec::new();
    if count == 0 || array_va == 0 {
        return Ok(names);
    }
    // A guest asking for a thousand extensions is a loader probing, not a
    // program; the cap keeps one malformed count from a long loop.
    for index in 0..count.min(256) {
        let slot = u64::from(index).saturating_mul(8);
        let name_va = u64_at(engine, array_va, slot)?;
        if name_va == 0 {
            continue;
        }
        names.push(read_ansi_lossy(engine, name_va, 256)?.to_ascii_lowercase());
    }
    Ok(names)
}

// ── Instance ───────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkEnumerateInstanceVersion`.
fn handle_vk_enumerate_instance_version(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let version_va = arg(ctx.engine, 0)?;
    if version_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    write_u32(ctx.engine, version_va, API_VERSION)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCreateInstance`.
fn handle_vk_create_instance(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let create_info = arg(ctx.engine, 0)?;
    let instance_out = arg(ctx.engine, 2)?;
    if create_info == 0 || instance_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `sType` must be `VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO` (1).
    if u32_at(ctx.engine, create_info, 0)? != 1 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkInstanceCreateInfo`: sType(0) pNext(8) flags(16) pApplicationInfo(24)
    // enabledLayerCount(32) ppEnabledLayerNames(40) enabledExtensionCount(48)
    // ppEnabledExtensionNames(56).
    let application_info = u64_at(ctx.engine, create_info, 24)?;
    let api_version = if application_info == 0 {
        API_VERSION
    } else {
        // `VkApplicationInfo`: … applicationVersion(24) pEngineName(32)
        // engineVersion(40) apiVersion(48).
        match u32_at(ctx.engine, application_info, 48)? {
            0 => API_VERSION,
            requested if requested > API_VERSION => {
                tracing::warn!(
                    target: "wiegui",
                    requested, supported = API_VERSION,
                    "vkCreateInstance asked for a newer Vulkan than this host models"
                );
                return finish_result(ctx, VK_ERROR_INCOMPATIBLE_DRIVER);
            }
            requested => requested,
        }
    };
    let application = if application_info == 0 {
        String::new()
    } else {
        fixed_name(ctx.engine, application_info, 16, 256)
    };

    // Read the argument fields before the call: `ctx.engine` is one `&mut`, so
    // it can be borrowed once per expression and not twice in one argument list.
    let extension_count = u32_at(ctx.engine, create_info, 48)?;
    let extension_names = u64_at(ctx.engine, create_info, 56)?;
    let extensions = read_string_array(ctx.engine, extension_count, extension_names)?;
    for extension in &extensions {
        if !INSTANCE_EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
        {
            tracing::warn!(
                target: "wiegui",
                extension,
                "vkCreateInstance asked for an instance extension this host does not implement"
            );
            return finish_result(ctx, VK_ERROR_EXTENSION_NOT_PRESENT);
        }
    }

    let handle = allocate_dispatchable(ctx.engine, &ctx.heap, DispatchableKind::Instance)?;
    if handle == 0 {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    let physical = allocate_dispatchable(ctx.engine, &ctx.heap, DispatchableKind::PhysicalDevice)?;
    if physical == 0 {
        release_dispatchable(ctx.engine, &ctx.heap, handle);
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }

    let (name, memory_size) = physical_device_description();
    let state = ctx.state.vulkan();
    state.record_dispatchable(handle, DispatchableKind::Instance);
    state.record_dispatchable(physical, DispatchableKind::PhysicalDevice);
    state.instances.insert(
        handle,
        Instance {
            api_version,
            application,
            extensions,
            physical_device: physical,
        },
    );
    state.physical_devices.insert(
        physical,
        PhysicalDevice {
            instance: handle,
            name,
            device_type: 2,
            memory_size,
        },
    );
    write_u64(ctx.engine, instance_out, handle)?;
    finish_success(ctx)
}

/// `deviceName` and the largest allocation the physical device reports.
///
/// Metal answers both when the host has a GPU; without one the answer is the
/// documented CPU fallback, sized to what a host allocation can still take.
fn physical_device_description() -> (String, u64) {
    #[cfg(target_os = "macos")]
    {
        if let Some(gpu) = crate::gpu::shared_gpu() {
            let device = gpu.device();
            return (
                format!("{} (WIE Vulkan)", device.name()),
                device.max_buffer_length(),
            );
        }
    }
    ("WIE Vulkan CPU device".to_owned(), 1 << 31)
}

/// Handles `vulkan-1.dll!vkDestroyInstance`.
fn handle_vk_destroy_instance(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let instance = arg(ctx.engine, 0)?;
    if !ctx
        .state
        .vulkan()
        .is_dispatchable(instance, DispatchableKind::Instance)
    {
        return finish_success(ctx);
    }
    let physical = ctx
        .state
        .vulkan()
        .instances
        .get(&instance)
        .map(|record| record.physical_device);
    ctx.state.vulkan().forget_instance_objects(instance);
    let state = ctx.state.vulkan();
    state.forget_dispatchable(instance);
    state.instances.remove(&instance);
    release_dispatchable(ctx.engine, &ctx.heap, instance);
    if let Some(physical) = physical {
        release_dispatchable(ctx.engine, &ctx.heap, physical);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkEnumerateInstanceExtensionProperties`.
fn handle_vk_enumerate_instance_extension_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = arg(ctx.engine, 1)?;
    let properties_va = arg(ctx.engine, 2)?;
    let code = enumerate_extensions(ctx.engine, INSTANCE_EXTENSIONS, count_va, properties_va)?;
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkEnumerateDeviceExtensionProperties`.
fn handle_vk_enumerate_device_extension_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = arg(ctx.engine, 2)?;
    let properties_va = arg(ctx.engine, 3)?;
    let code = enumerate_extensions(ctx.engine, DEVICE_EXTENSIONS, count_va, properties_va)?;
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkEnumerateInstanceLayerProperties`.
///
/// No layers: the host is the whole implementation, and a guest that enabled a
/// validation layer would get the layer's absent diagnostics but none of its
/// checks.
fn handle_vk_enumerate_instance_layer_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = arg(ctx.engine, 0)?;
    if count_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    write_u32(ctx.engine, count_va, 0)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkEnumerateDeviceLayerProperties`.
fn handle_vk_enumerate_device_layer_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_vk_enumerate_instance_layer_properties(ctx)
}

// ── Physical device ────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkEnumeratePhysicalDevices`.
fn handle_vk_enumerate_physical_devices(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let instance = arg(ctx.engine, 0)?;
    let count_va = arg(ctx.engine, 1)?;
    let devices_va = arg(ctx.engine, 2)?;
    let Some(record) = ctx.state.vulkan().instances.get(&instance) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let physical = record.physical_device;
    if count_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if devices_va == 0 {
        write_u32(ctx.engine, count_va, 1)?;
        return finish_success(ctx);
    }
    if u32_at(ctx.engine, count_va, 0)? == 0 {
        write_u32(ctx.engine, count_va, 0)?;
        return finish_result(ctx, VK_INCOMPLETE);
    }
    write_u64(ctx.engine, devices_va, physical)?;
    write_u32(ctx.engine, count_va, 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceProperties`.
fn handle_vk_get_physical_device_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let out = arg(ctx.engine, 1)?;
    let Some(record) = ctx.state.vulkan().physical_devices.get(&physical) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    write_physical_device_properties(ctx.engine, out, record)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceProperties2`.
///
/// Unwinds `VkPhysicalDeviceProperties2` itself; anything else in the `pNext`
/// chain is left as the caller wrote it, because an unknown struct's contents
/// are that caller's contract and not ours to invent.
fn handle_vk_get_physical_device_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let out = arg(ctx.engine, 1)?;
    let Some(record) = ctx.state.vulkan().physical_devices.get(&physical) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkPhysicalDeviceProperties2`: sType(0) pNext(8) properties(16).
    write_physical_device_properties(ctx.engine, offset_of(out, 16), record)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceFeatures`.
fn handle_vk_get_physical_device_features(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let out = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().physical_devices.contains_key(&physical) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    write_physical_device_features(ctx.engine, out)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceFeatures2`.
fn handle_vk_get_physical_device_features2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let out = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().physical_devices.contains_key(&physical) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkPhysicalDeviceFeatures2`: sType(0) pNext(8) features(16).
    write_physical_device_features(ctx.engine, offset_of(out, 16))?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceFormatProperties`.
fn handle_vk_get_physical_device_format_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let format = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(u32::MAX);
    let out = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().physical_devices.contains_key(&physical) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkFormatProperties`: linearTiling, optimalTiling, buffer features.
    let flags = format_features(format);
    for field in 0..3_u64 {
        write_u32(ctx.engine, offset_of(out, field.saturating_mul(4)), flags)?;
    }
    finish_success(ctx)
}

/// The `VkFormatFeatureFlags` this host reports for `format`.
///
/// Only the formats [`memory::pixel_format`] can back are non-zero: sampled,
/// storage, colour attachment, and both blit directions.
fn format_features(format: u32) -> u32 {
    /// `VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT`.
    const SAMPLED_IMAGE: u32 = 0x0000_0001;
    /// `VK_FORMAT_FEATURE_STORAGE_IMAGE_BIT`.
    const STORAGE_IMAGE: u32 = 0x0000_0002;
    /// `VK_FORMAT_FEATURE_STORAGE_IMAGE_ATOMIC_BIT`.
    const STORAGE_IMAGE_ATOMIC: u32 = 0x0000_0004;
    /// `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT`.
    const COLOR_ATTACHMENT: u32 = 0x0000_0080;
    /// `VK_FORMAT_FEATURE_BLIT_SRC_BIT`.
    const BLIT_SRC: u32 = 0x0000_0100;
    /// `VK_FORMAT_FEATURE_BLIT_DST_BIT`.
    const BLIT_DST: u32 = 0x0000_0200;
    /// `VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_LINEAR_BIT`.
    const FILTER_LINEAR: u32 = 0x0000_1000;
    if memory::pixel_format(format).is_some() {
        SAMPLED_IMAGE
            | STORAGE_IMAGE
            | STORAGE_IMAGE_ATOMIC
            | COLOR_ATTACHMENT
            | BLIT_SRC
            | BLIT_DST
            | FILTER_LINEAR
    } else {
        0
    }
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceImageFormatProperties`.
fn handle_vk_get_physical_device_image_format_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let format = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(u32::MAX);
    let out = arg(ctx.engine, 7)?;
    if !ctx.state.vulkan().physical_devices.contains_key(&physical) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if memory::pixel_format(format).is_none() {
        return finish_result(ctx, VK_ERROR_FORMAT_NOT_SUPPORTED);
    }
    // `VkExtent3D maxExtent`: width, height, depth.
    let limit = memory::max_texture_size_2d();
    write_u32(ctx.engine, out, limit)?;
    write_u32(ctx.engine, offset_of(out, 4), limit)?;
    write_u32(ctx.engine, offset_of(out, 8), 1)?;
    // `maxMipLevels`, `maxArrayLayers`.
    write_u32(ctx.engine, offset_of(out, 12), 15)?;
    write_u32(ctx.engine, offset_of(out, 16), 256)?;
    // `sampleCounts`: `VK_SAMPLE_COUNT_1_BIT` only, like every texture here.
    write_u32(ctx.engine, offset_of(out, 20), 1)?;
    // `maxResourceSize` is a `VkDeviceSize`, so a `u64` at +24.
    write_u64(
        ctx.engine,
        offset_of(out, 24),
        u64::from(limit)
            .saturating_mul(u64::from(limit))
            .saturating_mul(4),
    )?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceMemoryProperties`.
fn handle_vk_get_physical_device_memory_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let out = arg(ctx.engine, 1)?;
    let Some(record) = ctx.state.vulkan().physical_devices.get(&physical) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    write_memory_properties(ctx.engine, out, record.memory_size)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceMemoryProperties2`.
fn handle_vk_get_physical_device_memory_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let out = arg(ctx.engine, 1)?;
    let Some(record) = ctx.state.vulkan().physical_devices.get(&physical) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkPhysicalDeviceMemoryProperties2`: sType(0) pNext(8) memoryProperties(16).
    write_memory_properties(ctx.engine, offset_of(out, 16), record.memory_size)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceQueueFamilyProperties`.
fn handle_vk_get_physical_device_queue_family_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let count_va = arg(ctx.engine, 1)?;
    let properties_va = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().physical_devices.contains_key(&physical) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if properties_va == 0 {
        write_u32(ctx.engine, count_va, 1)?;
        return finish_success(ctx);
    }
    if u32_at(ctx.engine, count_va, 0)? == 0 {
        write_u32(ctx.engine, count_va, 0)?;
        return finish_result(ctx, VK_INCOMPLETE);
    }
    write_queue_family_properties(ctx.engine, properties_va)?;
    write_u32(ctx.engine, count_va, 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceQueueFamilyProperties2`.
fn handle_vk_get_physical_device_queue_family_properties2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let count_va = arg(ctx.engine, 1)?;
    let properties_va = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().physical_devices.contains_key(&physical) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if properties_va == 0 {
        write_u32(ctx.engine, count_va, 1)?;
        return finish_success(ctx);
    }
    if u32_at(ctx.engine, count_va, 0)? == 0 {
        write_u32(ctx.engine, count_va, 0)?;
        return finish_result(ctx, VK_INCOMPLETE);
    }
    // `VkQueueFamilyProperties2`: sType(0) pNext(8) queueFamilyProperties(16).
    write_queue_family_properties(ctx.engine, offset_of(properties_va, 16))?;
    write_u32(ctx.engine, count_va, 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSparseImageFormatProperties`.
///
/// Sparse resources are not modelled, so the answer is the documented one for a
/// format without sparse support: a zero property count.
fn handle_vk_get_physical_device_sparse_image_format_properties(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = arg(ctx.engine, 7)?;
    if count_va != 0 {
        write_u32(ctx.engine, count_va, 0)?;
    }
    finish_success(ctx)
}

// ── Device ─────────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateDevice`.
fn handle_vk_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let device_out = arg(ctx.engine, 4)?;
    if create_info == 0 || device_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().physical_devices.contains_key(&physical) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkDeviceCreateInfo`: sType(0) pNext(8) flags(16) queueCreateInfoCount(20)
    // pQueueCreateInfos(24) enabledLayerCount(32) ppEnabledLayerNames(40)
    // enabledExtensionCount(48) ppEnabledExtensionNames(56) pEnabledFeatures(64).
    if u32_at(ctx.engine, create_info, 0)? != 3 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let queue_family = if u32_at(ctx.engine, create_info, 20)? == 0 {
        0
    } else {
        let queue_info = u64_at(ctx.engine, create_info, 24)?;
        if queue_info == 0 {
            0
        } else {
            // `VkDeviceQueueCreateInfo`: sType(0) pNext(8) flags(16)
            // queueFamilyIndex(20).
            u32_at(ctx.engine, queue_info, 20)?
        }
    };
    let extension_count = u32_at(ctx.engine, create_info, 48)?;
    let extension_names = u64_at(ctx.engine, create_info, 56)?;
    let extensions = read_string_array(ctx.engine, extension_count, extension_names)?;
    for extension in &extensions {
        if !DEVICE_EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
        {
            tracing::warn!(
                target: "wiegui",
                extension,
                "vkCreateDevice asked for a device extension this host does not implement"
            );
            return finish_result(ctx, VK_ERROR_EXTENSION_NOT_PRESENT);
        }
    }

    let handle = allocate_dispatchable(ctx.engine, &ctx.heap, DispatchableKind::Device)?;
    if handle == 0 {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    let queue = allocate_dispatchable(ctx.engine, &ctx.heap, DispatchableKind::Queue)?;
    if queue == 0 {
        release_dispatchable(ctx.engine, &ctx.heap, handle);
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }

    #[cfg(target_os = "macos")]
    let gpu = crate::gpu::shared_gpu();

    let state = ctx.state.vulkan();
    state.record_dispatchable(handle, DispatchableKind::Device);
    state.record_dispatchable(queue, DispatchableKind::Queue);
    state.devices.insert(
        handle,
        DeviceObject {
            physical,
            queue,
            queue_family,
            #[cfg(target_os = "macos")]
            gpu,
        },
    );
    write_u64(ctx.engine, device_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyDevice`.
fn handle_vk_destroy_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    if !ctx
        .state
        .vulkan()
        .is_dispatchable(device, DispatchableKind::Device)
    {
        return finish_success(ctx);
    }
    let queue = ctx
        .state
        .vulkan()
        .devices
        .get(&device)
        .map(|record| record.queue);
    let state = ctx.state.vulkan();
    state.forget_dispatchable(device);
    state.devices.remove(&device);
    // Every object the device owned goes with it. Vulkan requires a program to
    // destroy them first; this is the cleanup of one that did not, so an id a
    // later device allocates cannot collide with a stale entry.
    state.memories.clear();
    state.buffers.clear();
    state.images.clear();
    state.image_views.clear();
    state.samplers.clear();
    state.shader_modules.clear();
    state.set_layouts.clear();
    state.pipeline_layouts.clear();
    state.descriptor_pools.clear();
    state.descriptor_sets.clear();
    state.render_passes.clear();
    state.framebuffers.clear();
    state.pipeline_caches.clear();
    state.pipelines.clear();
    state.query_pools.clear();
    state.command_pools.clear();
    state.command_buffers.clear();
    state.fences.clear();
    state.semaphores.clear();
    state.events.clear();
    state.swapchains.clear();
    release_dispatchable(ctx.engine, &ctx.heap, device);
    if let Some(queue) = queue {
        ctx.state.vulkan().forget_dispatchable(queue);
        release_dispatchable(ctx.engine, &ctx.heap, queue);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetDeviceQueue`.
fn handle_vk_get_device_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let queue_out = arg(ctx.engine, 3)?;
    let Some(record) = ctx.state.vulkan().devices.get(&device) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let queue = record.queue;
    if queue_out != 0 {
        write_u64(ctx.engine, queue_out, queue)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetDeviceQueue2`.
fn handle_vk_get_device_queue2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let queue_out = arg(ctx.engine, 2)?;
    let Some(record) = ctx.state.vulkan().devices.get(&device) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let queue = record.queue;
    if queue_out != 0 {
        write_u64(ctx.engine, queue_out, queue)?;
    }
    finish_success(ctx)
}

// ── Struct writers ─────────────────────────────────────────────────────────

/// Write one `VkPhysicalDeviceProperties` (816 bytes).
fn write_physical_device_properties(
    engine: &mut dyn CpuEngine,
    address: u64,
    record: &PhysicalDevice,
) -> Result<()> {
    write_u32(engine, offset_of(address, 0), API_VERSION)?;
    write_u32(engine, offset_of(address, 4), DRIVER_VERSION)?;
    // `vendorID` 0x1027 is WIE's own placeholder: an id a real vendor claims
    // would send a guest down that vendor's quirk paths.
    write_u32(engine, offset_of(address, 8), 0x1027)?;
    write_u32(engine, offset_of(address, 12), 0x0001)?;
    write_u32(engine, offset_of(address, 16), record.device_type)?;
    write_fixed_name(engine, address, 20, 256, &record.name)?;
    // `pipelineCacheUUID`: all-ones. A zero UUID reads as "no pipeline cache
    // support"; ones say what is true — a cache written here is not portable.
    crate::guest_memory::write_bytes(engine, offset_of(address, 276), &[0xFF_u8; 16])?;
    write_physical_device_limits(engine, offset_of(address, 292))
}

/// Write one `VkPhysicalDeviceLimits` (504 bytes).
///
/// Curated rather than complete: every field a compute program reads carries a
/// real limit of the Metal backend, and the rest stays zero, which Vulkan reads
/// as "unsupported" rather than as a false capability.
fn write_physical_device_limits(engine: &mut dyn CpuEngine, base: u64) -> Result<()> {
    crate::guest_memory::write_bytes(engine, base, &[0_u8; 504])?;
    let limit = memory::max_texture_size_2d();
    // Image extents: 1D, 2D, 3D, cube, array (all `u32`).
    write_u32(engine, offset_of(base, 0), limit.min(4096))?;
    write_u32(engine, offset_of(base, 4), limit)?;
    write_u32(engine, offset_of(base, 8), 2048)?;
    write_u32(engine, offset_of(base, 12), limit)?;
    write_u32(engine, offset_of(base, 16), limit)?;
    write_u32(engine, offset_of(base, 20), 256)?;
    // Texel-buffer elements, then the three buffer ranges and the push-constant
    // budget, then the two allocation counts.
    write_u32(engine, offset_of(base, 24), 65_536)?;
    write_u32(engine, offset_of(base, 28), 65_536)?;
    write_u32(engine, offset_of(base, 32), 134_217_728)?;
    write_u32(engine, offset_of(base, 36), memory::MAX_PUSH_CONSTANT_SIZE)?;
    write_u32(engine, offset_of(base, 40), 4096)?;
    write_u32(engine, offset_of(base, 44), 4000)?;
    // `bufferImageGranularity` and `sparseAddressSpaceSize` are `VkDeviceSize`.
    write_u64(engine, offset_of(base, 48), 1)?;
    write_u64(engine, offset_of(base, 56), 0)?;
    // Descriptor counts: one pipeline layout, and 64 of each binding in a set.
    write_u32(engine, offset_of(base, 64), 8)?;
    for slot in 0..6_u64 {
        write_u32(engine, offset_of(base, 68 + slot * 4), 16)?;
    }
    write_u32(engine, offset_of(base, 92), 64)?;
    for slot in 0..10_u64 {
        write_u32(engine, offset_of(base, 96 + slot * 4), 64)?;
    }
    // Vertex input.
    write_u32(engine, offset_of(base, 116), 32)?;
    write_u32(engine, offset_of(base, 128), 32)?;
    write_u32(engine, offset_of(base, 132), 32)?;
    write_u32(engine, offset_of(base, 136), 2047)?;
    write_u32(engine, offset_of(base, 140), 1024)?;
    write_u32(engine, offset_of(base, 144), 128)?;
    // Fragment output.
    write_u32(engine, offset_of(base, 204), 128)?;
    write_u32(engine, offset_of(base, 208), 8)?;
    write_u32(engine, offset_of(base, 212), 1)?;
    write_u32(engine, offset_of(base, 216), 8)?;
    // Compute: 32 KiB of threadgroup memory, a 65535³ grid, 1024 threads.
    write_u32(engine, offset_of(base, 220), 32_768)?;
    write_u32(engine, offset_of(base, 224), 65_535)?;
    write_u32(engine, offset_of(base, 228), 65_535)?;
    write_u32(engine, offset_of(base, 232), 65_535)?;
    write_u32(engine, offset_of(base, 236), 1024)?;
    write_u32(engine, offset_of(base, 240), 1024)?;
    write_u32(engine, offset_of(base, 244), 1024)?;
    write_u32(engine, offset_of(base, 248), 64)?;
    // Draw and viewport.
    write_u32(engine, offset_of(base, 264), u32::MAX)?;
    write_u32(engine, offset_of(base, 268), 1)?;
    write_u32(engine, offset_of(base, 272), 0x4100_0000)?; // 8.0f
    write_u32(engine, offset_of(base, 276), 0x4180_0000)?; // 16.0f
    write_u32(engine, offset_of(base, 280), 16)?;
    write_u32(engine, offset_of(base, 284), limit)?;
    write_u32(engine, offset_of(base, 288), limit)?;
    write_u32(engine, offset_of(base, 292), 0xC700_0000)?; // -32768.0f
    write_u32(engine, offset_of(base, 296), 0x4700_0000)?; // 32768.0f
    write_u32(engine, offset_of(base, 300), 4)?;
    // Alignment: Metal's own buffer-offset story, 4 bytes for texels.
    write_u64(engine, offset_of(base, 304), 64)?;
    write_u64(engine, offset_of(base, 312), 1)?;
    write_u64(
        engine,
        offset_of(base, 320),
        memory::MIN_STORAGE_BUFFER_OFFSET_ALIGNMENT,
    )?;
    write_u64(engine, offset_of(base, 328), 16)?;
    // Framebuffer extents and sample counts: `VK_SAMPLE_COUNT_1_BIT` only.
    write_u32(engine, offset_of(base, 364), limit)?;
    write_u32(engine, offset_of(base, 368), limit)?;
    write_u32(engine, offset_of(base, 372), 256)?;
    for offset in [376_u64, 380, 384, 388, 396, 400, 404, 408, 412] {
        write_u32(engine, offset_of(base, offset), 1)?;
    }
    write_u32(engine, offset_of(base, 392), 8)?;
    write_u32(engine, offset_of(base, 416), 1)?;
    // `timestampComputeAndGraphics` with a 1 ns period: the state already stamps
    // every submission from a monotonic clock.
    write_u32(engine, offset_of(base, 420), 1)?;
    write_u32(engine, offset_of(base, 424), 0x3F80_0000)?; // 1.0f
    write_u32(engine, offset_of(base, 428), 8)?;
    write_u32(engine, offset_of(base, 432), 8)?;
    write_u32(engine, offset_of(base, 436), 8)?;
    write_u32(engine, offset_of(base, 440), 1)?;
    // `pointSizeRange` / `lineWidthRange` are `float[2]`: 1.0.
    for offset in [444_u64, 448, 452, 456] {
        write_u32(engine, offset_of(base, offset), 0x3F80_0000)?;
    }
    write_u32(engine, offset_of(base, 468), 1)?;
    write_u32(engine, offset_of(base, 472), 1)?;
    write_u64(engine, offset_of(base, 480), 4)?;
    write_u64(engine, offset_of(base, 488), 4)?;
    write_u64(engine, offset_of(base, 496), 64)?;
    Ok(())
}

/// Write one `VkPhysicalDeviceFeatures` (220 bytes).
///
/// Only `robustBufferAccess` is reported. Every shader this host runs is
/// bounds-checked twice — by `naga`'s policies and again by `safe-metal` — so
/// that one is a real guarantee, while a feature the backend cannot honour would
/// be a lie a guest would build on.
fn write_physical_device_features(engine: &mut dyn CpuEngine, address: u64) -> Result<()> {
    let mut flags = [0_u32; 55];
    // The features this host actually implements, by `VkPhysicalDeviceFeatures`
    // field index: `robustBufferAccess` (the checked MSL lowering every
    // translated shader gets), `independentBlend` (each colour attachment
    // carries its own blend state), `occlusionQueryPrecise` (Metal's visibility
    // result buffer counts samples, not pixels), `pipelineStatisticsQuery` (the
    // counters a render scope accumulates) and `inheritedQueries` (a secondary
    // command buffer records the query commands it inherits).
    for index in [0_usize, 3, 23, 24, 54] {
        if let Some(slot) = flags.get_mut(index) {
            *slot = 1;
        }
    }
    write_flags(engine, address, 0, &flags)
}

/// Write one `VkPhysicalDeviceMemoryProperties` (520 bytes).
///
/// Two types, one heap: Apple Silicon's unified memory means a `DEVICE_LOCAL`
/// allocation is also `HOST_VISIBLE | HOST_COHERENT`, which is exactly what
/// makes `StorageMode::Shared` buffers legal here.
pub(crate) fn write_memory_properties(
    engine: &mut dyn CpuEngine,
    address: u64,
    memory_size: u64,
) -> Result<()> {
    /// `VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT`.
    const DEVICE_LOCAL: u32 = 0x0000_0001;
    /// `VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT`.
    const HOST_VISIBLE: u32 = 0x0000_0002;
    /// `VK_MEMORY_PROPERTY_HOST_COHERENT_BIT`.
    const HOST_COHERENT: u32 = 0x0000_0004;
    /// `VK_MEMORY_PROPERTY_HOST_CACHED_BIT`.
    const HOST_CACHED: u32 = 0x0000_0008;

    crate::guest_memory::write_bytes(engine, address, &[0_u8; 520])?;
    write_u32(engine, offset_of(address, 0), 2)?;
    // `memoryTypes[i]` is `{ heapIndex: u32, propertyFlags: u32 }`.
    write_u32(engine, offset_of(address, 4), 0)?;
    write_u32(
        engine,
        offset_of(address, 8),
        DEVICE_LOCAL | HOST_VISIBLE | HOST_COHERENT,
    )?;
    write_u32(engine, offset_of(address, 12), 0)?;
    write_u32(
        engine,
        offset_of(address, 16),
        HOST_VISIBLE | HOST_COHERENT | HOST_CACHED,
    )?;
    // `memoryHeapCount`, then `memoryHeaps[i]` = `{ size: u64, flags: u32 }`.
    write_u32(engine, offset_of(address, 260), 1)?;
    write_u64(engine, offset_of(address, 264), memory_size)?;
    write_u32(engine, offset_of(address, 272), DEVICE_LOCAL)?;
    Ok(())
}

/// Write one `VkQueueFamilyProperties` (24 bytes).
fn write_queue_family_properties(engine: &mut dyn CpuEngine, address: u64) -> Result<()> {
    /// `VK_QUEUE_GRAPHICS_BIT`, `…_COMPUTE_BIT`, `…_TRANSFER_BIT`: one family
    /// for everything, because Metal has one queue and a second family would be
    /// a second name for it.
    const ALL_QUEUE_BITS: u32 = 0x1 | 0x2 | 0x4;
    write_u32(engine, address, ALL_QUEUE_BITS)?;
    write_u32(engine, offset_of(address, 4), 1)?;
    write_u32(engine, offset_of(address, 8), 64)?;
    // `minImageTransferGranularity`: `{ width, height, depth }`, all 1.
    write_u32(engine, offset_of(address, 12), 1)?;
    write_u32(engine, offset_of(address, 16), 1)?;
    write_u32(engine, offset_of(address, 20), 1)?;
    Ok(())
}

// ── Function-address resolution ────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkGetInstanceProcAddr`.
fn handle_vk_get_instance_proc_addr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = arg(ctx.engine, 1)?;
    if name_va == 0 {
        return ctx.finish(0);
    }
    let name = read_ansi_lossy(ctx.engine, name_va, 128)?;
    resolve_export(ctx, &name)
}

/// Handles `vulkan-1.dll!vkGetDeviceProcAddr`.
fn handle_vk_get_device_proc_addr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = arg(ctx.engine, 1)?;
    if name_va == 0 {
        return ctx.finish(0);
    }
    let name = read_ansi_lossy(ctx.engine, name_va, 128)?;
    resolve_export(ctx, &name)
}

/// Answer a guest's `vkGet*ProcAddr` with the fake VA for `name`, or `0`.
///
/// Two conditions hold, and both are checked here rather than by a caller: the
/// name is one of [`EXPORTS`], so no guest gets an address for something this
/// host does not dispatch; and the session has an import resolver, which is what
/// turns a name into the fake VA `dispatch_winapi` recognises. A test fixture
/// with no resolver gets `0` — Vulkan's "not present", not a crash.
pub(crate) fn resolve_export(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<WinApiHandlerResult> {
    let folded = name.to_ascii_lowercase();
    if !EXPORTS.iter().any(|export| *export == folded) {
        return ctx.finish(0);
    }
    let Some(mut resolver) = ctx.state.module_state.import_resolver.clone() else {
        return ctx.finish(0);
    };
    let address = resolver
        .resolve("vulkan-1.dll", name, 0)
        .ok()
        .filter(|address| *address != 0)
        .unwrap_or_default();
    ctx.finish(address)
}

// ── Export table ───────────────────────────────────────────────────────────

crate::soft_dispatch::soft_exports! {
    // Global and instance
    ("vkenumerateinstanceversion", handle_vk_enumerate_instance_version),
    ("vkcreateinstance", handle_vk_create_instance),
    ("vkdestroyinstance", handle_vk_destroy_instance),
    ("vkenumerateinstanceextensionproperties", handle_vk_enumerate_instance_extension_properties),
    ("vkenumerateinstancelayerproperties", handle_vk_enumerate_instance_layer_properties),
    ("vkenumeratedeviceextensionproperties", handle_vk_enumerate_device_extension_properties),
    ("vkenumeratedevicelayerproperties", handle_vk_enumerate_device_layer_properties),
    ("vkgetinstanceprocaddr", handle_vk_get_instance_proc_addr),
    ("vkgetdeviceprocaddr", handle_vk_get_device_proc_addr),
    // Physical device
    ("vkenumeratephysicaldevices", handle_vk_enumerate_physical_devices),
    ("vkgetphysicaldeviceproperties", handle_vk_get_physical_device_properties),
    ("vkgetphysicaldeviceproperties2", handle_vk_get_physical_device_properties2),
    ("vkgetphysicaldevicefeatures", handle_vk_get_physical_device_features),
    ("vkgetphysicaldevicefeatures2", handle_vk_get_physical_device_features2),
    ("vkgetphysicaldeviceformatproperties", handle_vk_get_physical_device_format_properties),
    ("vkgetphysicaldeviceimageformatproperties", handle_vk_get_physical_device_image_format_properties),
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
    ("vkdevicewaitidle", command::handle_vk_device_wait_idle),
    // Memory and buffers
    ("vkallocatememory", memory::handle_vk_allocate_memory),
    ("vkfreememory", memory::handle_vk_free_memory),
    ("vkmapmemory", memory::handle_vk_map_memory),
    ("vkunmapmemory", memory::handle_vk_unmap_memory),
    ("vkflushmappedmemoryranges", memory::handle_vk_flush_mapped_memory_ranges),
    ("vkinvalidatemappedmemoryranges", memory::handle_vk_invalidate_mapped_memory_ranges),
    ("vkgetdevicememorycommitment", memory::handle_vk_get_device_memory_commitment),
    ("vkcreatebuffer", memory::handle_vk_create_buffer),
    ("vkdestroybuffer", memory::handle_vk_destroy_buffer),
    ("vkbindbuffermemory", memory::handle_vk_bind_buffer_memory),
    ("vkbindbuffermemory2", memory::handle_vk_bind_buffer_memory2),
    ("vkgetbuffermemoryrequirements", memory::handle_vk_get_buffer_memory_requirements),
    ("vkgetbuffermemoryrequirements2", memory::handle_vk_get_buffer_memory_requirements2),
    ("vkcreateimage", memory::handle_vk_create_image),
    ("vkdestroyimage", memory::handle_vk_destroy_image),
    ("vkbindimagememory", memory::handle_vk_bind_image_memory),
    ("vkbindimagememory2", memory::handle_vk_bind_image_memory2),
    ("vkgetimagememoryrequirements", memory::handle_vk_get_image_memory_requirements),
    ("vkgetimagememoryrequirements2", memory::handle_vk_get_image_memory_requirements2),
    ("vkgetimagesubresourcelayout", memory::handle_vk_get_image_subresource_layout),
    ("vkcreateimageview", memory::handle_vk_create_image_view),
    ("vkdestroyimageview", memory::handle_vk_destroy_image_view),
    ("vkcreatesampler", memory::handle_vk_create_sampler),
    ("vkdestroysampler", memory::handle_vk_destroy_sampler),
    // Shaders
    ("vkcreateshadermodule", shader::handle_vk_create_shader_module),
    ("vkdestroyshadermodule", shader::handle_vk_destroy_shader_module),
    // Descriptor sets, layouts, and pipelines
    ("vkcreatedescriptorsetlayout", pipeline::handle_vk_create_descriptor_set_layout),
    ("vkdestroydescriptorsetlayout", pipeline::handle_vk_destroy_descriptor_set_layout),
    ("vkcreatepipelinelayout", pipeline::handle_vk_create_pipeline_layout),
    ("vkdestroypipelinelayout", pipeline::handle_vk_destroy_pipeline_layout),
    ("vkcreatedescriptorpool", pipeline::handle_vk_create_descriptor_pool),
    ("vkdestroydescriptorpool", pipeline::handle_vk_destroy_descriptor_pool),
    ("vkresetdescriptorpool", pipeline::handle_vk_reset_descriptor_pool),
    ("vkallocatedescriptorsets", pipeline::handle_vk_allocate_descriptor_sets),
    ("vkfreedescriptorsets", pipeline::handle_vk_free_descriptor_sets),
    ("vkupdatedescriptorsets", pipeline::handle_vk_update_descriptor_sets),
    ("vkcreaterenderpass", pipeline::handle_vk_create_render_pass),
    ("vkcreaterenderpass2", pipeline::handle_vk_create_render_pass2),
    ("vkdestroyrenderpass", pipeline::handle_vk_destroy_render_pass),
    ("vkcreateframebuffer", pipeline::handle_vk_create_framebuffer),
    ("vkdestroyframebuffer", pipeline::handle_vk_destroy_framebuffer),
    ("vkcreatepipelinecache", pipeline::handle_vk_create_pipeline_cache),
    ("vkdestroypipelinecache", pipeline::handle_vk_destroy_pipeline_cache),
    ("vkgetpipelinecachedata", pipeline::handle_vk_get_pipeline_cache_data),
    ("vkmergepipelinecaches", pipeline::handle_vk_merge_pipeline_caches),
    ("vkcreatecomputepipelines", pipeline::handle_vk_create_compute_pipelines),
    ("vkcreategraphicspipelines", pipeline::handle_vk_create_graphics_pipelines),
    ("vkdestroypipeline", pipeline::handle_vk_destroy_pipeline),
    // Query pools
    ("vkcreatequerypool", query::handle_vk_create_query_pool),
    ("vkdestroyquerypool", query::handle_vk_destroy_query_pool),
    ("vkcmdresetquerypool", query::handle_vk_cmd_reset_query_pool),
    ("vkcmdbeginquery", query::handle_vk_cmd_begin_query),
    ("vkcmdendquery", query::handle_vk_cmd_end_query),
    ("vkcmdwritetimestamp", query::handle_vk_cmd_write_timestamp),
    ("vkgetquerypoolresults", query::handle_vk_get_query_pool_results),
    // Command pools and buffers
    ("vkcreatecommandpool", command::handle_vk_create_command_pool),
    ("vkdestroycommandpool", command::handle_vk_destroy_command_pool),
    ("vkresetcommandpool", command::handle_vk_reset_command_pool),
    ("vkallocatecommandbuffers", command::handle_vk_allocate_command_buffers),
    ("vkfreecommandbuffers", command::handle_vk_free_command_buffers),
    ("vkbegincommandbuffer", command::handle_vk_begin_command_buffer),
    ("vkendcommandbuffer", command::handle_vk_end_command_buffer),
    ("vkresetcommandbuffer", command::handle_vk_reset_command_buffer),
    // Recording
    ("vkcmdbindpipeline", command::handle_vk_cmd_bind_pipeline),
    ("vkcmdbinddescriptorsets", command::handle_vk_cmd_bind_descriptor_sets),
    ("vkcmdpushconstants", command::handle_vk_cmd_push_constants),
    ("vkcmddispatch", command::handle_vk_cmd_dispatch),
    ("vkcmddispatchindirect", command::handle_vk_cmd_dispatch_indirect),
    ("vkcmdcopybuffer", command::handle_vk_cmd_copy_buffer),
    ("vkcmdfillbuffer", command::handle_vk_cmd_fill_buffer),
    ("vkcmdupdatebuffer", command::handle_vk_cmd_update_buffer),
    ("vkcmdcopybuffertoimage", command::handle_vk_cmd_copy_buffer_to_image),
    ("vkcmdcopyimagetobuffer", command::handle_vk_cmd_copy_image_to_buffer),
    ("vkcmdcopyimage", command::handle_vk_cmd_copy_image),
    ("vkcmdbeginrenderpass", command::handle_vk_cmd_begin_render_pass),
    ("vkcmdendrenderpass", command::handle_vk_cmd_end_render_pass),
    ("vkcmdbeginrendering", command::handle_vk_cmd_begin_rendering),
    ("vkcmdendrendering", command::handle_vk_cmd_end_rendering),
    ("vkcmdsetviewport", command::handle_vk_cmd_set_viewport),
    ("vkcmdsetscissor", command::handle_vk_cmd_set_scissor),
    ("vkcmdbindvertexbuffers", command::handle_vk_cmd_bind_vertex_buffers),
    ("vkcmdbindindexbuffer", command::handle_vk_cmd_bind_index_buffer),
    ("vkcmddraw", command::handle_vk_cmd_draw),
    ("vkcmddrawindexed", command::handle_vk_cmd_draw_indexed),
    ("vkcmddrawindirect", command::handle_vk_cmd_draw_indirect),
    ("vkcmddrawindexedindirect", command::handle_vk_cmd_draw_indexed_indirect),
    ("vkcmdexecutecommands", command::handle_vk_cmd_execute_commands),
    ("vkcmdpipelinebarrier", command::handle_vk_cmd_pipeline_barrier),
    ("vkcmdpipelinebarrier2", command::handle_vk_cmd_pipeline_barrier2),
    // Synchronization and submission
    ("vkcreatefence", command::handle_vk_create_fence),
    ("vkdestroyfence", command::handle_vk_destroy_fence),
    ("vkresetfences", command::handle_vk_reset_fences),
    ("vkgetfencestatus", command::handle_vk_get_fence_status),
    ("vkwaitforfences", command::handle_vk_wait_for_fences),
    ("vkcreatesemaphore", command::handle_vk_create_semaphore),
    ("vkdestroysemaphore", command::handle_vk_destroy_semaphore),
    ("vkcreateevent", command::handle_vk_create_event),
    ("vkdestroyevent", command::handle_vk_destroy_event),
    ("vksetevent", command::handle_vk_set_event),
    ("vkresetevent", command::handle_vk_reset_event),
    ("vkgeteventstatus", command::handle_vk_get_event_status),
    ("vkqueuesubmit", command::handle_vk_queue_submit),
    ("vkqueuesubmit2", command::handle_vk_queue_submit2),
    ("vkqueuewaitidle", command::handle_vk_queue_wait_idle),
    // Window-system integration
    ("vkcreatewin32surfacekhr", wsi::handle_vk_create_win32_surface_khr),
    ("vkdestroysurfacekhr", wsi::handle_vk_destroy_surface_khr),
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
}

/// Dispatch one `vulkan-1.dll` (or `winevulkan.dll`) export by name.
///
/// `Ok(None)` is the only "not here" answer, and it is exactly what
/// `dispatch_winapi` turns into the unsupported-API bail.
pub fn dispatch_vulkan(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// A handle stand-in for the state tests: the tables key on whatever value
    /// a handler got, so a fixed block per kind is enough and needs no heap.
    fn handle(kind: DispatchableKind) -> u64 {
        u64::from(kind as u8) * 0x1000
    }

    #[test]
    fn a_result_code_keeps_its_sign_bit() {
        assert_eq!(vk_result(VK_SUCCESS), 0);
        assert_eq!(vk_result(VK_ERROR_OUT_OF_HOST_MEMORY), u64::from(u32::MAX));
        assert_eq!(
            vk_result(VK_ERROR_SURFACE_LOST_KHR),
            u64::from((-1_000_000_000_i32) as u32)
        );
        assert_eq!(vk_result(VK_INCOMPLETE), 5);
        // `EAX` carries the code: the low half must be the two's complement.
        assert_eq!(vk_result(VK_ERROR_DEVICE_LOST) & 0xFFFF_FFFF, 0xFFFF_FFFC);
    }

    #[test]
    fn the_export_table_advertises_exactly_what_it_dispatches() {
        assert!(
            EXPORTS.len() >= 110,
            "only {} exports in the census",
            EXPORTS.len()
        );
        assert_eq!(DISPATCH.len(), EXPORTS.len());
        for (index, (name, _)) in DISPATCH.iter().enumerate() {
            assert_eq!(
                EXPORTS.get(index),
                Some(name),
                "the census and the dispatch table disagree at row {index}"
            );
            assert_eq!(
                *name,
                name.to_ascii_lowercase(),
                "{name} must be folded: the scan is case-insensitive"
            );
        }
        // The three entry points a loader needs before it can call anything else.
        for required in [
            "vkcreateinstance",
            "vkgetinstanceprocaddr",
            "vkgetdeviceprocaddr",
        ] {
            assert!(EXPORTS.contains(&required), "{required} is missing");
        }
    }

    #[test]
    fn an_instance_owns_one_physical_device_and_dies_cleanly() {
        let mut state = VulkanState::default();
        let instance = handle(DispatchableKind::Instance);
        let physical = handle(DispatchableKind::PhysicalDevice);
        state.record_dispatchable(instance, DispatchableKind::Instance);
        state.record_dispatchable(physical, DispatchableKind::PhysicalDevice);
        state.instances.insert(
            instance,
            Instance {
                api_version: API_VERSION,
                application: "lifecycle".to_owned(),
                extensions: vec!["vk_khr_surface".to_owned()],
                physical_device: physical,
            },
        );
        state.physical_devices.insert(
            physical,
            PhysicalDevice {
                instance,
                name: "test device".to_owned(),
                device_type: 2,
                memory_size: 1 << 30,
            },
        );

        assert!(state.is_dispatchable(instance, DispatchableKind::Instance));
        assert!(
            !state.is_dispatchable(instance, DispatchableKind::Device),
            "a handle must not answer as a kind it never was"
        );
        assert_eq!(state.instances[&instance].physical_device, physical);

        // Destroying the instance takes its physical device with it, and the
        // physical device's own handle stops resolving.
        state.forget_instance_objects(instance);
        state.forget_dispatchable(instance);
        state.instances.remove(&instance);
        assert!(state.instances.is_empty());
        assert!(state.physical_devices.is_empty());
        assert_eq!(
            state.dispatchable_kind(physical),
            None,
            "a destroyed physical device must not resolve"
        );
    }

    #[test]
    fn a_device_answers_with_one_queue() {
        let mut state = VulkanState::default();
        let device = handle(DispatchableKind::Device);
        let queue = handle(DispatchableKind::Queue);
        state.record_dispatchable(device, DispatchableKind::Device);
        state.record_dispatchable(queue, DispatchableKind::Queue);
        state.devices.insert(
            device,
            DeviceObject {
                physical: 0x10,
                queue,
                queue_family: 0,
                #[cfg(target_os = "macos")]
                gpu: None,
            },
        );
        assert_eq!(state.device_of_queue(queue), Some(device));
        assert_eq!(
            state.device_of_queue(device),
            None,
            "a device handle is not a queue handle"
        );
        assert!(
            !state.devices.contains_key(&queue),
            "a queue handle is not a device handle"
        );
    }

    #[test]
    fn non_dispatchable_ids_start_at_one_and_never_repeat() {
        let mut state = VulkanState::default();
        let first = state.next_id();
        let second = state.next_id();
        assert_eq!(first, 1, "id 0 is VK_NULL_HANDLE");
        assert!(second > first);
        let mut ids: Vec<u64> = (0..64).map(|_| state.next_id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 64, "an id was handed out twice");
    }

    #[test]
    fn enumerating_extension_properties_writes_names_not_just_a_count() {
        let mut engine = crate::test_support::test_engine();
        let count_va = 0x2000;
        let properties_va = 0x3000;
        let total = u32::try_from(INSTANCE_EXTENSIONS.len()).expect("a short list");

        // First call: `pProperties` null asks only for the count.
        let code = enumerate_extensions(&mut engine, INSTANCE_EXTENSIONS, count_va, 0)
            .expect("count query");
        assert_eq!(code, VK_SUCCESS);
        assert_eq!(read_u32(&mut engine, count_va).expect("count"), total);

        // Second call: the caller passes that count and gets the names.
        let code = enumerate_extensions(&mut engine, INSTANCE_EXTENSIONS, count_va, properties_va)
            .expect("full write");
        assert_eq!(code, VK_SUCCESS);

        let mut first = [0_u8; 256];
        crate::guest_memory::read_bytes(&mut engine, properties_va, &mut first)
            .expect("the extension name was written");
        let name = String::from_utf8_lossy(&first);
        assert_eq!(name.trim_end_matches('\0'), "VK_KHR_surface");
        assert_eq!(
            read_u32(&mut engine, properties_va + 256).expect("spec version"),
            1
        );
    }

    #[test]
    fn a_short_capacity_reports_incomplete() {
        let mut engine = crate::test_support::test_engine();
        let count_va = 0x2000;
        write_u32(&mut engine, count_va, 1).expect("capacity");
        let code = enumerate_extensions(&mut engine, INSTANCE_EXTENSIONS, count_va, 0x3000)
            .expect("partial write");
        assert_eq!(code, VK_INCOMPLETE);
        assert_eq!(
            read_u32(&mut engine, count_va).expect("written count"),
            1,
            "the count reports what was written, not what exists"
        );
    }

    #[test]
    fn the_physical_device_structs_fill_the_fields_a_guest_reads() {
        let mut engine = crate::test_support::test_engine();
        let properties = 0x4000;
        let record = PhysicalDevice {
            instance: 1,
            name: "WIE test GPU".to_owned(),
            device_type: 2,
            memory_size: 8 << 30,
        };
        write_physical_device_properties(&mut engine, properties, &record).expect("properties");

        assert_eq!(read_u32(&mut engine, properties).expect("api"), API_VERSION);
        assert_eq!(
            read_u32(&mut engine, properties + 16).expect("type"),
            2,
            "deviceType"
        );
        let mut name = [0_u8; 256];
        crate::guest_memory::read_bytes(&mut engine, properties + 20, &mut name)
            .expect("deviceName");
        assert_eq!(
            String::from_utf8_lossy(&name).trim_end_matches('\0'),
            "WIE test GPU"
        );
        // `limits.maxComputeWorkGroupInvocations` at 292 + 236.
        assert_eq!(
            read_u32(&mut engine, properties + 292 + 236).expect("compute limit"),
            1024
        );

        // The feature set: `robustBufferAccess` only.
        let features = 0x6000;
        write_physical_device_features(&mut engine, features).expect("features");
        assert_eq!(read_u32(&mut engine, features).expect("robust"), 1);
        assert_eq!(
            read_u32(&mut engine, features + 4).expect("fullDrawIndexUint32"),
            0,
            "an unimplemented feature must read as unsupported"
        );

        // Memory: two host-visible types over one heap.
        let memory = 0x7000;
        write_memory_properties(&mut engine, memory, record.memory_size).expect("memory");
        assert_eq!(read_u32(&mut engine, memory).expect("type count"), 2);
        assert_eq!(read_u32(&mut engine, memory + 260).expect("heap count"), 1);
        assert_eq!(
            read_u64(&mut engine, memory + 264).expect("heap size"),
            8 << 30
        );
    }
}
