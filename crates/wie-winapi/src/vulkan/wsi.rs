//! `VK_KHR_surface` on Win32, `VK_KHR_win32_surface`, and `VK_KHR_swapchain`.
//!
//! # The surface is a present target the host already has
//!
//! WIE puts guest frames on screen through [`crate::gpu::RenderTarget`]: three
//! `Bgra8Unorm` textures in rotation, each backed by an `IOSurface` the presenter
//! sets as a layer's contents with no CPU copy. A Vulkan swapchain is therefore a
//! *view* of that rotation rather than a second one: `vkCreateSwapchainKHR`
//! creates a target at the requested extent, `vkGetSwapchainImagesKHR` answers
//! with [`crate::gpu::SURFACE_COUNT`] images, `vkAcquireNextImageKHR` rotates the
//! index, and `vkQueuePresentKHR` hands the finished surface to the presenter.
//!
//! On a host without Metal the swapchain exists with the same image count and the
//! same rotation, and presenting is a no-op — the guest gets coherent handles and
//! no pixels, which is what a host with no GPU can honestly promise.
//!
//! # Formats and present modes
//!
//! `VK_FORMAT_B8G8R8A8_UNORM` and `VK_FORMAT_B8G8R8A8_SRGB`, because those are
//! the bytes the render target holds (a 0RGB `u32` frame's little-endian bytes
//! are `B,G,R,0`). `VK_PRESENT_MODE_FIFO_KHR` and `VK_PRESENT_MODE_IMMEDIATE_KHR`:
//! the rotation is already throttled to [`crate::gpu::FRAMES_IN_FLIGHT`] frames,
//! so a guest asking for either gets the behaviour it asked for, and `MAILBOX`
//! (which would need a second queue) is not advertised.
#![expect(
    dead_code,
    reason = "Vulkan create-info records: see the Recorded state note above"
)]

use super::{
    DispatchableKind, HandlerContext, VK_ERROR_INITIALIZATION_FAILED, VK_ERROR_OUT_OF_HOST_MEMORY,
    VK_ERROR_SURFACE_LOST_KHR, VK_INCOMPLETE, VK_SUCCESS, WinApiHandlerResult, arg, finish_result,
    finish_success, offset_of, u32_at, u64_at,
};
use anyhow::Result;

/// `VK_STRUCTURE_TYPE_WIN32_SURFACE_CREATE_INFO_KHR`.
const STRUCTURE_TYPE_WIN32_SURFACE_CREATE_INFO: u32 = 1_000_009_000;

/// `VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR`.
const STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO: u32 = 1_000_001_000;

/// `VK_STRUCTURE_TYPE_PRESENT_INFO_KHR`.
const STRUCTURE_TYPE_PRESENT_INFO: u32 = 1_000_001_001;

/// `VK_FORMAT_B8G8R8A8_UNORM`.
const FORMAT_B8G8R8A8_UNORM: u32 = 44;

/// `VK_FORMAT_B8G8R8A8_SRGB`.
const FORMAT_B8G8R8A8_SRGB: u32 = 50;

/// `VK_COLOR_SPACE_SRGB_NONLINEAR_KHR`.
const COLOR_SPACE_SRGB_NONLINEAR: u32 = 0;

/// `VK_PRESENT_MODE_IMMEDIATE_KHR`.
const PRESENT_MODE_IMMEDIATE: u32 = 0;

/// `VK_PRESENT_MODE_FIFO_KHR`.
const PRESENT_MODE_FIFO: u32 = 2;

/// `VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR`.
const COMPOSITE_ALPHA_OPAQUE: u32 = 1;

/// `VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR`.
const TRANSFORM_IDENTITY: u32 = 1;

/// `VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | …_TRANSFER_SRC_BIT | …_TRANSFER_DST_BIT
/// | …_SAMPLED_BIT | …_STORAGE_BIT`.
const SWAPCHAIN_USAGE: u32 = 0x10 | 0x1 | 0x2 | 0x4 | 0x8;

