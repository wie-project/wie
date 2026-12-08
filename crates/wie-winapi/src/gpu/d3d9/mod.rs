//! The bridge between the D3D9 device and the GPU renderer: resolve the state
//! one `Draw*` call consumes, hand the renderer a [`DrawCall`], and decide when
//! the CPU renderer has to run instead.
//!
//! # Where the draws are hooked
//!
//! All four `Draw` forms converge on `d3d9::raster::draw_vertex_stream_host`,
//! which already carries the FVF layout, the stride, the primitive description,
//! the host vertex bytes and the index bytes. That is exactly a [`DrawRequest`],
//! so the hook is one call there and the GPU path inherits every form (including
//! `Draw*UP`'s guest reads) without a second parser.
//!
//! # What falls back, and why it is device-level
//!
//! A per-draw fallback cannot work while the frame lives in the GPU target: the
//! CPU rasterizer writes the host backbuffer, which is not the presented frame, so
//! a "CPU draw in the middle of a GPU frame" would be invisible. The fallback is
//! therefore per device: the first unsupported draw reads the GPU target back into
//! the host backbuffer (so the frame continues exactly where the GPU left it),
//! disables the GPU path for this device, and logs once. From then on `Clear`,
//! `Draw*` and `Present` all run the CPU path they always did — one frame at a
//! device's cost, never a silently wrong image.
//!
//! The reasons that reach that path are: point/line primitives, an offscreen
//! `SetRenderTarget`, a depth surface that is not backbuffer-sized, a stream that
//! is not vertex-aligned, and a bound shader whose bytecode has no faithful WGSL
//! translation (`gpu::d3d9::shader` rejects a few malformed or unreachable
//! constructs rather than misrender them).

use std::sync::{Arc, Mutex};

use crate::WinApiState;
use crate::d3d9::raster::{PrimitiveGroups, primitive_groups, read_index};
use crate::d3d9_render::{
    D3DPT_POINTLIST, D3DPT_TRIANGLEFAN, D3DPT_TRIANGLELIST, D3DPT_TRIANGLESTRIP, FvfLayout, Mat4,
    mat4_mul,
};
use crate::d3d9_shader::PS_SAMPLER_COUNT;
use crate::gpu::RenderTarget;
use crate::state::D3D9State;

mod msl;
pub(crate) mod render;
mod shader;
pub(crate) mod state;
mod wgsl;

#[cfg(test)]
mod tests;

pub(crate) use self::render::Renderer;
use self::render::{DrawCall, TextureUpload, UploadLevel, VertexLayout, VertexSource};
pub(crate) use self::shader::program as shader_program;
use self::state::{DrawState, SamplerState, ShaderConstants, Transform, ViewportState};

/// A buffer-object identity for the vertex-buffer cache: which guest buffer the
/// stream reads, and where the stream starts inside it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamTag {
    /// The buffer object's guest VA.
    pub handle: u64,
    /// The stream's first byte inside the buffer (`SetStreamSource`'s
    /// `OffsetInBytes` plus `StartVertex`'s stride offset).
    pub byte_offset: usize,
}

/// One `Draw*` call as the GPU path receives it.
pub(crate) struct DrawRequest<'a> {
    /// The vertex bytes from the stream's first vertex to the end.
    pub data: &'a [u8],
    /// The FVF decode layout.
    pub layout: FvfLayout,
    /// The stream stride in bytes.
    pub stride: usize,
    /// `D3DPT_*` primitive type.
    pub primitive_type: u64,
    /// Primitive count.
    pub primitive_count: u64,
    /// Index bytes and their element size (2 or 4), when the draw is indexed.
    pub indices: Option<(&'a [u8], usize)>,
    /// `StartIndex` — the first index position the draw reads.
    pub index_offset: usize,
    /// `BaseVertexIndex`.
    pub vertex_base: i64,
    /// The buffer object the bytes came from, for the GPU buffer cache.
    pub stream: Option<StreamTag>,
}

impl DrawRequest<'_> {
    /// Whether the draw is a triangle form the rasterizer models (the GPU path
    /// renders only these).
    #[must_use]
    fn is_triangle(&self) -> bool {
        matches!(
            u32::try_from(self.primitive_type & u64::from(u32::MAX)).unwrap_or(D3DPT_POINTLIST),
            D3DPT_TRIANGLELIST | D3DPT_TRIANGLESTRIP | D3DPT_TRIANGLEFAN
        )
    }
}

