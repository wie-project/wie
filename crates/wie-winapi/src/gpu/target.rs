//! One window's offscreen render target: the texture a guest renderer draws
//! into, plus the CPU readback the consumers that need bytes use.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::GpuDevice;
use crate::gdi32::IRect;

/// The texel format every render target uses.
///
/// `Bgra8Unorm`, matching the presenter's staging texture: a 0RGB `u32` frame's
/// little-endian bytes are `B,G,R,0`, so a CPU upload and this target's texels
/// are the same encoding — the blit forces alpha to 1 either way, and a readback
/// is `word & 0x00FF_FFFF`. An `Rgba8` target would swap R and B.
pub const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// `COPY_BYTES_PER_ROW_ALIGNMENT` — the pitch a `copy_texture_to_buffer` (the
/// readback) requires. Not needed for the presenter's upload path, which
/// borrows the frame at its own pitch (`Queue::write_texture`).
const COPY_PITCH_ALIGNMENT: u32 = 256;

/// An offscreen render target for one guest window.
///
/// Sized at the guest's own render resolution (the D3D9 backbuffer, so
/// `WIE_D3D9_SCALE` divides it exactly as on the CPU path). The presenter
/// nearest-scales it into the host window, which is what the CPU path's
/// `stretch_nearest` blit does.
pub struct RenderTarget {
    device: Arc<GpuDevice>,
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// Renders into this texture so far. Bumped by every [`Self::clear`] (and,
    /// later, every draw), and the key the readback cache is validated against:
    /// a consumer that reads the same rendered frame twice pays one readback.
    renders: AtomicU64,
    /// The last readback, tagged with the `renders` value it describes.
    cached_readback: Mutex<Option<(u64, Arc<Vec<u32>>)>>,
}

impl std::fmt::Debug for RenderTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderTarget")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("renders", &self.renders.load(Ordering::Relaxed))
            .finish()
    }
}

