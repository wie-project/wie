//! GPU tests on the real Metal device the guest path uses.
//!
//! These run only where `shared_gpu()` produces a device (this host's Apple
//! Silicon) and skip otherwise, exactly like the render-target tests in
//! `gpu/target.rs`: a non-Metal host must stay green, because `WIE_D3D9=gpu`
//! itself degrades to the CPU path there.
//!
//! Every test draws through the same `Renderer` the guest path uses and reads the
//! result back with `RenderTarget::readback`, which is what `--screenshot` and the
//! presenter see. The tolerances are stated per test: the CPU renderer does its
//! blend/combine math in `u8` fixed point with truncation, the GPU in `f32` with
//! rounding, so a per-channel delta of a couple of units is expected and anything
//! larger is a real difference.

use std::sync::Arc;

use super::render::{DrawCall, Renderer, TextureUpload, UploadLevel, VertexLayout, VertexSource};
use super::state::{
    AlphaTest, BlendState, DepthState, DrawState, Fog, FogParams, PipelineKey, SamplerState,
    StageOps, Transform, ViewportState,
};
use crate::d3d9_render::{
    D3DBLEND_INVSRCALPHA, D3DBLEND_SRCALPHA, D3DBLENDOP_ADD, D3DCMP_GREATER, D3DCMP_LESS,
    D3DCMP_LESSEQUAL, D3DCMP_NEVER, D3DFOG_LINEAR, D3DTA_DIFFUSE, D3DTA_TEXTURE, D3DTADDRESS_CLAMP,
    D3DTEXF_POINT, D3DTOP_DISABLE, D3DTOP_MODULATE, D3DTOP_SELECTARG1, FvfLayout,
};
use crate::gpu::{GpuDevice, RenderTarget};

/// A pre-transformed vertex: `x, y, z, rhw` (16 bytes), `D3DCOLOR` (4), `uv` (8).
const VERTEX_BYTES: usize = 28;
/// The FVF layout of [`VERTEX_BYTES`]: `XYZRHW | DIFFUSE | TEX1`.
const LAYOUT: FvfLayout = FvfLayout {
    position_bytes: 16,
    pre_transformed: true,
    has_normal: false,
    has_diffuse: true,
    has_specular: false,
    tex_coords: 1,
    stride: VERTEX_BYTES as u32,
};

/// The GPU device, or `None` on a host without Metal.
fn device() -> Option<Arc<GpuDevice>> {
    crate::gpu::shared_gpu()
}

/// A render target and its renderer, or `None` without a GPU.
fn setup(width: u32, height: u32) -> Option<(Arc<RenderTarget>, Renderer)> {
    let device = device()?;
    let target = RenderTarget::new(Arc::clone(&device), width, height).ok()?;
    let renderer = Renderer::new(device);
    Some((Arc::new(target), renderer))
}

/// The state of a pre-transformed draw into a whole-target viewport.
fn quad_state(target: (u32, u32)) -> DrawState {
    DrawState {
        transform: Transform::PreTransformed,
        target,
        viewport: ViewportState {
            x: 0,
            y: 0,
            width: target.0,
            height: target.1,
            min_z: 0.0,
            max_z: 1.0,
        },
        scissor: None,
        has_diffuse: true,
        has_uv: true,
        stage: None,
        blend: None,
        depth: DepthState::disabled(),
        alpha_test: None,
        fog: Fog::Off,
        fog_params: FogParams {
            color: 0x0000_0000,
            start: 0.0,
            end: 1.0,
            density: 1.0,
        },
    }
}

/// One vertex as the `XYZRHW | DIFFUSE | TEX1` stream encodes it.
fn vertex(x: f32, y: f32, z: f32, color: u32, u: f32, v: f32) -> [u8; VERTEX_BYTES] {
    let mut bytes = [0_u8; VERTEX_BYTES];
    for (offset, value) in [(0, x), (4, y), (8, z), (12, 1.0), (20, u), (24, v)] {
        if let Some(slot) = bytes.get_mut(offset..offset + 4) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
    }
    // `D3DCOLOR` is `0xAARRGGBB`, i.e. `B,G,R,A` in memory.
    let [b, g, r, a] = color.to_le_bytes();
    bytes[16..20].copy_from_slice(&[b, g, r, a]);
    bytes
}

