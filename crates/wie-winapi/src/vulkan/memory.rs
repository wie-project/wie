//! `VkDeviceMemory` and the buffers bound to it.
//!
//! An allocation is host pages. The guest maps those pages themselves and Metal
//! uses them in place, so a store through a mapped pointer is what the GPU reads
//! next, with no copy, flush or invalidate in between. That is what
//! `HOST_COHERENT` promises, and Apple Silicon's one memory makes it free.
//!
//! Images do not live here: each owns a Metal texture (see [`super::image`]), and
//! the pages bound to it stay untouched, hence never resident.

use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::Result;
use safe_metal::buffer::Buffer;
use wie_cpu::SharedPages;

use super::{
    Fields, HandlerContext, VK_ERROR_INITIALIZATION_FAILED, VK_ERROR_INVALID_EXTERNAL_HANDLE,
    VK_ERROR_MEMORY_MAP_FAILED, VK_ERROR_OUT_OF_DEVICE_MEMORY, VulkanState, WinApiHandlerResult,
    arg, finish_result, finish_success, finish_with_id, offset_of, u32_arg, u64_at, write_u32,
    write_u64,
};

const PAGE_READWRITE: u32 = 0x04;
const MEM_RELEASE: u32 = 0x8000;

/// Both memory types suit every buffer and image.
pub(crate) const MEMORY_TYPES: u32 = 0b11;
/// The type a guest may map.
pub(crate) const MAPPABLE_TYPE: u32 = 1;

/// `VK_WHOLE_SIZE`.
pub(crate) const WHOLE_SIZE: u64 = u64::MAX;

/// What a buffer's offset in its memory is a multiple of: enough for every use
/// Metal has for one.
const BUFFER_ALIGNMENT: u64 = 256;

/// One `VkDeviceMemory`.
#[derive(Debug)]
pub(crate) struct DeviceMemory {
    pub(crate) size: u64,
    memory_type: u32,
    pages: Arc<SharedPages>,
    /// Where the guest sees the pages, once it has mapped them.
    guest: Option<u64>,
    /// The same pages for the GPU, once a buffer is bound.
    buffer: Option<Arc<Buffer>>,
}

impl DeviceMemory {
    pub(crate) fn new(size: u64, memory_type: u32) -> Option<Self> {
        let pages = SharedPages::new(usize::try_from(size).ok()?).ok()?;
        Some(Self {
            size,
            memory_type,
            pages,
            guest: None,
            buffer: None,
        })
    }

    #[expect(
        unsafe_code,
        reason = "the GPU uses the pages in place, which only a raw pointer can say"
    )]
    pub(crate) fn gpu_buffer(&mut self) -> Option<Arc<Buffer>> {
        if self.buffer.is_none() {
            let gpu = crate::gpu::shared_gpu()?;
            let base = NonNull::new(self.pages.host())?;
            let len = u64::try_from(self.pages.len()).ok()?;
            // SAFETY: the pages stay mapped for as long as an `Arc` of them
            // lives, and the buffer is given one.
            let buffer =
                unsafe { Buffer::over_pages(gpu.device(), base, len, Arc::clone(&self.pages)) };
            match buffer {
                Ok(buffer) => self.buffer = Some(Arc::new(buffer)),
                Err(error) => {
                    tracing::warn!(target: "wiegui", %error, len, "Vulkan: no buffer over memory");
                }
            }
        }
        self.buffer.clone()
    }
}

/// One `VkBuffer`: a range of an allocation.
#[derive(Debug)]
pub(crate) struct BufferObject {
    pub(crate) size: u64,
    /// The memory it is bound to, and where it starts there.
    pub(crate) bound: Option<(Arc<Buffer>, u64)>,
}

impl VulkanState {
    /// The Metal buffer behind `buffer`, and where byte `offset` of it is.
    pub(crate) fn buffer_at(&self, buffer: u64, offset: u64) -> Option<(&Buffer, u64)> {
        let record = self.buffers.get(&buffer)?;
        let (memory, start) = record.bound.as_ref()?;
        Some((memory, start.checked_add(offset)?))
    }
}

// ── Memory ─────────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkAllocateMemory`.
pub(crate) fn handle_vk_allocate_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // `VkImportMemoryWin32HandleInfoKHR`.
    const IMPORT_WIN32_HANDLE: u32 = 1_000_073_000;
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    if info == 0 || out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if super::find_in_chain(ctx.engine, info, IMPORT_WIN32_HANDLE)?.is_some() {
        return finish_result(ctx, VK_ERROR_INVALID_EXTERNAL_HANDLE);
    }
    let info = Fields::<32>::read(ctx.engine, info)?;
    let (size, memory_type) = (info.u64(16), info.u32(24));
    if size == 0 || memory_type > MAPPABLE_TYPE {
        return finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY);
    }
    let Some(memory) = DeviceMemory::new(size, memory_type) else {
        return finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY);
    };
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.memories.insert(id, memory);
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkFreeMemory`.
pub(crate) fn handle_vk_free_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = arg(ctx.engine, 1)?;
    let freed = ctx.state.vulkan().memories.remove(&memory);
    if let Some(base) = freed.and_then(|memory| memory.guest) {
        ctx.engine.virtual_free(base, 0, MEM_RELEASE)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkMapMemory`.