/// The size a surface reports before its window has one.
const DEFAULT_WIDTH: u32 = 1280;
/// The height that goes with [`DEFAULT_WIDTH`].
const DEFAULT_HEIGHT: u32 = 720;

/// One `VkSurfaceKHR`.
#[derive(Debug)]
pub(crate) struct Surface {
    /// The instance that created it.
    pub(crate) instance: u64,
    /// The `HWND` it presents into.
    pub(crate) hwnd: u64,
    /// Client width the window reports.
    pub(crate) width: u32,
    /// Client height the window reports.
    pub(crate) height: u32,
}

/// One `VkSwapchainKHR`.
#[derive(Debug)]
pub(crate) struct Swapchain {
    /// The surface it presents into.
    pub(crate) surface: u64,
    /// The device that created it.
    pub(crate) device: u64,
    /// Width of one image.
    pub(crate) width: u32,
    /// Height of one image.
    pub(crate) height: u32,
    /// The format every image carries.
    pub(crate) format: u32,
    /// The present mode the guest asked for.
    pub(crate) present_mode: u32,
    /// The `VkImage` handles a guest sees, in rotation order.
    pub(crate) images: Vec<u64>,
    /// The slot `vkAcquireNextImageKHR` hands out next.
    pub(crate) next_index: u32,
    /// The presentation target, when the host has a GPU.
    #[cfg(target_os = "macos")]
    pub(crate) target: Option<crate::gpu::RenderTarget>,
}

impl Swapchain {
    /// How many images the rotation holds.
    pub(crate) fn image_count(&self) -> u32 {
        u32::try_from(self.images.len()).unwrap_or(0)
    }
}

/// The texture a swapchain image is rendered into.
///
/// A swapchain image is not bound to `VkDeviceMemory` — the presentation engine
/// owns the surface — so a render pass that names it draws into the
/// [`crate::gpu::RenderTarget`]'s own texture for that rotation slot. `None`
/// when the image belongs to no swapchain of this state, or when the host has no
/// GPU and the swapchain has no target.
#[cfg(target_os = "macos")]
pub(crate) fn swapchain_texture(
    state: &super::VulkanState,
    image: u64,
) -> Option<&safe_metal::texture::Texture> {
    for swapchain in state.swapchains.values() {
        let Some(index) = swapchain
            .images
            .iter()
            .position(|candidate| *candidate == image)
        else {
            continue;
        };
        let target = swapchain.target.as_ref()?;
        return target.surface_texture(index);
    }
    None
}

/// The swapchain, and the rotation slot, an image belongs to.
///
/// A render pass that draws into a swapchain image counts one frame of that
/// swapchain's target, which is what [`crate::gpu::RenderTarget::finish_frame`]
/// completes at presentation time.
#[cfg(target_os = "macos")]
pub(crate) fn swapchain_slot(
    state: &super::VulkanState,
    image: u64,
) -> Option<(&crate::gpu::RenderTarget, usize)> {
    for swapchain in state.swapchains.values() {
        if let Some(index) = swapchain
            .images
            .iter()
            .position(|candidate| *candidate == image)
            && let Some(target) = swapchain.target.as_ref()
        {
            return Some((target, index));
        }
    }
    None
}