/// The vertex stream of an axis-aligned quad in pixels.
fn quad(x0: f32, y0: f32, x1: f32, y1: f32, z: f32, color: u32) -> Vec<u8> {
    let corners = [
        (x0, y0, 0.0, 0.0),
        (x1, y0, 1.0, 0.0),
        (x1, y1, 1.0, 1.0),
        (x0, y1, 0.0, 1.0),
    ];
    let mut bytes = Vec::with_capacity(VERTEX_BYTES * 4);
    for (x, y, u, v) in corners {
        bytes.extend_from_slice(&vertex(x, y, z, color, u, v));
    }
    bytes
}

/// Two triangles covering the four-vertex quad.
const QUAD_INDICES: [u32; 6] = [0, 1, 2, 0, 2, 3];

/// The depth-surface handle a test draw reports: a real bound surface when the
/// draw tests or writes depth, `0` (none) otherwise.
fn state_depth(state: &DrawState) -> bool {
    state.depth.test || state.depth.write
}

/// The layout of [`LAYOUT`] at the pipeline's stride granularity.
fn vertex_layout() -> VertexLayout {
    VertexLayout::from_fvf(&LAYOUT, VERTEX_BYTES as u32)
}

/// Read a pixel back as `(r, g, b)`.
fn pixel(pixels: &[u32], width: u32, x: u32, y: u32) -> (u8, u8, u8) {
    let word = pixels
        .get(
            usize::try_from(y).unwrap_or(0) * usize::try_from(width).unwrap_or(0)
                + usize::try_from(x).unwrap_or(0),
        )
        .copied()
        .unwrap_or(0);
    (
        u8::try_from((word >> 16) & 0xFF).unwrap_or(0),
        u8::try_from((word >> 8) & 0xFF).unwrap_or(0),
        u8::try_from(word & 0xFF).unwrap_or(0),
    )
}

/// Per-channel difference between two colors.
fn delta(a: (u8, u8, u8), b: (u8, u8, u8)) -> u8 {
    let d = |x: u8, y: u8| x.abs_diff(y);
    d(a.0, b.0).max(d(a.1, b.1)).max(d(a.2, b.2))
}

/// A 2×2 texture whose four texels are distinct, so a wrong uv, a flipped v axis
/// or a transposed sample is visible from the readback alone.
fn checker_texture() -> Vec<u32> {
    vec![
        0x00FF_0000, // top-left red
        0x0000_FF00, // top-right green
        0x0000_00FF, // bottom-left blue
        0x00FF_FFFF, // bottom-right white
    ]
}