impl RenderTarget {
    /// Create a `width`×`height` target on `device`.
    ///
    /// The texture is a render attachment (renderers draw into it), a copy
    /// source (the readback), and sampleable (the presenter's blit). No
    /// `COPY_DST`: nothing uploads into a target.
    ///
    /// # Errors
    ///
    /// `width`/`height` is zero or exceeds the device's texture limit — wgpu
    /// would report that as an uncaptured validation error, so it is refused
    /// here instead.
    pub fn new(device: Arc<GpuDevice>, width: u32, height: u32) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err(format!("render target {width}x{height} has no area"));
        }
        let limit = device.max_texture_dimension_2d();
        if width > limit || height > limit {
            return Err(format!(
                "render target {width}x{height} exceeds the device limit {limit}"
            ));
        }
        let texture = device.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("wie guest render target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Ok(Self {
            device,
            width,
            height,
            texture,
            view,
            renders: AtomicU64::new(0),
            cached_readback: Mutex::new(None),
        })
    }

    /// Target width in texels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Target height in texels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Whether this target already has exactly `width`×`height` texels — the
    /// check a renderer makes before reusing the target it holds.
    #[must_use]
    pub fn matches(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }

    /// The texture itself, for a presenter that samples it directly.
    #[must_use]
    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// A default view of the texture (created once with the target).
    #[must_use]
    pub fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    /// The device this target lives on — the presenter samples the texture with
    /// the same device, and its bind group must say so.
    #[must_use]
    pub fn device(&self) -> &Arc<GpuDevice> {
        &self.device
    }

    /// Colour-clear `rects` (an empty slice = the whole target) with a 0RGB
    /// `color`.
    ///
    /// The whole-target case is a single render pass whose load op IS the clear
    /// — the cheapest form on a tile-based GPU, and the path a guest's
    /// `Clear(NULL, 0, …)` takes. A rect list keeps the previous contents
    /// (`LoadOp::Load`) and fills each rect with a scissored full-triangle draw
    /// of the clear colour (D3D9's `Clear` ignores the scissor rect, so the
    /// rects must be the clip, not the pass).
    ///
    /// The clear alpha is 1.0: the CPU paths carry 0RGB (alpha masked off) and
    /// every consumer either forces alpha opaque (the blit shader) or masks it
    /// away (the readback).
    pub fn clear(&self, color: u32, rects: &[IRect]) {
        let color = wgpu::Color {
            r: channel(color, 16),
            g: channel(color, 8),
            b: channel(color, 0),
            a: 1.0,
        };
        let mut encoder =
            self.device
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("wie gpu clear"),
                });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wie gpu clear pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: if rects.is_empty() {
                            wgpu::LoadOp::Clear(color)
                        } else {
                            wgpu::LoadOp::Load
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if !rects.is_empty() {
                self.device.solid_fill().fill_rects(
                    self.device.queue(),
                    &mut pass,
                    rects,
                    self.width,
                    self.height,
                    color,
                );
            }
        }
        self.device.queue().submit(Some(encoder.finish()));
        self.mark_rendered();
    }

    /// Record that the texture's contents changed — the readback cache's
    /// invalidation key. Every render into the target must call this; [`Self::clear`]
    /// does.
    pub fn mark_rendered(&self) {
        self.renders.fetch_add(1, Ordering::Relaxed);
    }

    /// The target's texels as a 0RGB CPU buffer (`width * height` words, stride
    /// `width`), read once per render.
    ///
    /// This is the "consumer needs pixels" path: the Core Animation presenter,
    /// `--screenshot`, and the frame-capture hash all use it, while the wgpu
    /// presenter samples the texture and never calls it. The result is cached
    /// against the render count, so a capture and a presenter in one redraw pay
    /// one readback.
    ///
    /// Blocks the calling thread on the GPU (map + poll). That is deliberate:
    /// the alternative is an async consumer, and every caller here is already
    /// synchronous.
    ///
    /// `None` when the readback itself failed (poisoned cache, a validation
    /// error, an unmappable buffer) — the caller keeps whatever it had rather
    /// than presenting a black frame as if it were content.
    #[must_use]
    pub fn readback(&self) -> Option<Arc<Vec<u32>>> {
        let renders = self.renders.load(Ordering::Relaxed);
        let mut cache = self.cached_readback.lock().ok()?;
        if let Some((cached_renders, pixels)) = cache.as_ref()
            && *cached_renders == renders
        {
            return Some(Arc::clone(pixels));
        }
        let pixels = Arc::new(self.read_texels()?);
        *cache = Some((renders, Arc::clone(&pixels)));
        Some(pixels)
    }

    /// Copy the texture into a mappable buffer and convert it to 0RGB words.
    fn read_texels(&self) -> Option<Vec<u32>> {
        let device = self.device.device();
        let pitch =
            self.width.saturating_mul(4).div_ceil(COPY_PITCH_ALIGNMENT) * COPY_PITCH_ALIGNMENT;
        let size = u64::from(pitch).checked_mul(u64::from(self.height))?;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wie render target readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("wie render target readback"),
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        self.device.queue().submit(Some(encoder.finish()));
        let mapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&mapped);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                flag.store(result.is_ok(), Ordering::SeqCst);
            });
        if device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .is_err()
            || !mapped.load(Ordering::SeqCst)
        {
            tracing::warn!(target: "wiegui", "render target readback: map failed");
            return None;
        }
        let words = {
            let view = buffer.slice(..).get_mapped_range().ok()?;
            let mut words = Vec::with_capacity(
                usize::try_from(self.width.saturating_mul(self.height)).unwrap_or(0),
            );
            let row_bytes = usize::try_from(self.width.saturating_mul(4)).unwrap_or(0);
            let pitch_bytes = usize::try_from(pitch).unwrap_or(0);
            for row in 0..usize::try_from(self.height).unwrap_or(0) {
                let start = row.checked_mul(pitch_bytes)?;
                let end = start.checked_add(row_bytes)?;
                let bytes = view.get(start..end)?;
                // B,G,R,A → 0RGB: the alpha byte is dropped, exactly like the
                // CPU paths' `D3DCOLOR_RGB_MASK`.
                words.extend(bytes.as_chunks::<4>().0.iter().map(|texel| {
                    u32::from_ne_bytes([texel[0], texel[1], texel[2], texel[3]]) & 0x00FF_FFFF
                }));
            }
            words
        };
        buffer.unmap();
        Some(words)
    }
}

/// Extract one 0RGB channel (bits `shift..shift+8` of an `0x00RRGGBB` u32) as a
/// normalized `f64` for a wgpu colour value.
fn channel(color: u32, shift: u32) -> f64 {
    let byte = u8::try_from((color >> shift) & 0xFF).unwrap_or(u8::MAX);
    f64::from(byte) / 255.0
}

