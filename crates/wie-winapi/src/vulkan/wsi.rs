//! Surfaces and swap chains: a window, and the images shown in it.
//!
//! The images are textures of the chain's own. Presenting copies one to a
//! surface the compositor reads, so the guest may draw into it again at once.

use std::sync::Arc;

use anyhow::Result;
use safe_metal::texture::{PixelFormat, Swizzle, Texture, TextureDescriptor};

use super::format::{self, B8G8R8A8_SRGB, B8G8R8A8_UNORM, Format};
use super::image::{ImageObject, create_texture};
use super::sync::set;
use super::{
    Fields, HandlerContext, VK_ERROR_FORMAT_NOT_SUPPORTED, VK_ERROR_INITIALIZATION_FAILED,
    VK_ERROR_OUT_OF_DATE_KHR, VK_ERROR_OUT_OF_DEVICE_MEMORY, VK_ERROR_SURFACE_LOST_KHR, VK_SUCCESS,
    WinApiHandlerResult, arg, finish_result, finish_success, finish_with_id, offset_of, u32_at,
    u64_at, write_list, write_u32, write_u64,
};
use crate::gpu::RenderTarget;

const PRESENT_IMMEDIATE: u32 = 0;
const PRESENT_FIFO: u32 = 2;

/// How many images a chain has at least.
const FEWEST_IMAGES: u32 = 2;
const MOST_IMAGES: u32 = 8;

/// One `VkSwapchainKHR`.
#[derive(Debug)]
pub(crate) struct Swapchain {
    hwnd: u64,
    images: Vec<u64>,
    /// The image the next acquire hands out.
    next: u32,
    present_mode: u32,
    target: Arc<RenderTarget>,
}

/// The client size of a window, as an image can have it.
fn window_size(ctx: &mut HandlerContext<'_>, hwnd: u64) -> [u32; 2] {
    let (width, height) = crate::user32::misc::window_client_size(ctx.state, hwnd);
    let size = |value: i32| u32::try_from(value).unwrap_or(1).max(1);
    [size(width), size(height)]
}

/// Handles `vulkan-1.dll!vkCreateWin32SurfaceKHR`.
pub(crate) fn handle_vk_create_win32_surface_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let hwnd = u64_at(ctx.engine, info, 32)?;
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.surfaces.insert(id, hwnd);
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfaceSupportKHR`.
pub(crate) fn handle_vk_get_physical_device_surface_support_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 3)?;
    write_u32(ctx.engine, out, 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceWin32PresentationSupportKHR`.
pub(crate) fn handle_vk_get_physical_device_win32_presentation_support_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfaceCapabilitiesKHR`.
pub(crate) fn handle_vk_get_physical_device_surface_capabilities_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const IDENTITY: u32 = 1;
    const OPAQUE: u32 = 1;
    /// Transfers, sampling and colour attachment.
    const USAGE: u32 = 0x1 | 0x2 | 0x4 | 0x10;
    let (surface, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let Some(hwnd) = ctx.state.vulkan().surfaces.get(&surface).copied() else {
        return finish_result(ctx, VK_ERROR_SURFACE_LOST_KHR);
    };
    let [width, height] = window_size(ctx, hwnd);
    let fields = [
        FEWEST_IMAGES,
        MOST_IMAGES,
        // The current, smallest and largest extent: the window's.
        width,
        height,
        width,
        height,
        width,
        height,
        // Layers, transforms, alpha modes and usage.
        1,
        IDENTITY,
        IDENTITY,
        OPAQUE,
        USAGE,
    ];
    for (index, field) in (0_u64..).zip(fields) {
        write_u32(ctx.engine, offset_of(out, index * 4), field)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfaceFormatsKHR`.