/// What the GPU path did with a draw.
pub(crate) enum GpuDraw {
    /// The GPU rendered it (or it produced no pixels).
    Handled,
    /// The GPU path is not armed for this draw — run the CPU renderer.
    NotArmed,
    /// The GPU path does not model this draw. The device has been moved back to
    /// the CPU renderer (once, with the reason logged); run the CPU rasterizer.
    Unsupported,
}

/// Try to render one draw on the GPU.
///
/// Returns [`GpuDraw::NotArmed`] when `WIE_D3D9` is not `gpu` or this device
/// already fell back, and [`GpuDraw::Unsupported`] after moving the device back to
/// the CPU renderer.
pub(crate) fn try_draw(state: &mut WinApiState, request: &DrawRequest<'_>) -> GpuDraw {
    if !crate::d3d9::gpu_mode() || state.d3d9().d3d9_gpu_disabled {
        return GpuDraw::NotArmed;
    }
    let (backbuffer_width, backbuffer_height) = (
        state.d3d9().d3d9_backbuffer_width,
        state.d3d9().d3d9_backbuffer_height,
    );
    if backbuffer_width == 0 || backbuffer_height == 0 {
        return GpuDraw::NotArmed;
    }
    // The target first: a host with no GPU (or a device that already fell back)
    // answers `NotArmed`, and must not log "falls back" for a draw it never tried
    // to render.
    let Some(target) = crate::d3d9::gpu_target(state, backbuffer_width, backbuffer_height) else {
        return GpuDraw::NotArmed;
    };
    if !request.is_triangle() {
        return fall_back(state, "a non-triangle primitive type");
    }
    if state.d3d9().d3d9_render_target != 0 {
        return fall_back(state, "an offscreen SetRenderTarget is bound");
    }
    // A bound shader without a translated body is the one programmable case the
    // GPU path refuses; `Create*Shader` translated it already, so this is a
    // rejected construct rather than work done per draw.
    let programs = match bound_programs(state.d3d9()) {
        Ok(programs) => programs,
        Err(reason) => return fall_back(state, reason),
    };
    let Some(renderer) = renderer(state, &target) else {
        return fall_back(state, "the GPU renderer could not be created");
    };

    // Resolve everything into owned values (the vertex/texture storage is shared
    // by `Arc`), so the device borrow ends before the renderer lock is taken.
    let resolved = match state.try_d3d9() {
        Some(d3d) => resolve(d3d, request, &target, &programs),
        None => Err("the device has no D3D9 state"),
    };
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(reason) => return fall_back(state, reason),
    };
    if resolved.indices.is_empty() {
        // Every primitive referenced a vertex outside the stream: the pixels the
        // CPU renderer would have drawn are none.
        return GpuDraw::Handled;
    }
    let Ok(mut renderer) = renderer.lock() else {
        return fall_back(state, "the GPU renderer lock was poisoned");
    };
    let levels = resolved.upload_levels();
    let call = resolved.call(request, &levels);
    match renderer.draw(&target, &call) {
        Ok(()) => GpuDraw::Handled,
        Err(error) => {
            drop(renderer);
            tracing::warn!(target: "wiegui", %error, "D3D9 draw fell back");
            fall_back(state, "a draw the GPU path could not encode")
        }
    }
}

/// Move this device back to the CPU renderer, once.
///
/// Copies the GPU target's pixels into the host backbuffer so the CPU path
/// continues from the frame the GPU had produced, drops the target (so `Present`
/// blits the CPU backbuffer) and logs the reason a single time.
fn fall_back(state: &mut WinApiState, reason: &'static str) -> GpuDraw {
    if state.d3d9().d3d9_gpu_disabled {
        return GpuDraw::Unsupported;
    }
    state.d3d9().d3d9_gpu_disabled = true;
    tracing::warn!(
        target: "wiegui",
        reason,
        "D3D9: this device falls back to the CPU renderer (WIE_D3D9=gpu covers triangle \
         draws, the fixed-function state, translated vs_2_0/ps_2_0 shaders and stage-0 \
         textures)"
    );
    if let Some(target) = state.d3d9().d3d9_gpu_target.take() {
        // Finish the frame the GPU was building before reading it back, or the
        // CPU renderer would continue from a picture missing this frame's draws.
        if let Some(renderer) = existing_renderer(state)
            && let Ok(mut renderer) = renderer.lock()
        {
            match renderer.flush(&target) {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(target: "wiegui", %error, "D3D9: the fall-back frame did not flush")
                }
            }
        }
        if let Some(pixels) = target.readback() {
            state.d3d9().d3d9_backbuffer = (*pixels).clone();
        }
    }
    GpuDraw::Unsupported
}