///
/// The pages stay mapped until the memory is freed: mapping them again is what
/// a guest that streams through one allocation does all the time.
pub(crate) fn handle_vk_map_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = arg(ctx.engine, 1)?;
    let offset = arg(ctx.engine, 2)?;
    let out = arg(ctx.engine, 5)?;
    let Some(record) = ctx.state.vulkan().memories.get_mut(&memory) else {
        return finish_result(ctx, VK_ERROR_MEMORY_MAP_FAILED);
    };
    if offset >= record.size || out == 0 || record.memory_type != MAPPABLE_TYPE {
        return finish_result(ctx, VK_ERROR_MEMORY_MAP_FAILED);
    }
    let base = match record.guest {
        Some(base) => base,
        None => {
            let pages = &record.pages;
            match ctx
                .engine
                .map_shared(0, pages, 0, pages.len(), PAGE_READWRITE)
            {
                Ok(base) => {
                    record.guest = Some(base);
                    base
                }
                Err(error) => {
                    tracing::warn!(target: "wiegui", %error, "vkMapMemory failed");
                    return finish_result(ctx, VK_ERROR_MEMORY_MAP_FAILED);
                }
            }
        }
    };
    write_u64(ctx.engine, out, offset_of(base, offset))?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetDeviceMemoryCommitment`.
pub(crate) fn handle_vk_get_device_memory_commitment(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (memory, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let size = ctx
        .state
        .vulkan()
        .memories
        .get(&memory)
        .map_or(0, |memory| memory.size);
    write_u64(ctx.engine, out, size)?;
    finish_success(ctx)
}

// ── Buffers ────────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateBuffer`.
pub(crate) fn handle_vk_create_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<56>::read(ctx.engine, info)?;
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.buffers.insert(
        id,
        BufferObject {
            size: info.u64(24),
            bound: None,
        },
    );
    finish_with_id(ctx, out, id)
}

/// Write one `VkMemoryRequirements`.
pub(crate) fn write_requirements(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    size: u64,
    alignment: u64,
) -> Result<()> {
    write_u64(ctx.engine, out, size.next_multiple_of(alignment))?;
    write_u64(ctx.engine, offset_of(out, 8), alignment)?;
    write_u32(ctx.engine, offset_of(out, 16), MEMORY_TYPES)
}

fn buffer_requirements(
    ctx: &mut HandlerContext<'_>,
    buffer: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let size = ctx
        .state
        .vulkan()
        .buffers
        .get(&buffer)
        .map_or(0, |buffer| buffer.size);
    write_requirements(ctx, out, size, BUFFER_ALIGNMENT)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetBufferMemoryRequirements`.
pub(crate) fn handle_vk_get_buffer_memory_requirements(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (buffer, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    buffer_requirements(ctx, buffer, out)
}

/// Handles `vulkan-1.dll!vkGetBufferMemoryRequirements2`.
pub(crate) fn handle_vk_get_buffer_memory_requirements2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let buffer = u64_at(ctx.engine, info, 16)?;
    buffer_requirements(ctx, buffer, offset_of(out, 16))
}

fn bind_buffer(state: &mut VulkanState, buffer: u64, memory: u64, offset: u64) -> i32 {
    let memory = state.memories.get_mut(&memory);
    let (Some(memory), Some(record)) = (
        memory.and_then(DeviceMemory::gpu_buffer),
        state.buffers.get_mut(&buffer),
    ) else {
        return VK_ERROR_OUT_OF_DEVICE_MEMORY;
    };
    record.bound = Some((memory, offset));
    super::VK_SUCCESS
}

/// Handles `vulkan-1.dll!vkBindBufferMemory`.
pub(crate) fn handle_vk_bind_buffer_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (buffer, memory) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let offset = arg(ctx.engine, 3)?;
    let code = bind_buffer(ctx.state.vulkan(), buffer, memory, offset);
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkBindBufferMemory2`.
pub(crate) fn handle_vk_bind_buffer_memory2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, infos) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    let mut code = super::VK_SUCCESS;
    for index in 0..u64::from(count) {
        let info = Fields::<40>::read(ctx.engine, offset_of(infos, index * 40))?;
        let bound = bind_buffer(ctx.state.vulkan(), info.u64(16), info.u64(24), info.u64(32));
        if bound != super::VK_SUCCESS {
            code = bound;
        }
    }
    finish_result(ctx, code)
}

#[cfg(test)]
mod tests {
    use super::DeviceMemory;

    /// What the guest writes in its mapping is what the GPU sees, and the other
    /// way round: they are the same pages.
    #[test]
    fn memory_and_its_gpu_buffer_are_the_same_pages() {
        if crate::gpu::shared_gpu().is_none() {
            return;
        }
        let mut memory = DeviceMemory::new(100_000, 1).expect("pages");
        let buffer = memory.gpu_buffer().expect("a buffer");
        assert!(buffer.len() >= 100_000);
        memory.pages.write(70_000, &[1, 2, 3, 4]);
        let mut read = [0_u8; 4];
        buffer.read_bytes(70_000, &mut read).expect("in range");
        assert_eq!(read, [1, 2, 3, 4]);
        buffer.write_bytes(8, &[9; 4]).expect("in range");
        assert_eq!(memory.pages.read(8, 4), [9; 4]);
    }
}