#[cfg(test)]
mod tests {
    use super::{RenderTarget, channel};
    use crate::gdi32::IRect;
    use std::sync::Arc;

    /// The GPU path end to end, minus the presenter: a render target is
    /// created on the process-wide device, a whole-target colour clear and a
    /// rect-list clear both land, and the readback carries them back as 0RGB
    /// words. This is what makes the headless `--screenshot` of a
    /// `WIE_D3D9=gpu` run show the guest's clear colour.
    ///
    /// Skips when the host has no GPU (`shared_gpu()` is `None` off Apple),
    /// where every caller degrades to the CPU path instead.
    #[test]
    fn clears_land_in_the_target_and_read_back_as_0rgb() {
        let Some(device) = crate::gpu::shared_gpu() else {
            return;
        };
        assert!(
            crate::gpu::gpu_device_created(),
            "the device is now observable"
        );
        let target = RenderTarget::new(Arc::clone(&device), 8, 4).expect("render target");
        assert!(target.matches(8, 4));
        assert!(!target.matches(4, 8), "a target is orientation-specific");

        // Whole-target clear: every texel, alpha dropped.
        target.clear(0x0011_2233, &[]);
        let pixels = target.readback().expect("readback");
        assert_eq!(pixels.len(), 32);
        assert!(
            pixels.iter().all(|&pixel| pixel == 0x0011_2233),
            "the whole-target clear must cover every texel, got {:08x?}",
            &pixels[..4]
        );

        // A rect clear keeps the rest and fills exactly the rect — the case a
        // render pass's load op cannot express, which is why the fill pipeline
        // exists.
        let rect = IRect {
            left: 2,
            top: 1,
            right: 5,
            bottom: 3,
        };
        target.clear(0x00FF_0000, &[rect]);
        let pixels = target.readback().expect("readback");
        let at = |x: usize, y: usize| pixels.get(y * 8 + x).copied().unwrap_or(0);
        assert_eq!(at(0, 0), 0x0011_2233, "outside the rect is untouched");
        assert_eq!(at(2, 1), 0x00FF_0000, "the rect's first texel");
        assert_eq!(at(4, 2), 0x00FF_0000, "the rect's last texel");
        assert_eq!(at(5, 2), 0x0011_2233, "right of the rect is untouched");
        assert_eq!(at(2, 3), 0x0011_2233, "below the rect is untouched");

        // A rect outside the target clips to nothing: it must not be a
        // validation error (the scissor is validated against the attachment),
        // and it must not paint.
        let outside = IRect {
            left: 100,
            top: 100,
            right: 120,
            bottom: 120,
        };
        target.clear(0x0000_FF00, &[outside]);
        let pixels = target.readback().expect("readback");
        assert!(
            pixels.iter().all(|&pixel| pixel != 0x0000_FF00),
            "an off-target rect must paint nothing"
        );
    }

    /// A zero-sized or over-limit target is refused here rather than reported
    /// as an uncaptured wgpu validation error later.
    #[test]
    fn a_target_needs_area_and_fits_the_device_limit() {
        let Some(device) = crate::gpu::shared_gpu() else {
            return;
        };
        assert!(RenderTarget::new(Arc::clone(&device), 0, 4).is_err());
        assert!(RenderTarget::new(Arc::clone(&device), 4, 0).is_err());
        let limit = device.max_texture_dimension_2d();
        assert!(RenderTarget::new(Arc::clone(&device), limit.saturating_add(1), 4).is_err());
    }

    /// The clear colour must round-trip through the normalized `f64` wgpu
    /// takes: a `Bgra8Unorm` target stores the byte back unchanged, which is
    /// what makes a GPU clear byte-identical to the CPU fill it replaces.
    #[test]
    fn clear_channels_round_trip_through_normalized_floats() {
        let color = 0x00C8_1020;
        for (shift, byte) in [(16_u32, 0xC8_u32), (8, 0x10), (0, 0x20)] {
            let normalized = channel(color, shift);
            let stored = (normalized * 255.0).round();
            assert_eq!(stored, f64::from(byte), "channel at shift {shift}");
        }
    }
}