/// Enqueue a GPU colour clear (an empty `rects` slice = the whole target).
///
/// The clear joins the frame's command list rather than submitting on its own:
/// a frame's leading clear becomes its render pass's load action, and a clear
/// after the frame started drawing becomes geometry, so the pixels already in the
/// attachment survive exactly as the CPU path's rect fill leaves them.
///
/// # Errors
///
/// The renderer could not be created or the frame could not be started. The
/// caller keeps the CPU path.
pub(crate) fn clear(
    state: &mut WinApiState,
    target: &Arc<RenderTarget>,
    color: u32,
    rects: &[crate::gdi32::IRect],
) -> Result<(), String> {
    if !crate::d3d9::gpu_mode() || state.d3d9().d3d9_gpu_disabled {
        return Err("the GPU path is not armed".to_string());
    }
    let Some(renderer) = renderer(state, target) else {
        return Err("the GPU renderer could not be created".to_string());
    };
    let Ok(mut renderer) = renderer.lock() else {
        return Err("the GPU renderer lock was poisoned".to_string());
    };
    renderer.clear(color, rects)
}

/// Enqueue a depth clear (`Clear(D3DCLEAR_ZBUFFER)`).
pub(crate) fn clear_depth(state: &mut WinApiState, target: &Arc<RenderTarget>, value: f32) {
    if !crate::d3d9::gpu_mode() || state.d3d9().d3d9_gpu_disabled {
        return;
    }
    let Some(renderer) = renderer(state, target) else {
        return;
    };
    if let Ok(mut renderer) = renderer.lock() {
        match renderer.clear_depth(value) {
            Ok(()) => {}
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, "D3D9: depth clear dropped")
            }
        }
    }
}

/// Finish the frame: replay its command list and commit one command buffer.
///
/// The `Present` boundary. A device that never drew has no frame to flush, so
/// this creates no renderer and submits nothing.
pub(crate) fn finish_frame(state: &mut WinApiState, target: &Arc<RenderTarget>) {
    let Some(renderer) = existing_renderer(state) else {
        return;
    };
    let Ok(mut renderer) = renderer.lock() else {
        return;
    };
    if let Err(error) = renderer.flush(target) {
        tracing::warn!(target: "wiegui", %error, "D3D9 frame flush failed");
    }
}

/// The device's renderer, created on first use.
///
/// `None` when it cannot be built (the process device refused the ring or the
/// fill pipeline): the caller stays on the CPU path rather than retrying per
/// draw.
fn renderer(state: &mut WinApiState, target: &Arc<RenderTarget>) -> Option<Arc<Mutex<Renderer>>> {
    if let Some(renderer) = state.d3d9().d3d9_gpu_renderer.as_ref() {
        return Some(Arc::clone(renderer));
    }
    match Renderer::new(Arc::clone(target.device())) {
        Ok(renderer) => {
            let renderer = Arc::new(Mutex::new(renderer));
            state.d3d9().d3d9_gpu_renderer = Some(Arc::clone(&renderer));
            Some(renderer)
        }
        Err(error) => {
            tracing::warn!(
                target: "wiegui",
                %error,
                "D3D9: no GPU renderer; this device stays on the CPU path"
            );
            None
        }
    }
}

/// The renderer when this device already has one — the probe a boundary that
/// must not create one (a `Present` on a device that never drew) uses.
fn existing_renderer(state: &mut WinApiState) -> Option<Arc<Mutex<Renderer>>> {
    state.d3d9().d3d9_gpu_renderer.as_ref().map(Arc::clone)
}