pub(crate) fn handle_vk_get_physical_device_surface_formats_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, out) = (arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    let formats = [B8G8R8A8_UNORM, B8G8R8A8_SRGB];
    let code = write_list(ctx.engine, count, out, 8, &formats, |engine, at, format| {
        write_u32(engine, at, *format)?;
        // `VK_COLOR_SPACE_SRGB_NONLINEAR_KHR`.
        write_u32(engine, offset_of(at, 4), 0)
    })?;
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkGetPhysicalDeviceSurfacePresentModesKHR`.
pub(crate) fn handle_vk_get_physical_device_surface_present_modes_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, out) = (arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    let modes = [PRESENT_IMMEDIATE, PRESENT_FIFO];
    let code = write_list(ctx.engine, count, out, 4, &modes, |engine, at, mode| {
        write_u32(engine, at, *mode)
    })?;
    finish_result(ctx, code)
}

/// The textures of a chain. Both formats are held as the unorm one, which is the
/// compositor's; the sRGB one is a view of it.
fn create_images(width: u32, height: u32, count: u32) -> safe_metal::Result<Vec<Texture>> {
    let stored = Format {
        pixel: PixelFormat::Bgra8Unorm,
        swizzle: Swizzle::IDENTITY,
    };
    let shape = TextureDescriptor::new(width, height, stored.pixel);
    (0..count)
        .map(|_| create_texture(stored, &shape, 0, true))
        .collect()
}

/// Handles `vulkan-1.dll!vkCreateSwapchainKHR`.
pub(crate) fn handle_vk_create_swapchain_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<104>::read(ctx.engine, info)?;
    let (width, height) = (info.u32(44), info.u32(48));
    let Some(hwnd) = ctx.state.vulkan().surfaces.get(&info.u64(24)).copied() else {
        return finish_result(ctx, VK_ERROR_SURFACE_LOST_KHR);
    };
    let format = match info.u32(36) {
        wanted @ (B8G8R8A8_UNORM | B8G8R8A8_SRGB) => format::lookup(wanted),
        _ => None,
    };
    let Some(format) = format else {
        return finish_result(ctx, VK_ERROR_FORMAT_NOT_SUPPORTED);
    };
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let count = info.u32(32).clamp(FEWEST_IMAGES, MOST_IMAGES);
    let made = RenderTarget::new(gpu, width, height).and_then(|target| {
        let images = create_images(width, height, count).map_err(|error| error.to_string())?;
        Ok((target, images))
    });
    let (target, textures) = match made {
        Ok(made) => made,
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, width, height, "vkCreateSwapchainKHR");
            return finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY);
        }
    };
    let state = ctx.state.vulkan();
    let mut images = Vec::new();
    for texture in textures {
        let id = state.next_id();
        let texture = Arc::new(texture);
        state.images.insert(id, ImageObject { format, texture });
        images.push(id);
    }
    let id = state.next_id();
    state.swapchains.insert(
        id,
        Swapchain {
            hwnd,
            images,
            next: 0,
            present_mode: info.u32(88),
            target: Arc::new(target),
        },
    );
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkDestroySwapchainKHR`.
pub(crate) fn handle_vk_destroy_swapchain_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let chain = arg(ctx.engine, 1)?;
    let state = ctx.state.vulkan();
    if let Some(chain) = state.swapchains.remove(&chain) {
        for image in chain.images {
            state.images.remove(&image);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetSwapchainImagesKHR`.
pub(crate) fn handle_vk_get_swapchain_images_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (chain, count, out) = (
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
        arg(ctx.engine, 3)?,
    );
    let images = ctx.state.vulkan().swapchains.get(&chain);
    let images = images.map(|chain| chain.images.clone()).unwrap_or_default();
    let code = write_list(ctx.engine, count, out, 8, &images, |engine, at, image| {
        write_u64(engine, at, *image)
    })?;
    finish_result(ctx, code)
}

/// Whether the window still has the size of the chain's images.
fn fits(ctx: &mut HandlerContext<'_>, hwnd: u64, target: &RenderTarget) -> bool {
    let [width, height] = window_size(ctx, hwnd);
    target.matches(width, height)
}

/// Handles `vulkan-1.dll!vkAcquireNextImageKHR`.
///
/// The image is ready at once: what still reads it is ahead of the guest's next
/// draw on the one queue.
pub(crate) fn handle_vk_acquire_next_image_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (chain, fence, out) = (
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 4)?,
        arg(ctx.engine, 5)?,
    );
    let Some(record) = ctx.state.vulkan().swapchains.get(&chain) else {
        return finish_result(ctx, VK_ERROR_SURFACE_LOST_KHR);
    };
    let (hwnd, target) = (record.hwnd, Arc::clone(&record.target));
    if !fits(ctx, hwnd, &target) {
        return finish_result(ctx, VK_ERROR_OUT_OF_DATE_KHR);
    }
    let state = ctx.state.vulkan();
    let mut index = 0;
    if let Some(record) = state.swapchains.get_mut(&chain) {
        index = record.next;
        let count = u32::try_from(record.images.len()).unwrap_or(1).max(1);
        record.next = index.wrapping_add(1).checked_rem(count).unwrap_or(0);
    }
    if let Some(fence) = state.fences.get(&fence) {
        set(fence, true);
    }
    write_u32(ctx.engine, out, index)?;
    finish_success(ctx)
}

/// One image to show.
struct Shown {
    hwnd: u64,
    target: Arc<RenderTarget>,
    texture: Arc<Texture>,
}

/// Handles `vulkan-1.dll!vkQueuePresentKHR`.
pub(crate) fn handle_vk_queue_present_khr(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let info = arg(ctx.engine, 1)?;
    let info = Fields::<64>::read(ctx.engine, info)?;
    let (mut shown, mut paced, mut code) = (Vec::new(), false, VK_SUCCESS);
    for index in 0..u64::from(info.u32(32)) {
        let chain = u64_at(ctx.engine, info.u64(40), index * 8)?;
        let image = u32_at(ctx.engine, info.u64(48), index * 4)?;
        let state = ctx.state.vulkan();
        let found = state.swapchains.get(&chain).and_then(|chain| {
            let image = chain.images.get(usize::try_from(image).ok()?)?;
            let shown = Shown {
                hwnd: chain.hwnd,
                target: Arc::clone(&chain.target),
                texture: Arc::clone(&state.images.get(image)?.texture),
            };
            Some((shown, chain.present_mode == PRESENT_FIFO))
        });
        let result = match found {
            Some((item, fifo)) => {
                let fits = fits(ctx, item.hwnd, &item.target);
                paced |= fifo;
                shown.push(item);
                if fits {
                    VK_SUCCESS
                } else {
                    VK_ERROR_OUT_OF_DATE_KHR
                }
            }
            None => VK_ERROR_SURFACE_LOST_KHR,
        };
        if result != VK_SUCCESS {
            code = result;
        }
        if info.u64(56) != 0 {
            let result = u32::from_le_bytes(result.to_le_bytes());
            write_u32(ctx.engine, offset_of(info.u64(56), index * 4), result)?;
        }
    }
    ctx.unlocked(
        move |_| {
            // This waits for the frame before, which keeps the guest from
            // running ahead of the GPU.
            shown.retain(|item| {
                let done = crate::port::releasing(|| item.target.present_texture(&item.texture));
                done.unwrap_or_else(|error| {
                    tracing::warn!(target: "wiegui", %error, "Vulkan: frame not presented");
                    false
                })
            });
            shown
        },
        move |ctx, shown| {
            for item in shown {
                let hwnd = crate::handles::Hwnd::from(item.hwnd);
                let present = ctx.state.present();
                // Before the frame: the host window is created for the first one.
                present.channel.set_translucent(hwnd, false);
                present.publish_gpu_frame(hwnd, item.target);
            }
            let context = crate::idle::IdleContext::Persistent;
            if code == VK_SUCCESS
                && paced
                && crate::idle::IdlePolicy::from_env_for(context).should_park_sleep()
            {
                let reason = crate::HostParkReason::VBlank;
                return Err(crate::WinApiControlSignal::HostPark { reason }.into());
            }
            finish_result(ctx, code)
        },
    )
}