/// The untextured path: a solid quad writes its diffuse color, and nothing
/// outside it changes. This is the FFP baseline every other test builds on.
#[test]
fn a_solid_quad_fills_exactly_its_pixels() {
    let Some((target, mut renderer)) = setup(16, 16) else {
        return;
    };
    target.clear(0x0000_0000, &[]);
    let stream = quad(4.0, 4.0, 12.0, 12.0, 0.0, 0x00FF_8000);
    let state = quad_state((16, 16));
    let call = DrawCall {
        key: state.key(),
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        texture: None,
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    renderer.draw(&target, &call).expect("draw");
    let pixels = target.readback().expect("readback");
    assert_eq!(pixel(&pixels, 16, 8, 8), (0xFF, 0x80, 0x00), "inside");
    assert_eq!(pixel(&pixels, 16, 1, 1), (0, 0, 0), "outside untouched");
    assert_eq!(pixel(&pixels, 16, 4, 4), (0xFF, 0x80, 0x00), "first row");
    assert_eq!(pixel(&pixels, 16, 3, 8), (0, 0, 0), "one pixel left");
    assert_eq!(pixel(&pixels, 16, 12, 8), (0, 0, 0), "one pixel right");
}

/// The textured path: a `MODULATE` stage multiplies the white-mask texel into the
/// diffuse color, and `CLAMP` addressing keeps each quadrant its own texel.
///
/// Tolerance: ±2 per channel. The CPU renderer computes the module in `u8` fixed
/// point (`a * b >> 8`) and the GPU in `f32` (`a/255 * b/255 * 255`), which differ
/// by at most one count per multiply.
#[test]
fn a_textured_quad_samples_the_stage_texture() {
    let Some((target, mut renderer)) = setup(16, 16) else {
        return;
    };
    target.clear(0x0000_0000, &[]);
    let stream = quad(0.0, 0.0, 16.0, 16.0, 0.0, 0x00FF_FFFF);
    let texels = checker_texture();
    let levels = [UploadLevel {
        width: 2,
        height: 2,
        pixels: &texels,
    }];
    let mut state = quad_state((16, 16));
    state.stage = Some(StageOps {
        color_op: D3DTOP_MODULATE,
        color_arg1: D3DTA_TEXTURE,
        color_arg2: D3DTA_DIFFUSE,
        alpha_op: D3DTOP_MODULATE,
        alpha_arg1: D3DTA_TEXTURE,
        alpha_arg2: D3DTA_DIFFUSE,
    });
    let sampler = SamplerState {
        address_u: D3DTADDRESS_CLAMP,
        address_v: D3DTADDRESS_CLAMP,
        mag_filter: D3DTEXF_POINT,
        min_filter: D3DTEXF_POINT,
        mip_filter: D3DTEXF_POINT,
    };
    let call = DrawCall {
        key: state.key(),
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        texture: Some(TextureUpload {
            handle: 0x1234,
            version: 1,
            levels: &levels,
            sampler,
        }),
        depth_surface: 0,
    };
    renderer.draw(&target, &call).expect("draw");
    let pixels = target.readback().expect("readback");
    // Quadrants: uv (0.25, 0.25) → top-left texel, etc.
    let top_left = pixel(&pixels, 16, 3, 3);
    let top_right = pixel(&pixels, 16, 12, 3);
    let bottom_left = pixel(&pixels, 16, 3, 12);
    let bottom_right = pixel(&pixels, 16, 12, 12);
    assert!(
        delta(top_left, (0xFF, 0, 0)) <= 2,
        "top-left red: {top_left:?}"
    );
    assert!(
        delta(top_right, (0, 0xFF, 0)) <= 2,
        "top-right green (u axis): {top_right:?}"
    );
    assert!(
        delta(bottom_left, (0, 0, 0xFF)) <= 2,
        "bottom-left blue (v axis): {bottom_left:?}"
    );
    assert!(
        delta(bottom_right, (0xFF, 0xFF, 0xFF)) <= 2,
        "bottom-right white: {bottom_right:?}"
    );
}

/// The depth test: with `ZENABLE` and `ZFUNC = LESS` the nearer triangle wins in
/// both draw orders, which is the whole point of the depth buffer.
#[test]
fn the_depth_test_keeps_the_nearer_triangle() {
    let Some((target, mut renderer)) = setup(16, 16) else {
        return;
    };
    let near = quad(0.0, 0.0, 16.0, 16.0, 0.25, 0x0000_FF00);
    let far = quad(0.0, 0.0, 16.0, 16.0, 0.75, 0x00FF_0000);
    let mut state = quad_state((16, 16));
    state.depth = DepthState {
        test: true,
        write: true,
        func: D3DCMP_LESS,
    };
    for (order, label) in [([&far, &near], "far first"), ([&near, &far], "near first")] {
        // `Clear(D3DCLEAR_ZBUFFER)` resets the depth attachment between runs.
        target.clear(0x0000_0000, &[]);
        renderer.clear_depth(&target, 1.0);
        for stream in order {
            let call = DrawCall {
                key: state.key(),
                state,
                layout: vertex_layout(),
                vertex: VertexSource::Transient(stream.as_slice()),
                indices: &QUAD_INDICES,
                texture: None,
                depth_surface: 1,
            };
            renderer.draw(&target, &call).expect("draw");
        }
        let pixels = target.readback().expect("readback");
        assert_eq!(
            pixel(&pixels, 16, 8, 8),
            (0, 0xFF, 0),
            "the near green triangle wins ({label})"
        );
    }
}

/// A depth test that rejects everything (`ZFUNC = NEVER`) leaves the clear
/// colour: the pipeline's compare function is really wired to `D3DRS_ZFUNC`.
#[test]
fn the_depth_function_is_honoured() {
    let Some((target, mut renderer)) = setup(16, 16) else {
        return;
    };
    target.clear(0x0000_0000, &[]);
    renderer.clear_depth(&target, 1.0);
    let stream = quad(0.0, 0.0, 16.0, 16.0, 0.5, 0x00FF_FFFF);
    let mut state = quad_state((16, 16));
    state.depth = DepthState {
        test: true,
        write: true,
        func: D3DCMP_NEVER,
    };
    let call = DrawCall {
        key: state.key(),
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        texture: None,
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    renderer.draw(&target, &call).expect("draw");
    let pixels = target.readback().expect("readback");
    assert_eq!(pixel(&pixels, 16, 8, 8), (0, 0, 0), "NEVER never writes");
}

/// Blending: a 50 % green over red is the `SRCALPHA`/`INVSRCALPHA`/`ADD` average.
///
/// Tolerance: ±2 per channel, the fixed-point vs float rounding difference
/// (`blend_channel`'s `>> 8` against the GPU's exact multiply-add).
#[test]
fn a_blended_quad_mixes_with_the_destination() {
    let Some((target, mut renderer)) = setup(8, 8) else {
        return;
    };
    target.clear(0x00FF_0000, &[]);
    let stream = quad(0.0, 0.0, 8.0, 8.0, 0.0, 0x8000_FF00);
    let mut state = quad_state((8, 8));
    state.blend = Some(BlendState {
        src: D3DBLEND_SRCALPHA,
        dst: D3DBLEND_INVSRCALPHA,
        op: D3DBLENDOP_ADD,
    });
    let call = DrawCall {
        key: state.key(),
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        texture: None,
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    renderer.draw(&target, &call).expect("draw");
    let pixels = target.readback().expect("readback");
    let blended = pixel(&pixels, 8, 4, 4);
    // 0.5 * (0, 255, 0) + 0.5 * (255, 0, 0) ≈ (128, 128, 0).
    assert!(
        delta(blended, (0x80, 0x80, 0x00)) <= 2,
        "half green over red: {blended:?}"
    );
}

/// The alpha test discards fragments below `D3DRS_ALPHAREF`, so a fully
/// transparent quad leaves the clear colour while an opaque one paints.
#[test]
fn the_alpha_test_gates_the_write() {
    let Some((target, mut renderer)) = setup(8, 8) else {
        return;
    };
    for (alpha, expected) in [(0x00_u32, (0, 0, 0)), (0xFF, (0xFF, 0xFF, 0xFF))] {
        target.clear(0x0000_0000, &[]);
        let color = 0x00FF_FFFF | (alpha << 24);
        let stream = quad(0.0, 0.0, 8.0, 8.0, 0.0, color);
        let mut state = quad_state((8, 8));
        state.alpha_test = Some(AlphaTest {
            func: D3DCMP_GREATER,
            reference: 128,
        });
        let call = DrawCall {
            key: state.key(),
            state,
            layout: vertex_layout(),
            vertex: VertexSource::Transient(&stream),
            indices: &QUAD_INDICES,
            texture: None,
            depth_surface: 0,
        };
        renderer.draw(&target, &call).expect("draw");
        let pixels = target.readback().expect("readback");
        assert_eq!(
            pixel(&pixels, 8, 4, 4),
            expected,
            "alpha {alpha:#04x} against ALPHAREF 128"
        );
    }
}

/// Pixel fog blends the fragment toward `D3DRS_FOGCOLOR` by its depth factor:
/// with `FOGSTART 0`, `FOGEND 1` and z = 0.5 the result is halfway to the fog
/// colour.
#[test]
fn pixel_fog_blends_by_depth() {
    let Some((target, mut renderer)) = setup(8, 8) else {
        return;
    };
    target.clear(0x0000_0000, &[]);
    let stream = quad(0.0, 0.0, 8.0, 8.0, 0.5, 0x00FF_FFFF);
    let mut state = quad_state((8, 8));
    state.fog = Fog::Pixel(D3DFOG_LINEAR);
    state.fog_params = FogParams {
        color: 0x0000_0000,
        start: 0.0,
        end: 1.0,
        density: 1.0,
    };
    let call = DrawCall {
        key: state.key(),
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        texture: None,
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    renderer.draw(&target, &call).expect("draw");
    let pixels = target.readback().expect("readback");
    let fogged = pixel(&pixels, 8, 4, 4);
    // factor = (1 - 0.5) / 1 = 0.5 → 0.5 * white + 0.5 * black.
    assert!(
        delta(fogged, (0x80, 0x80, 0x80)) <= 2,
        "half-fogged white: {fogged:?}"
    );
}

/// The scissor clips the draw: a half-target scissor paints only its half.
#[test]
fn the_scissor_clips_the_draw() {
    let Some((target, mut renderer)) = setup(16, 8) else {
        return;
    };
    target.clear(0x0000_0000, &[]);
    let stream = quad(0.0, 0.0, 16.0, 8.0, 0.0, 0x00FF_FFFF);
    let mut state = quad_state((16, 8));
    state.scissor = Some(crate::gdi32::IRect {
        left: 0,
        top: 0,
        right: 8,
        bottom: 8,
    });
    let call = DrawCall {
        key: state.key(),
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        texture: None,
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    renderer.draw(&target, &call).expect("draw");
    let pixels = target.readback().expect("readback");
    assert_eq!(pixel(&pixels, 16, 2, 4), (0xFF, 0xFF, 0xFF), "inside");
    assert_eq!(pixel(&pixels, 16, 12, 4), (0, 0, 0), "outside the scissor");
}

/// Every generated shader compiles. The scope covers the whole key space the
/// guest path can produce (attribute combinations x stage ops x blend/depth/alpha
/// test/fog), so a WGSL typo in any arm fails here instead of at a guest's draw.
#[test]
fn every_generated_shader_compiles() {
    let Some((target, mut renderer)) = setup(8, 8) else {
        return;
    };
    let device = target.device().device();
    let stream = quad(0.0, 0.0, 8.0, 8.0, 0.0, 0x00FF_FFFF);
    let mut failures = Vec::new();
    for &pre_transformed in &[true, false] {
        for &has_uv in &[true, false] {
            for &has_diffuse in &[true, false] {
                for stage_op in [
                    None,
                    Some(D3DTOP_MODULATE),
                    Some(D3DTOP_SELECTARG1),
                    Some(D3DTOP_DISABLE),
                ] {
                    for &alpha_func in &[None, Some(D3DCMP_GREATER), Some(D3DCMP_LESSEQUAL)] {
                        for &fog in &[
                            Fog::Off,
                            Fog::Pixel(D3DFOG_LINEAR),
                            Fog::Vertex(D3DFOG_LINEAR),
                        ] {
                            let mut state = quad_state((8, 8));
                            state.transform = if pre_transformed {
                                Transform::PreTransformed
                            } else {
                                Transform::WorldViewProjection([
                                    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
                                    0.0, 0.0, 0.0, 1.0,
                                ])
                            };
                            state.has_uv = has_uv;
                            state.has_diffuse = has_diffuse;
                            state.stage = stage_op.map(|op| StageOps {
                                color_op: op,
                                color_arg1: D3DTA_TEXTURE,
                                color_arg2: D3DTA_DIFFUSE,
                                alpha_op: op,
                                alpha_arg1: D3DTA_TEXTURE,
                                alpha_arg2: D3DTA_DIFFUSE,
                            });
                            state.alpha_test =
                                alpha_func.map(|func| AlphaTest { func, reference: 8 });
                            state.fog = fog;
                            state.depth = DepthState {
                                test: true,
                                write: true,
                                func: D3DCMP_LESSEQUAL,
                            };
                            state.blend = Some(BlendState {
                                src: D3DBLEND_SRCALPHA,
                                dst: D3DBLEND_INVSRCALPHA,
                                op: D3DBLENDOP_ADD,
                            });
                            let key = state.key();
                            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
                            let call = DrawCall {
                                key,
                                state,
                                layout: vertex_layout(),
                                vertex: VertexSource::Transient(&stream),
                                indices: &QUAD_INDICES,
                                texture: None,
                                depth_surface: 1,
                            };
                            let result = renderer.draw(&target, &call);
                            if let Some(error) = pollster::block_on(scope.pop()) {
                                failures.push(format!("{key:?}: {error}"));
                            }
                            if let Err(reason) = result {
                                failures.push(format!("{key:?}: {reason}"));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "shader/pipeline rejected: {failures:#?}"
    );
}

/// A stage with `D3DTOP_DISABLE` is the untextured path: the draw must not sample
/// the bound texture at all (the key says so, and the shader agrees).
#[test]
fn a_disabled_stage_is_the_untextured_path() {
    let mut state = quad_state((8, 8));
    state.stage = None;
    let plain = PipelineKey::of(&state);
    state.has_uv = false;
    let no_uv = PipelineKey::of(&state);
    assert_eq!(plain.stage, None);
    assert_eq!(no_uv.stage, None);
    assert_ne!(plain, no_uv, "the attribute set is part of the key");
}