/// One mip level of a sampled texture: `(width, height, texels)`.
type TextureLevel = (u32, u32, Arc<Vec<u32>>);

/// One stage texture a draw samples, resolved from its guest object.
struct BoundTexture {
    /// The texture object's guest VA (the GPU cache key).
    handle: u64,
    /// The guest version the texels were last unlocked at.
    version: u64,
    /// The stage's sampling state.
    sampler: SamplerState,
    /// The mip chain, level 0 first.
    levels: Vec<TextureLevel>,
}

/// One bound stage's translated program.
struct BoundProgram {
    /// The bytecode hash (the pipeline cache key).
    hash: u64,
    /// The WGSL body `Create*Shader` translated.
    body: Arc<str>,
}

/// The bound programmable stages, with their pre-translated bodies.
///
/// # Errors
///
/// A bound shader whose bytecode `gpu::d3d9::shader` could not translate: the
/// device falls back to the CPU renderer, which runs it through the interpreter.
fn bound_programs(
    d3d: &D3D9State,
) -> Result<(Option<BoundProgram>, Option<BoundProgram>), &'static str> {
    let stage = |handle: u64| -> Result<Option<BoundProgram>, &'static str> {
        if handle == 0 {
            return Ok(None);
        }
        let Some(record) = d3d.d3d9_shaders.get(&handle) else {
            return Ok(None);
        };
        let Some(program) = record.program.as_ref() else {
            return Err("a bound shader this GPU path has no translation for");
        };
        match &program.body {
            Ok(body) => Ok(Some(BoundProgram {
                hash: program.hash,
                body: Arc::clone(body),
            })),
            Err(reason) => Err(reason),
        }
    };
    Ok((
        stage(d3d.d3d9_current_vertex_shader)?,
        stage(d3d.d3d9_pixel_shader)?,
    ))
}

/// One draw's fully resolved state, owned so the device borrow can end.
struct Resolved {
    state: DrawState,
    layout: VertexLayout,
    indices: Vec<u32>,
    /// The guest buffer object the indices address: `(handle, version, bytes)`.
    vertex: Option<(u64, u64, Arc<Vec<u8>>)>,
    /// The stage textures, one per pixel-shader sampler slot.
    textures: [Option<BoundTexture>; PS_SAMPLER_COUNT],
    /// The translated bodies of the bound programmable stages.
    vertex_body: Option<Arc<str>>,
    pixel_body: Option<Arc<str>>,
    /// The constant registers a programmable draw uploads.
    constants: Option<ShaderConstants>,
    /// The bound depth-stencil surface's guest VA.
    depth_surface: u64,
}