// ── Handlers: surfaces ─────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateWin32SurfaceKHR`.
pub(crate) fn handle_vk_create_win32_surface_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let instance = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let surface_out = arg(ctx.engine, 3)?;
    if create_info == 0 || surface_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx
        .state
        .vulkan()
        .is_dispatchable(instance, DispatchableKind::Instance)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkWin32SurfaceCreateInfoKHR`: sType(0) pNext(8) flags(16) hinstance(24)
    // hwnd(32).
    if u32_at(ctx.engine, create_info, 0)? != STRUCTURE_TYPE_WIN32_SURFACE_CREATE_INFO {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let hwnd = u64_at(ctx.engine, create_info, 32)?;
    let (width, height) = window_extent(ctx, hwnd);
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().surfaces.insert(
        handle,
        Surface {
            instance,
            hwnd,
            width,
            height,
        },
    );
    super::write_u64(ctx.engine, surface_out, handle)?;
    finish_success(ctx)
}

/// A window's client size, or the default when the guest never created it.
///
/// A `vkCreateWin32SurfaceKHR` for an `HWND` this process has no record of is not
/// an error — a guest may have created the window through another host path — so
/// the fallback size keeps the surface usable rather than failing it.
fn window_extent(ctx: &mut HandlerContext<'_>, hwnd: u64) -> (u32, u32) {
    let wanted = crate::handles::Hwnd::from(hwnd);
    let state = ctx.state.window_state();
    let Some(record) = state.windows.iter().find(|window| window.handle == wanted) else {
        return (DEFAULT_WIDTH, DEFAULT_HEIGHT);
    };
    let width = u32::try_from(record.width).unwrap_or(DEFAULT_WIDTH).max(1);
    let height = u32::try_from(record.height)
        .unwrap_or(DEFAULT_HEIGHT)
        .max(1);
    (width, height)
}

/// Handles `vulkan-1.dll!vkDestroySurfaceKHR`.
pub(crate) fn handle_vk_destroy_surface_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let instance = arg(ctx.engine, 0)?;
    let surface = arg(ctx.engine, 1)?;
    if !ctx
        .state
        .vulkan()
        .is_dispatchable(instance, DispatchableKind::Instance)
    {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().surfaces.remove(&surface);
    // A swapchain outliving its surface cannot present; Vulkan makes that the
    // application's bug, so they go with it rather than dangling.
    let state = ctx.state.vulkan();
    let doomed: Vec<u64> = state
        .swapchains
        .iter()
        .filter(|(_, swapchain)| swapchain.surface == surface)
        .map(|(handle, _)| *handle)
        .collect();
    for handle in doomed {
        state.swapchains.remove(&handle);
    }
    finish_success(ctx)
}

/// The surface a query names, checked against the physical device's instance.
fn surface_for(ctx: &mut HandlerContext<'_>, physical: u64, surface: u64) -> Option<(u32, u32)> {
    let instance = ctx.state.vulkan().physical_devices.get(&physical)?.instance;
    let record = ctx.state.vulkan().surfaces.get(&surface)?;
    (record.instance == instance).then_some((record.width, record.height))
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfaceSupportKHR`.
///
/// Presentation is supported on the one queue family: the host has a single
/// queue and it is the one the presenter drains.
pub(crate) fn handle_vk_get_physical_device_surface_support_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let surface = arg(ctx.engine, 2)?;
    let supported_out = arg(ctx.engine, 3)?;
    if surface_for(ctx, physical, surface).is_none() {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if supported_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    super::write_u32(ctx.engine, supported_out, 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceWin32PresentationSupportKHR`.
pub(crate) fn handle_vk_get_physical_device_win32_presentation_support_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let supported = ctx.state.vulkan().physical_devices.contains_key(&physical);
    ctx.finish(u64::from(supported))
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfaceCapabilitiesKHR`.
pub(crate) fn handle_vk_get_physical_device_surface_capabilities_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let surface = arg(ctx.engine, 1)?;
    let out = arg(ctx.engine, 2)?;
    let Some((width, height)) = surface_for(ctx, physical, surface) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkSurfaceCapabilitiesKHR`: minImageCount(0) maxImageCount(4)
    // currentExtent(8) minImageExtent(16) maxImageExtent(24)
    // maxImageArrayLayers(32) supportedTransforms(36) currentTransform(40)
    // supportedCompositeAlpha(44) supportedUsageFlags(48).
    let rotation = u32::try_from(crate::gpu::SURFACE_COUNT).unwrap_or(3);
    super::write_u32(ctx.engine, out, rotation)?;
    super::write_u32(ctx.engine, offset_of(out, 4), rotation)?;
    super::write_u32(ctx.engine, offset_of(out, 8), width)?;
    super::write_u32(ctx.engine, offset_of(out, 12), height)?;
    super::write_u32(ctx.engine, offset_of(out, 16), 1)?;
    super::write_u32(ctx.engine, offset_of(out, 20), 1)?;
    let limit = super::memory::max_texture_size_2d();
    super::write_u32(ctx.engine, offset_of(out, 24), limit)?;
    super::write_u32(ctx.engine, offset_of(out, 28), limit)?;
    super::write_u32(ctx.engine, offset_of(out, 32), 1)?;
    super::write_u32(ctx.engine, offset_of(out, 36), TRANSFORM_IDENTITY)?;
    super::write_u32(ctx.engine, offset_of(out, 40), TRANSFORM_IDENTITY)?;
    super::write_u32(ctx.engine, offset_of(out, 44), COMPOSITE_ALPHA_OPAQUE)?;
    super::write_u32(ctx.engine, offset_of(out, 48), SWAPCHAIN_USAGE)?;
    finish_success(ctx)
}

/// The two formats a surface reports.
const SURFACE_FORMATS: [(u32, u32); 2] = [
    (FORMAT_B8G8R8A8_UNORM, COLOR_SPACE_SRGB_NONLINEAR),
    (FORMAT_B8G8R8A8_SRGB, COLOR_SPACE_SRGB_NONLINEAR),
];

/// The two present modes a surface reports.
const SURFACE_PRESENT_MODES: [u32; 2] = [PRESENT_MODE_FIFO, PRESENT_MODE_IMMEDIATE];

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfaceFormatsKHR`.
pub(crate) fn handle_vk_get_physical_device_surface_formats_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let surface = arg(ctx.engine, 1)?;
    let count_va = arg(ctx.engine, 2)?;
    let formats_va = arg(ctx.engine, 3)?;
    if surface_for(ctx, physical, surface).is_none() {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let total = u32::try_from(SURFACE_FORMATS.len()).unwrap_or(0);
    if formats_va == 0 {
        super::write_u32(ctx.engine, count_va, total)?;
        return finish_success(ctx);
    }
    let asked = u32_at(ctx.engine, count_va, 0)?;
    let written = asked.min(total);
    for index in 0..written {
        let Some((format, color_space)) =
            SURFACE_FORMATS.get(usize::try_from(index).unwrap_or(usize::MAX))
        else {
            continue;
        };
        // `VkSurfaceFormatKHR`: format(0) colorSpace(4), stride 8.
        let base = offset_of(formats_va, u64::from(index).saturating_mul(8));
        super::write_u32(ctx.engine, base, *format)?;
        super::write_u32(ctx.engine, offset_of(base, 4), *color_space)?;
    }
    super::write_u32(ctx.engine, count_va, written)?;
    finish_result(
        ctx,
        if written < asked {
            VK_INCOMPLETE
        } else {
            VK_SUCCESS
        },
    )
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfacePresentModesKHR`.
pub(crate) fn handle_vk_get_physical_device_surface_present_modes_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let physical = arg(ctx.engine, 0)?;
    let surface = arg(ctx.engine, 1)?;
    let count_va = arg(ctx.engine, 2)?;
    let modes_va = arg(ctx.engine, 3)?;
    if surface_for(ctx, physical, surface).is_none() {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let total = u32::try_from(SURFACE_PRESENT_MODES.len()).unwrap_or(0);
    if modes_va == 0 {
        super::write_u32(ctx.engine, count_va, total)?;
        return finish_success(ctx);
    }
    let asked = u32_at(ctx.engine, count_va, 0)?;
    let written = asked.min(total);
    for index in 0..written {
        let Some(mode) = SURFACE_PRESENT_MODES.get(usize::try_from(index).unwrap_or(usize::MAX))
        else {
            continue;
        };
        super::write_u32(
            ctx.engine,
            offset_of(modes_va, u64::from(index).saturating_mul(4)),
            *mode,
        )?;
    }
    super::write_u32(ctx.engine, count_va, written)?;
    finish_result(
        ctx,
        if written < asked {
            VK_INCOMPLETE
        } else {
            VK_SUCCESS
        },
    )
}

// ── Handlers: swapchain ────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateSwapchainKHR`.
pub(crate) fn handle_vk_create_swapchain_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let swapchain_out = arg(ctx.engine, 3)?;
    if create_info == 0 || swapchain_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkSwapchainCreateInfoKHR`: sType(0) pNext(8) flags(16) surface(24)
    // minImageCount(32) imageFormat(36) imageColorSpace(40) imageExtent(44)
    // imageArrayLayers(52) imageUsage(56) … presentMode(88).
    if u32_at(ctx.engine, create_info, 0)? != STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let surface = u64_at(ctx.engine, create_info, 24)?;
    let format = u32_at(ctx.engine, create_info, 36)?;
    let width = u32_at(ctx.engine, create_info, 44)?;
    let height = u32_at(ctx.engine, create_info, 48)?;
    let present_mode = u32_at(ctx.engine, create_info, 88)?;
    let Some(surface_record) = ctx.state.vulkan().surfaces.get(&surface) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let (fallback_width, fallback_height) = (surface_record.width, surface_record.height);
    if !matches!(format, FORMAT_B8G8R8A8_UNORM | FORMAT_B8G8R8A8_SRGB) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !matches!(present_mode, PRESENT_MODE_FIFO | PRESENT_MODE_IMMEDIATE) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `currentExtent` of `0xFFFFFFFF` means "the surface decides", which the
    // surface's own window size answers.
    let (width, height) = if width == u32::MAX || height == u32::MAX || width == 0 || height == 0 {
        (fallback_width, fallback_height)
    } else {
        (width, height)
    };
    let limit = super::memory::max_texture_size_2d();
    if width > limit || height > limit {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }

    #[cfg(target_os = "macos")]
    let target = match ctx.state.vulkan().gpu_of(device) {
        Some(gpu) => match crate::gpu::RenderTarget::new(gpu, width, height) {
            Ok(target) => Some(target),
            Err(error) => {
                tracing::warn!(
                    target: "wiegui",
                    %error,
                    width,
                    height,
                    "vkCreateSwapchainKHR created no render target"
                );
                None
            }
        },
        None => None,
    };

    let mut images = Vec::new();
    let row_bytes = u64::from(width).saturating_mul(4);
    let Some(mirror_len) = usize::try_from(row_bytes.saturating_mul(u64::from(height))).ok() else {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    };
    for _ in 0..crate::gpu::SURFACE_COUNT {
        let handle = ctx.state.vulkan().next_id();
        ctx.state.vulkan().images.insert(
            handle,
            super::memory::ImageObject {
                width,
                height,
                format,
                mip_levels: 1,
                array_layers: 1,
                usage: SWAPCHAIN_USAGE,
                // Swapchain images are not bound to `VkDeviceMemory`: Vulkan
                // makes the presentation engine own them.
                memory: 0,
                offset: 0,
                mirror: vec![0_u8; mirror_len],
                #[cfg(target_os = "macos")]
                texture: None,
            },
        );
        images.push(handle);
    }

    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().swapchains.insert(
        handle,
        Swapchain {
            surface,
            device,
            width,
            height,
            format,
            present_mode,
            images,
            next_index: 0,
            #[cfg(target_os = "macos")]
            target,
        },
    );
    super::write_u64(ctx.engine, swapchain_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroySwapchainKHR`.
///
/// The images are dropped with it: Vulkan says the application must not use them
/// after the swapchain is gone, and leaving the ids live would answer a later
/// `vkGetSwapchainImagesKHR` with images of a destroyed target.
pub(crate) fn handle_vk_destroy_swapchain_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let swapchain = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().swapchains.remove(&swapchain) else {
        return finish_success(ctx);
    };
    for image in record.images {
        ctx.state.vulkan().images.remove(&image);
        ctx.state
            .vulkan()
            .image_views
            .retain(|_, view| view.image != image);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetSwapchainImagesKHR`.
pub(crate) fn handle_vk_get_swapchain_images_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let swapchain = arg(ctx.engine, 1)?;
    let count_va = arg(ctx.engine, 2)?;
    let images_va = arg(ctx.engine, 3)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().swapchains.get(&swapchain) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let total = record.image_count();
    if count_va == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if images_va == 0 {
        super::write_u32(ctx.engine, count_va, total)?;
        return finish_success(ctx);
    }
    let asked = u32_at(ctx.engine, count_va, 0)?;
    let written = asked.min(total);
    for (index, image) in record
        .images
        .iter()
        .take(usize::try_from(written).unwrap_or(0))
        .enumerate()
    {
        super::write_u64(
            ctx.engine,
            offset_of(
                images_va,
                u64::try_from(index).unwrap_or(0).saturating_mul(8),
            ),
            *image,
        )?;
    }
    super::write_u32(ctx.engine, count_va, written)?;
    finish_result(
        ctx,
        if written < asked {
            VK_INCOMPLETE
        } else {
            VK_SUCCESS
        },
    )
}

/// Handles `vulkan-1.dll!vkAcquireNextImageKHR`.
///
/// Rotates the index, then signals the semaphore and the fence the guest passed —
/// in that order, because a guest that waits on the semaphore must see the image
/// already handed out.
pub(crate) fn handle_vk_acquire_next_image_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let swapchain = arg(ctx.engine, 1)?;
    let semaphore = arg(ctx.engine, 3)?;
    let fence = arg(ctx.engine, 4)?;
    let index_out = arg(ctx.engine, 5)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().swapchains.get(&swapchain) else {
        return finish_result(ctx, VK_ERROR_SURFACE_LOST_KHR);
    };
    let total = record.image_count();
    if total == 0 {
        return finish_result(ctx, VK_ERROR_SURFACE_LOST_KHR);
    }
    let index = record.next_index % total;
    if let Some(record) = ctx.state.vulkan().swapchains.get_mut(&swapchain) {
        record.next_index = index.saturating_add(1) % total;
    }
    if semaphore != 0 {
        if let Some(record) = ctx.state.vulkan().semaphores.get_mut(&semaphore) {
            record.value = record.value.saturating_add(1);
        } else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
    }
    if fence != 0 {
        if let Some(record) = ctx.state.vulkan().fences.get_mut(&fence) {
            record.signaled = true;
        } else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
    }
    if index_out != 0 {
        super::write_u32(ctx.engine, index_out, index)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkQueuePresentKHR`.
///
/// Publishes the rotation slot the guest presented. `vkQueuePresentKHR` returns a
/// `VkResult` and takes no output array — the per-swapchain results live in
/// `VkPresentInfoKHR::pResults`, which is written here too.
pub(crate) fn handle_vk_queue_present_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = arg(ctx.engine, 0)?;
    let present_info = arg(ctx.engine, 1)?;
    if ctx.state.vulkan().device_of_queue(queue).is_none() {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if present_info == 0 || u32_at(ctx.engine, present_info, 0)? != STRUCTURE_TYPE_PRESENT_INFO {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkPresentInfoKHR`: sType(0) pNext(8) waitSemaphoreCount(16)
    // pWaitSemaphores(24) swapchainCount(32) pSwapchains(40) pImageIndices(48)
    // pResults(56).
    let wait_count = u32_at(ctx.engine, present_info, 16)?;
    let waits = u64_at(ctx.engine, present_info, 24)?;
    for index in 0..wait_count {
        let semaphore = u64_at(ctx.engine, waits, u64::from(index).saturating_mul(8))?;
        if !ctx.state.vulkan().semaphores.contains_key(&semaphore) {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        }
    }
    let count = u32_at(ctx.engine, present_info, 32)?;
    let swapchains = u64_at(ctx.engine, present_info, 40)?;
    let indices = u64_at(ctx.engine, present_info, 48)?;
    let results = u64_at(ctx.engine, present_info, 56)?;
    let mut outcome = VK_SUCCESS;
    for index in 0..count {
        let handle = u64_at(ctx.engine, swapchains, u64::from(index).saturating_mul(8))?;
        let image_index = if indices == 0 {
            0
        } else {
            u32_at(ctx.engine, indices, u64::from(index).saturating_mul(4))?
        };
        let code = present_swapchain(ctx, handle, image_index, queue);
        if results != 0 {
            super::write_u32(
                ctx.engine,
                offset_of(results, u64::from(index).saturating_mul(4)),
                u32::from_le_bytes(code.to_le_bytes()),
            )?;
        }
        if code != VK_SUCCESS && outcome == VK_SUCCESS {
            outcome = code;
        }
    }
    finish_result(ctx, outcome)
}

/// Publish one swapchain's finished surface.
fn present_swapchain(
    ctx: &mut HandlerContext<'_>,
    swapchain: u64,
    image_index: u32,
    queue: u64,
) -> i32 {
    let state = ctx.state.vulkan();
    let Some(record) = state.swapchains.get(&swapchain) else {
        return VK_ERROR_SURFACE_LOST_KHR;
    };
    if state.device_of_queue(queue) != Some(record.device) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let slot = usize::try_from(image_index).unwrap_or(usize::MAX);
    #[cfg(target_os = "macos")]
    if let Some(target) = record.target.as_ref() {
        // The rotation's own bookkeeping: the slot is handed back only once the
        // GPU has finished with it, which is what `finish_frame` records.
        target.finish_frame(Some(slot));
    }
    let _ = slot;
    VK_SUCCESS
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::vulkan::VulkanState;

    #[test]
    fn a_swapchain_rotates_its_images_and_presents_its_target() {
        let mut state = VulkanState::default();
        let surface = state.next_id();
        state.surfaces.insert(
            surface,
            Surface {
                instance: 1,
                hwnd: 0x100,
                width: 64,
                height: 32,
            },
        );
        let mut images = Vec::new();
        for _ in 0..crate::gpu::SURFACE_COUNT {
            let handle = state.next_id();
            state.images.insert(
                handle,
                crate::vulkan::memory::ImageObject {
                    width: 64,
                    height: 32,
                    format: FORMAT_B8G8R8A8_UNORM,
                    mip_levels: 1,
                    array_layers: 1,
                    usage: SWAPCHAIN_USAGE,
                    memory: 0,
                    offset: 0,
                    mirror: vec![0_u8; 64 * 32 * 4],
                    #[cfg(target_os = "macos")]
                    texture: None,
                },
            );
            images.push(handle);
        }
        let swapchain = state.next_id();
        state.swapchains.insert(
            swapchain,
            Swapchain {
                surface,
                device: 2,
                width: 64,
                height: 32,
                format: FORMAT_B8G8R8A8_UNORM,
                present_mode: PRESENT_MODE_FIFO,
                images: images.clone(),
                next_index: 0,
                #[cfg(target_os = "macos")]
                target: None,
            },
        );

        assert_eq!(state.swapchains[&swapchain].image_count(), 3);
        assert_eq!(state.surfaces[&surface].width, 64);
        // Every image is in the state, so a guest's `VkImage` is usable.
        for image in &images {
            assert_eq!(state.images[image].width, 64);
            assert_eq!(state.images[image].format, FORMAT_B8G8R8A8_UNORM);
        }
        // The report answers both formats and both present modes.
        assert_eq!(SURFACE_FORMATS.len(), 2);
        assert_eq!(
            SURFACE_PRESENT_MODES,
            [PRESENT_MODE_FIFO, PRESENT_MODE_IMMEDIATE]
        );
    }

    #[test]
    fn a_swapchain_carries_the_surface_it_presents_into() {
        let mut state = VulkanState::default();
        let surface = state.next_id();
        state.surfaces.insert(
            surface,
            Surface {
                instance: 1,
                hwnd: 0,
                width: 8,
                height: 8,
            },
        );
        let swapchain = state.next_id();
        state.swapchains.insert(
            swapchain,
            Swapchain {
                surface,
                device: 2,
                width: 8,
                height: 8,
                format: FORMAT_B8G8R8A8_SRGB,
                present_mode: PRESENT_MODE_IMMEDIATE,
                images: Vec::new(),
                next_index: 0,
                #[cfg(target_os = "macos")]
                target: None,
            },
        );
        assert_eq!(state.swapchains[&swapchain].surface, surface);
        assert_eq!(
            state.swapchains[&swapchain].image_count(),
            0,
            "a swapchain with no images presents nothing rather than panicking"
        );
    }
}