impl Resolved {
    /// Every sampler slot's mip chain as upload views.
    #[must_use]
    fn upload_levels(&self) -> [Vec<UploadLevel<'_>>; PS_SAMPLER_COUNT] {
        std::array::from_fn(|slot| {
            self.textures
                .get(slot)
                .and_then(Option::as_ref)
                .map(|texture| {
                    texture
                        .levels
                        .iter()
                        .map(|(width, height, pixels)| UploadLevel {
                            width: *width,
                            height: *height,
                            pixels: pixels.as_slice(),
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    /// Borrow this resolution as a [`DrawCall`].
    #[must_use]
    fn call<'a>(
        &'a self,
        request: &'a DrawRequest<'_>,
        levels: &'a [Vec<UploadLevel<'a>>; PS_SAMPLER_COUNT],
    ) -> DrawCall<'a> {
        let vertex = match &self.vertex {
            Some((handle, version, bytes)) => VertexSource::Buffer {
                handle: *handle,
                version: *version,
                bytes: bytes.as_slice(),
            },
            None => VertexSource::Transient(request.data),
        };
        let textures: [Option<TextureUpload<'a>>; PS_SAMPLER_COUNT] = std::array::from_fn(|slot| {
            let texture = self.textures.get(slot).and_then(Option::as_ref)?;
            let levels = levels.get(slot)?.as_slice();
            if levels.is_empty() {
                return None;
            }
            Some(TextureUpload {
                handle: texture.handle,
                version: texture.version,
                levels,
                sampler: texture.sampler,
            })
        });
        DrawCall {
            key: self.state.key(),
            vertex_body: self.vertex_body.as_deref(),
            pixel_body: self.pixel_body.as_deref(),
            constants: self.constants.as_ref(),
            state: self.state,
            layout: self.layout,
            vertex,
            indices: &self.indices,
            textures,
            depth_surface: self.depth_surface,
        }
    }
}

/// Resolve one draw from the device state.
///
/// # Errors
///
/// The draw needs something the GPU path does not model: a depth surface that is
/// not backbuffer-sized, a stream that is not vertex-aligned, or a primitive
/// count that overflows the index list.
fn resolve(
    d3d: &D3D9State,
    request: &DrawRequest<'_>,
    target: &RenderTarget,
    programs: &(Option<BoundProgram>, Option<BoundProgram>),
) -> Result<Resolved, &'static str> {
    let stride = u32::try_from(request.stride).map_err(|_| "a stride that does not fit u32")?;
    let layout_stride = usize::try_from(request.layout.stride).unwrap_or(usize::MAX);
    if stride == 0 || request.stride < layout_stride {
        return Err("a stride shorter than the FVF layout");
    }
    let has_depth = depth_attachment(d3d, target.width(), target.height())?;
    let (base_vertex, vertex) = match request.stream {
        None => (0, None),
        Some(tag) => {
            let record = d3d
                .d3d9_buffers
                .get(&tag.handle)
                .ok_or("a stale vertex buffer binding")?;
            let stride_usize = usize::try_from(stride).unwrap_or(0);
            if stride_usize == 0 || tag.byte_offset % stride_usize != 0 {
                return Err("a stream that is not vertex-aligned");
            }
            let base = u32::try_from(tag.byte_offset / stride_usize)
                .map_err(|_| "a stream offset that does not fit u32")?;
            (
                base,
                Some((tag.handle, record.gpu_version, Arc::clone(&record.data))),
            )
        }
    };
    let groups: PrimitiveGroups = primitive_groups(request.primitive_type, request.primitive_count)
        .map_err(|_| "a primitive count that does not fit usize")?;
    let indices = build_indices(&groups, request, stride, base_vertex);
    let transform = if request.layout.pre_transformed {
        Transform::PreTransformed
    } else {
        Transform::WorldViewProjection(combined(
            d3d.d3d9_world_matrix,
            d3d.d3d9_view_matrix,
            d3d.d3d9_projection_matrix,
        ))
    };
    let (vp_x, vp_y, vp_w, vp_h, vp_min_z, vp_max_z) = d3d.d3d9_viewport;
    let textures = texture_slots(d3d);
    // A pixel shader replaces the fixed-function combiner, so its texture-stage
    // ops only shape a pipeline that never reaches the fragment stage: keep the
    // key off them.
    let stage = if programs.1.is_some() || textures.first().is_none_or(Option::is_none) {
        None
    } else {
        d3d.d3d9_stage_states.first()
    };
    let mut state = DrawState::new(
        transform,
        (target.width(), target.height()),
        ViewportState {
            x: vp_x,
            y: vp_y,
            width: vp_w,
            height: vp_h,
            min_z: vp_min_z,
            max_z: vp_max_z,
        },
        &d3d.d3d9_render_state,
        d3d.d3d9_scissor_rect,
        stage,
        request.layout.has_diffuse,
        request.layout.tex_coords > 0,
        has_depth,
    );
    state.vertex_shader = programs.0.as_ref().map_or(0, |program| program.hash);
    state.pixel_shader = programs.1.as_ref().map_or(0, |program| program.hash);
    let constants = (programs.0.is_some() || programs.1.is_some()).then_some(ShaderConstants {
        vertex: d3d.d3d9_vs_constants,
        pixel: d3d.d3d9_ps_constants,
        ints: d3d.d3d9_vs_int_constants,
        bools: d3d.d3d9_vs_bool_constants,
    });
    Ok(Resolved {
        state,
        layout: VertexLayout::from_fvf(&request.layout, stride),
        indices,
        vertex,
        textures,
        vertex_body: programs.0.as_ref().map(|program| Arc::clone(&program.body)),
        pixel_body: programs.1.as_ref().map(|program| Arc::clone(&program.body)),
        constants,
        depth_surface: d3d.d3d9_depth_stencil,
    })
}

/// Whether the draw has a depth attachment.
///
/// `Ok(false)` is "no depth surface bound" — the CPU renderer's depth-less
/// fragment stage. The error is a bound surface the GPU depth texture cannot
/// stand in for.
fn depth_attachment(d3d: &D3D9State, width: u32, height: u32) -> Result<bool, &'static str> {
    let handle = d3d.d3d9_depth_stencil;
    if handle == 0 {
        return Ok(false);
    }
    let record = d3d
        .d3d9_depth_surfaces
        .get(&handle)
        .ok_or("a stale depth-stencil binding")?;
    if record.width != width || record.height != height {
        return Err("a depth surface that is not backbuffer-sized");
    }
    Ok(true)
}

/// The triangle-list index buffer for a draw, as absolute vertex indices into the
/// renderer's vertex buffer.
///
/// Resolves each primitive corner through the index buffer (`StartIndex` applied)
/// and `BaseVertexIndex`, drops the triangles whose vertices fall outside the
/// stream (the CPU renderer draws nothing for those), and folds in the stream's
/// own vertex offset so the indices address the whole cached buffer.
fn build_indices(
    groups: &PrimitiveGroups,
    request: &DrawRequest<'_>,
    stride: u32,
    base_vertex: u32,
) -> Vec<u32> {
    let mut indices = Vec::new();
    let PrimitiveGroups::Triangles(triangles) = groups else {
        return indices;
    };
    let stride_usize = usize::try_from(stride).unwrap_or(0);
    let resolved = |position: usize| -> Option<u32> {
        let index = match request.indices {
            Some((bytes, size)) => {
                read_index(bytes, request.index_offset.checked_add(position)?, size)?
            }
            None => position,
        };
        let index = i64::try_from(index).ok()?;
        let vertex = usize::try_from(index.checked_add(request.vertex_base)?).ok()?;
        // The CPU renderer rejects any vertex that does not fit the stream.
        let end = vertex
            .checked_mul(stride_usize)?
            .checked_add(stride_usize)?;
        if stride_usize == 0 || end > request.data.len() {
            return None;
        }
        base_vertex.checked_add(u32::try_from(vertex).ok()?)
    };
    for &(i0, i1, i2) in triangles {
        let (Some(a), Some(b), Some(c)) = (resolved(i0), resolved(i1), resolved(i2)) else {
            continue;
        };
        indices.extend_from_slice(&[a, b, c]);
    }
    indices
}

/// Every sampler slot's texture, resolved the way the CPU sampler resolves
/// `s0..s3` (`resolve_sampler_stage`): the slot's binding, its texels, and level
/// 0 followed by the halved levels `CreateTexture` described. The version is the
/// guest's `UnlockRect` counter, so the cache re-uploads exactly when the texels
/// moved.
fn texture_slots(d3d: &D3D9State) -> [Option<BoundTexture>; PS_SAMPLER_COUNT] {
    std::array::from_fn(|slot| texture_slot(d3d, slot))
}

fn texture_slot(d3d: &D3D9State, slot: usize) -> Option<BoundTexture> {
    let binding = d3d.d3d9_texture_bindings.get(slot).copied().unwrap_or(0);
    if binding == 0 {
        return None;
    }
    let record = d3d.d3d9_textures.get(&binding)?;
    if record.width == 0 || record.height == 0 || record.pixels.is_empty() {
        return None;
    }
    let stage = d3d.d3d9_stage_states.get(slot)?;
    let mut levels = Vec::with_capacity(record.mip_levels.len().saturating_add(1));
    levels.push((record.width, record.height, Arc::clone(&record.pixels)));
    for mip in &record.mip_levels {
        if mip.width == 0 || mip.height == 0 || mip.pixels.is_empty() {
            continue;
        }
        levels.push((mip.width, mip.height, Arc::clone(&mip.pixels)));
    }
    Some(BoundTexture {
        handle: binding,
        version: record.gpu_version,
        sampler: SamplerState::from_stage(stage),
        levels,
    })
}

/// `world × (view × projection)`, the CPU renderer's combined matrix.
#[must_use]
fn combined(world: Mat4, view: Mat4, projection: Mat4) -> Mat4 {
    mat4_mul(&world, &mat4_mul(&view, &projection))
}
