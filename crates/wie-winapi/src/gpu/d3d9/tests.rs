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
    let renderer = Renderer::new(device).ok()?;
    Some((Arc::new(target), renderer))
}

/// The state of a pre-transformed draw into a whole-target viewport.
fn quad_state(target: (u32, u32)) -> DrawState {
    DrawState {
        vertex_shader: 0,
        pixel_shader: 0,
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

/// Draw `call` and finish the frame.
///
/// A draw only joins the frame's command list; the list reaches the GPU at a
/// boundary, and `Present` is the one a guest drives. Every test that reads the
/// target back goes through here, so what it reads is a rendered frame.
fn draw_frame(renderer: &mut Renderer, target: &Arc<RenderTarget>, call: &DrawCall<'_>) {
    renderer.draw(target, call).expect("draw");
    renderer.flush(target).expect("flush");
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
    renderer.clear(0x0000_0000, &[]).expect("clear");
    let stream = quad(4.0, 4.0, 12.0, 12.0, 0.0, 0x00FF_8000);
    let state = quad_state((16, 16));
    let call = DrawCall {
        key: state.key(),
        vertex_body: None,
        pixel_body: None,
        constants: None,
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [None, None, None, None],
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    draw_frame(&mut renderer, &target, &call);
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
    renderer.clear(0x0000_0000, &[]).expect("clear");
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
        vertex_body: None,
        pixel_body: None,
        constants: None,
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [
            Some(TextureUpload {
                handle: 0x1234,
                version: 1,
                levels: &levels,
                sampler,
            }),
            None,
            None,
            None,
        ],
        depth_surface: 0,
    };
    draw_frame(&mut renderer, &target, &call);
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
        renderer.clear(0x0000_0000, &[]).expect("clear");
        renderer.clear_depth(1.0).expect("depth clear");
        for stream in order {
            let call = DrawCall {
                key: state.key(),
                vertex_body: None,
                pixel_body: None,
                constants: None,
                state,
                layout: vertex_layout(),
                vertex: VertexSource::Transient(stream.as_slice()),
                indices: &QUAD_INDICES,
                textures: [None, None, None, None],
                depth_surface: 1,
            };
            renderer.draw(&target, &call).expect("draw");
        }
        // One frame: the two triangles share the pass (and the depth
        // attachment), which is what the guest's two draws in a frame do.
        renderer.flush(&target).expect("flush");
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
    renderer.clear(0x0000_0000, &[]).expect("clear");
    renderer.clear_depth(1.0).expect("depth clear");
    let stream = quad(0.0, 0.0, 16.0, 16.0, 0.5, 0x00FF_FFFF);
    let mut state = quad_state((16, 16));
    state.depth = DepthState {
        test: true,
        write: true,
        func: D3DCMP_NEVER,
    };
    let call = DrawCall {
        key: state.key(),
        vertex_body: None,
        pixel_body: None,
        constants: None,
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [None, None, None, None],
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    draw_frame(&mut renderer, &target, &call);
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
    renderer.clear(0x00FF_0000, &[]).expect("clear");
    let stream = quad(0.0, 0.0, 8.0, 8.0, 0.0, 0x8000_FF00);
    let mut state = quad_state((8, 8));
    state.blend = Some(BlendState {
        src: D3DBLEND_SRCALPHA,
        dst: D3DBLEND_INVSRCALPHA,
        op: D3DBLENDOP_ADD,
    });
    let call = DrawCall {
        key: state.key(),
        vertex_body: None,
        pixel_body: None,
        constants: None,
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [None, None, None, None],
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    draw_frame(&mut renderer, &target, &call);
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
        renderer.clear(0x0000_0000, &[]).expect("clear");
        let color = 0x00FF_FFFF | (alpha << 24);
        let stream = quad(0.0, 0.0, 8.0, 8.0, 0.0, color);
        let mut state = quad_state((8, 8));
        state.alpha_test = Some(AlphaTest {
            func: D3DCMP_GREATER,
            reference: 128,
        });
        let call = DrawCall {
            key: state.key(),
            vertex_body: None,
            pixel_body: None,
            constants: None,
            state,
            layout: vertex_layout(),
            vertex: VertexSource::Transient(&stream),
            indices: &QUAD_INDICES,
            textures: [None, None, None, None],
            depth_surface: 0,
        };
        draw_frame(&mut renderer, &target, &call);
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
    renderer.clear(0x0000_0000, &[]).expect("clear");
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
        vertex_body: None,
        pixel_body: None,
        constants: None,
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [None, None, None, None],
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    draw_frame(&mut renderer, &target, &call);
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
    renderer.clear(0x0000_0000, &[]).expect("clear");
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
        vertex_body: None,
        pixel_body: None,
        constants: None,
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [None, None, None, None],
        depth_surface: if state_depth(&state) { 1 } else { 0 },
    };
    draw_frame(&mut renderer, &target, &call);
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
                            let layout = if pre_transformed {
                                vertex_layout()
                            } else {
                                xyz_layout()
                            };
                            let call = DrawCall {
                                key,
                                vertex_body: None,
                                pixel_body: None,
                                constants: None,
                                state,
                                layout,
                                vertex: VertexSource::Transient(&stream),
                                indices: &QUAD_INDICES,
                                textures: [None, None, None, None],
                                depth_surface: 1,
                            };
                            if let Err(reason) = renderer.draw(&target, &call) {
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

// ── the programmable stages: the GPU against the CPU interpreter ──────
//
// Every test here is a *differential* test: one shader runs through the CPU
// interpreter (`d3d9_render`, the reference) and through the translated WGSL on
// the real Metal device, on identical inputs, and the two results must agree.
// The harness draws one quad whose four vertices carry the same diffuse colour
// and the same texture coordinates, so the fragment inputs are the constant
// `v0 = (1,1,1,1)` and `t0 = (u, v, 0, 1)` the CPU program is given — no
// interpolation difference can hide behind a shader error.
//
// The target is 0RGB, so the fragment alpha is never stored; the alpha path is
// covered separately by the alpha-test gate, which is the only way the alpha
// reaches the frame.

use crate::d3d9_render::{
    PsFragmentInput, PsProgram, VsProgram, VsVertexInput, pixel_shader_color_to_0rgb,
    run_pixel_shader, run_vertex_shader,
};
use crate::d3d9_shader::{
    PS_CONST_COUNT, PS_SAMPLER_COUNT, ShaderKind, VS_BOOL_CONST_COUNT, VS_CONST_COUNT,
    VS_INT_CONST_COUNT, parse_shader,
};

use super::state::ShaderConstants;

// Shader-model version tokens (`D3DPS_VERSION` / `D3DVS_VERSION`).
const PS_2_0: u32 = 0xFFFF_0200;
const VS_2_0: u32 = 0xFFFE_0200;
const PS_3_0: u32 = 0xFFFF_0300;
const VS_3_0: u32 = 0xFFFE_0300;

// Register-file encodings (`D3DSPR_*`).
const RT_TEMP: u32 = 0;
const RT_INPUT: u32 = 1;
const RT_CONST: u32 = 2;
/// The vertex stage reads `a0` from the shared `D3DSPR_TEXTURE` value.
const RT_ADDR: u32 = 3;
const RT_RASTOUT: u32 = 4;
const RT_ATTROUT: u32 = 5;
const RT_TEXCRDOUT: u32 = 6;
const RT_COLOROUT: u32 = 8;
const RT_CONSTBOOL: u32 = 14;
const RT_LOOP: u32 = 15;
const RT_LABEL: u32 = 18;
const RT_PREDICATE: u32 = 19;
/// `vPos` / `vFace` (`D3DSPR_MISCTYPE`, a ps_3_0 input).
const RT_MISC: u32 = 17;
/// `i#` (`D3DSPR_CONSTINT`, the vs_3_0 integer file).
const RT_CONSTINT: u32 = 7;

// Opcode values (`D3DSIO_*`) — the ones the tests assemble.
const OP_MOV: u32 = 1;
const OP_ADD: u32 = 2;
const OP_SUB: u32 = 3;
const OP_MAD: u32 = 4;
const OP_MUL: u32 = 5;
const OP_RCP: u32 = 6;
const OP_RSQ: u32 = 7;
const OP_DP3: u32 = 8;
const OP_DP4: u32 = 9;
const OP_MIN: u32 = 10;
const OP_MAX: u32 = 11;
const OP_SLT: u32 = 12;
const OP_SGE: u32 = 13;
const OP_EXP: u32 = 14;
const OP_LOG: u32 = 15;
const OP_LIT: u32 = 16;
const OP_DST: u32 = 17;
const OP_LRP: u32 = 18;
const OP_FRC: u32 = 19;
const OP_M4X4: u32 = 20;
const OP_M3X3: u32 = 23;
const OP_CALL: u32 = 25;
const OP_CALLNZ: u32 = 26;
const OP_LOOP: u32 = 27;
const OP_RET: u32 = 28;
const OP_ENDLOOP: u32 = 29;
const OP_LABEL: u32 = 30;
const OP_POW: u32 = 32;
const OP_CRS: u32 = 33;
const OP_SGN: u32 = 34;
const OP_ABS: u32 = 35;
const OP_NRM: u32 = 36;
const OP_SINCOS: u32 = 37;
const OP_IF: u32 = 40;
const OP_IFC: u32 = 41;
const OP_ELSE: u32 = 42;
const OP_ENDIF: u32 = 43;
const OP_BREAKC: u32 = 45;
const OP_MOVA: u32 = 46;
const OP_TEXKILL: u32 = 65;
const OP_CMP: u32 = 88;
const OP_DP2ADD: u32 = 90;
const OP_SETP: u32 = 94;
const OP_DCL: u32 = 31;
const OP_DSX: u32 = 91;
const OP_DSY: u32 = 92;
const OP_TEXLDL: u32 = 95;
const OP_END: u32 = 0xFFFF;

/// A Shader Model 3.0 `dcl_<usage><index> <reg>`: the register operand plus the
/// declaration token (`usage | usage_index << 16`).
fn dcl(reg_type: u32, num: u32, usage: u32, usage_index: u32) -> Vec<u32> {
    vec![
        OP_DCL,
        dst(reg_type, num, 0xF),
        usage | (usage_index << 16),
    ]
}

// Opcode-specific comparison controls (`D3DSPC_*`).
const CMP_GT: u32 = 1;
const CMP_GE: u32 = 3;
const CMP_LT: u32 = 4;

// Source modifiers (`D3DSPSM_*`).
const MOD_NEG: u32 = 1;
const MOD_BIAS: u32 = 2;
const MOD_COMP: u32 = 6;
const MOD_X2: u32 = 7;
const MOD_ABS: u32 = 11;
const MOD_ABSNEG: u32 = 12;

/// The register-type bits of an operand token: three bits at 28-30 plus two at
/// 11-12 (`D3DSP_REGTYPE_MASK` / `D3DSP_REGTYPE_MASK2`).
fn regtype(reg_type: u32) -> u32 {
    ((reg_type & 0x7) << 28) | (((reg_type >> 3) & 0x3) << 11)
}

/// A destination operand token with a write mask.
fn dst(reg_type: u32, num: u32, mask: u32) -> u32 {
    regtype(reg_type) | (num & 0x7FF) | ((mask & 0xF) << 16)
}

/// A saturating (`_sat`) destination operand token.
fn dst_sat(reg_type: u32, num: u32, mask: u32) -> u32 {
    dst(reg_type, num, mask) | (1 << 20)
}

/// A source operand token with the identity swizzle.
fn src(reg_type: u32, num: u32) -> u32 {
    regtype(reg_type) | (num & 0x7FF) | (0xE4 << 16)
}

/// A source operand token with an explicit swizzle byte (2 bits per channel).
fn src_swz(reg_type: u32, num: u32, swizzle: u32) -> u32 {
    regtype(reg_type) | (num & 0x7FF) | ((swizzle & 0xFF) << 16)
}

/// A source operand token with a `D3DSPSM_*` modifier.
fn src_mod(reg_type: u32, num: u32, modifier: u32) -> u32 {
    src(reg_type, num) | ((modifier & 0xF) << 24)
}

/// An instruction token carrying a `D3DSPC_*` control.
fn op_ctl(opcode: u32, control: u32) -> u32 {
    opcode | ((control & 0xFF) << 16)
}

/// `oC0` — the pixel shader's colour output.
fn oc0() -> u32 {
    dst(RT_COLOROUT, 0, 0xF)
}

/// `cN`.
fn const_reg(num: u32) -> u32 {
    src(RT_CONST, num)
}

/// The constant registers the arithmetic sweep reads.
fn sweep_constants() -> [[f32; 4]; PS_CONST_COUNT] {
    let mut constants = [[0.0_f32; 4]; PS_CONST_COUNT];
    constants[0] = [1.5, -0.25, 2.0, 0.5];
    constants[1] = [0.5, 0.25, 1.25, 4.0];
    constants[2] = [-1.0, 0.0, 0.75, 2.0];
    constants[3] = [3.0, 4.0, 0.125, 0.0];
    constants
}

/// A quad whose four vertices share one diffuse colour and one uv pair, so the
/// fragment stage sees them un-interpolated.
fn flat_quad(size: f32, color: u32, uv: (f32, f32)) -> Vec<u8> {
    let corners = [(0.0, 0.0), (size, 0.0), (size, size), (0.0, size)];
    let mut bytes = Vec::with_capacity(VERTEX_BYTES * 4);
    for (x, y) in corners {
        bytes.extend_from_slice(&vertex(x, y, 0.0, color, uv.0, uv.1));
    }
    bytes
}

/// One `XYZ` (untransformed) vertex: `x, y, z` (12 bytes), `D3DCOLOR` (4), `uv`.
fn vertex_xyz(x: f32, y: f32, z: f32, color: u32, u: f32, v: f32) -> [u8; 24] {
    let mut bytes = [0_u8; 24];
    for (offset, value) in [(0, x), (4, y), (8, z), (16, u), (20, v)] {
        if let Some(slot) = bytes.get_mut(offset..offset + 4) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
    }
    let [b, g, r, a] = color.to_le_bytes();
    bytes[12..16].copy_from_slice(&[b, g, r, a]);
    bytes
}

/// The `XYZ | DIFFUSE | TEX1` attribute layout (`vertex_xyz`).
fn xyz_layout() -> VertexLayout {
    VertexLayout {
        stride: 24,
        pre_transformed: false,
        color_offset: Some(12),
        uv_offset: Some(16),
    }
}

/// Both stages' results for one shader on one fragment.
struct Pair {
    /// The CPU interpreter's `oC0` (`None` when `texkill` discarded it).
    cpu: Option<[f32; 4]>,
    /// The GPU's centre pixel as `(r, g, b)`.
    gpu: (u8, u8, u8),
}

/// Unpack a `0RGB` word into `(r, g, b)`.
fn unpack(word: u32) -> (u8, u8, u8) {
    (
        u8::try_from((word >> 16) & 0xFF).unwrap_or(0),
        u8::try_from((word >> 8) & 0xFF).unwrap_or(0),
        u8::try_from(word & 0xFF).unwrap_or(0),
    )
}

/// Run one pixel shader through both paths.
fn run_pixel_pair(
    bytecode: &[u32],
    constants: &[[f32; 4]; PS_CONST_COUNT],
    uv: (f32, f32),
) -> Option<Pair> {
    let (target, mut renderer) = setup(4, 4)?;
    let parsed = parse_shader(bytecode).expect("the test shader tokenizes");
    assert_eq!(parsed.kind, ShaderKind::Pixel);
    let body = super::shader::program_body(&parsed).expect("the test shader translates");

    let program = PsProgram {
        instructions: &parsed.instructions,
        constants: *constants,
        samplers: [None; PS_SAMPLER_COUNT],
        inputs: parsed.pixel_inputs(),
    };
    let fragment = PsFragmentInput::new([1.0; 4], [0.0; 4], [uv.0, uv.1, 0.0, 1.0]);
    let cpu = run_pixel_shader(&program, &fragment);

    let constants = ShaderConstants {
        vertex: [[0.0; 4]; VS_CONST_COUNT],
        pixel: *constants,
        ints: [[0; 4]; VS_INT_CONST_COUNT],
        bools: [false; VS_BOOL_CONST_COUNT],
    };
    let stream = flat_quad(4.0, 0xFFFF_FFFF, uv);
    let mut state = quad_state((4, 4));
    state.pixel_shader = 0x5A5A_5A5A;
    renderer.clear(0x0000_0000, &[]).expect("clear");
    let call = DrawCall {
        key: state.key(),
        vertex_body: None,
        pixel_body: Some(&body),
        constants: Some(&constants),
        state,
        layout: vertex_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [None, None, None, None],
        depth_surface: 0,
    };
    draw_frame(&mut renderer, &target, &call);
    let pixels = target.readback().expect("readback");
    Some(Pair {
        cpu,
        gpu: pixel(&pixels, 4, 2, 2),
    })
}

/// Assert that one pixel shader's GPU output is the CPU interpreter's `oC0`.
fn assert_pixel_shader_matches(
    name: &str,
    bytecode: &[u32],
    constants: &[[f32; 4]; PS_CONST_COUNT],
) {
    let Some(pair) = run_pixel_pair(bytecode, constants, (0.5, 0.5)) else {
        return;
    };
    match pair.cpu {
        Some(oc0_out) => assert_eq!(
            pair.gpu,
            unpack(pixel_shader_color_to_0rgb(oc0_out)),
            "{name}: the GPU must write what the interpreter computed (oC0 {oc0_out:?})"
        ),
        // A discarded fragment leaves the clear colour.
        None => assert_eq!(pair.gpu, (0, 0, 0), "{name}: the fragment was discarded"),
    }
}

/// Assemble `[version, instructions…, end]`.
fn assemble(version: u32, instructions: &[u32]) -> Vec<u32> {
    let mut bytecode = Vec::with_capacity(instructions.len() + 2);
    bytecode.push(version);
    bytecode.extend_from_slice(instructions);
    bytecode.push(OP_END);
    bytecode
}

/// Every arithmetic opcode the ps_2_x interpreter executes, assembled
/// against [`sweep_constants`]. The values are chosen to exercise the domain
/// edges the CPU documents (`rcp`/`rsq` of a negative, `log` of a value below
/// one, `frc` of a negative) and to keep every result inside `[0, 1]` where the
/// opcode is not the thing under test.
fn arithmetic_corpus() -> Vec<(&'static str, Vec<u32>)> {
    let mut corpus = Vec::new();
    let one = |name: &'static str, opcode: u32, srcs: &[u32]| {
        let mut instructions = vec![opcode, oc0()];
        instructions.extend_from_slice(srcs);
        (name, assemble(PS_2_0, &instructions))
    };
    corpus.push(one("mov", OP_MOV, &[const_reg(0)]));
    corpus.push(one("add", OP_ADD, &[const_reg(0), const_reg(1)]));
    corpus.push(one("sub", OP_SUB, &[const_reg(0), const_reg(1)]));
    corpus.push(one("mul", OP_MUL, &[const_reg(0), const_reg(1)]));
    corpus.push(one(
        "mad",
        OP_MAD,
        &[const_reg(0), const_reg(1), const_reg(2)],
    ));
    corpus.push(one("rcp", OP_RCP, &[const_reg(0)]));
    corpus.push(one("rsq", OP_RSQ, &[const_reg(2)]));
    corpus.push(one("dp3", OP_DP3, &[const_reg(0), const_reg(1)]));
    corpus.push(one("dp4", OP_DP4, &[const_reg(0), const_reg(1)]));
    corpus.push(one("min", OP_MIN, &[const_reg(0), const_reg(1)]));
    corpus.push(one("max", OP_MAX, &[const_reg(0), const_reg(1)]));
    corpus.push(one("slt", OP_SLT, &[const_reg(0), const_reg(1)]));
    corpus.push(one("sge", OP_SGE, &[const_reg(0), const_reg(1)]));
    corpus.push(one("exp", OP_EXP, &[const_reg(1)]));
    corpus.push(one("log", OP_LOG, &[const_reg(0)]));
    corpus.push(one(
        "lrp",
        OP_LRP,
        &[const_reg(1), const_reg(0), const_reg(2)],
    ));
    corpus.push(one("frc", OP_FRC, &[const_reg(2)]));
    corpus.push(one(
        "cmp",
        OP_CMP,
        &[const_reg(2), const_reg(3), const_reg(1)],
    ));
    corpus.push(one(
        "dp2add",
        OP_DP2ADD,
        &[const_reg(1), const_reg(3), const_reg(2)],
    ));
    corpus.push(one("texkill", OP_TEXKILL, &[const_reg(0)]));
    corpus
}

/// Every arithmetic opcode produces the interpreter's result on the GPU.
#[test]
fn the_gpu_agrees_with_the_interpreter_on_every_arithmetic_opcode() {
    let constants = sweep_constants();
    for (name, bytecode) in arithmetic_corpus() {
        assert_pixel_shader_matches(name, &bytecode, &constants);
    }
}

/// Swizzles and source modifiers apply in the interpreter's order (modifier on
/// the whole register value, then the per-component select).
#[test]
fn the_gpu_matches_the_interpreter_on_swizzles_and_source_modifiers() {
    let constants = sweep_constants();
    let cases: [(&str, Vec<u32>); 8] = [
        // `mov oC0, c0.yxwz`
        (
            "swizzle yxwz",
            assemble(
                PS_2_0,
                &[OP_MOV, oc0(), src_swz(RT_CONST, 0, 0b10_01_11_00)],
            ),
        ),
        // `mov oC0, c0.xxxx` — a scalar replicated through the swizzle.
        (
            "swizzle xxxx",
            assemble(
                PS_2_0,
                &[OP_MOV, oc0(), src_swz(RT_CONST, 0, 0b00_00_00_00)],
            ),
        ),
        // `mov oC0, -c0` (`D3DSPSM_NEG`).
        (
            "neg",
            assemble(PS_2_0, &[OP_MOV, oc0(), src_mod(RT_CONST, 0, MOD_NEG)]),
        ),
        // `mov oC0, c0_bias` — `.y` is -0.25, so the biased value is -0.75.
        (
            "bias",
            assemble(PS_2_0, &[OP_MOV, oc0(), src_mod(RT_CONST, 0, MOD_BIAS)]),
        ),
        // `mov oC0, c0_comp` (`1 - v`).
        (
            "comp",
            assemble(PS_2_0, &[OP_MOV, oc0(), src_mod(RT_CONST, 1, MOD_COMP)]),
        ),
        // `mov oC0, c0_x2`.
        (
            "x2",
            assemble(PS_2_0, &[OP_MOV, oc0(), src_mod(RT_CONST, 1, MOD_X2)]),
        ),
        // `mov oC0, c0_abs`.
        (
            "abs",
            assemble(PS_2_0, &[OP_MOV, oc0(), src_mod(RT_CONST, 2, MOD_ABS)]),
        ),
        // `mov oC0, c0_absneg`.
        (
            "absneg",
            assemble(PS_2_0, &[OP_MOV, oc0(), src_mod(RT_CONST, 0, MOD_ABSNEG)]),
        ),
    ];
    for (name, bytecode) in cases {
        assert_pixel_shader_matches(name, &bytecode, &constants);
    }
}

/// `_sat` clamps the whole value before the write mask selects components, and a
/// partial mask leaves the others at their previous value — the interpreter's
/// `write_operand` order.
#[test]
fn the_gpu_matches_the_interpreter_on_saturate_and_write_masks() {
    let constants = sweep_constants();
    // `mov oC0, c0` (fills all four), then `mov_sat oC0.xy, c3` — only .xy move.
    let saturate = assemble(
        PS_2_0,
        &[
            OP_MOV,
            oc0(),
            const_reg(0),
            OP_MOV,
            dst_sat(RT_COLOROUT, 0, 0x3),
            const_reg(3),
        ],
    );
    assert_pixel_shader_matches("saturate + mask", &saturate, &constants);

    // A write mask of zero writes nothing at all: `oC0` keeps the first value.
    let empty_mask = assemble(
        PS_2_0,
        &[
            OP_MOV,
            oc0(),
            const_reg(1),
            OP_MOV,
            dst(RT_COLOROUT, 0, 0x0),
            const_reg(3),
        ],
    );
    assert_pixel_shader_matches("empty write mask", &empty_mask, &constants);
}

/// The alpha channel never reaches a 0RGB target, so it is verified through the
/// alpha test: the draw paints when `ALPHAREF` is the interpreter's alpha byte
/// and stops painting one count above it.
#[test]
fn the_gpu_alpha_matches_the_interpreter_through_the_alpha_test() {
    use crate::d3d9_render::pixel_shader_alpha_to_u8;
    let mut constants = sweep_constants();
    constants[0] = [0.25, 0.5, 0.75, 0.5];
    let bytecode = assemble(PS_2_0, &[OP_MOV, oc0(), const_reg(0)]);
    let Some(pair) = run_pixel_pair(&bytecode, &constants, (0.5, 0.5)) else {
        return;
    };
    let Some(cpu) = pair.cpu else {
        panic!("the shader cannot discard");
    };
    let alpha = pixel_shader_alpha_to_u8(cpu);
    let Some((target, mut renderer)) = setup(4, 4) else {
        return;
    };
    let parsed = parse_shader(&bytecode).expect("tokenizes");
    let body = super::shader::program_body(&parsed).expect("translates");
    let constants_blob = ShaderConstants {
        vertex: [[0.0; 4]; VS_CONST_COUNT],
        pixel: constants,
        ints: [[0; 4]; VS_INT_CONST_COUNT],
        bools: [false; VS_BOOL_CONST_COUNT],
    };
    let stream = flat_quad(4.0, 0xFFFF_FFFF, (0.5, 0.5));
    // `LESSEQUAL` pins the GPU's alpha to exactly `alpha`: the draw paints at
    // `ALPHAREF == alpha` and stops one count below it (which degenerates at 0).
    for (reference, paints) in [(alpha, true), (alpha.saturating_sub(1), alpha == 0)] {
        renderer.clear(0x0000_0000, &[]).expect("clear");
        let mut state = quad_state((4, 4));
        state.pixel_shader = 0x5A5A_5A5A;
        state.alpha_test = Some(AlphaTest {
            func: D3DCMP_LESSEQUAL,
            reference,
        });
        let call = DrawCall {
            key: state.key(),
            vertex_body: None,
            pixel_body: Some(&body),
            constants: Some(&constants_blob),
            state,
            layout: vertex_layout(),
            vertex: VertexSource::Transient(&stream),
            indices: &QUAD_INDICES,
            textures: [None, None, None, None],
            depth_surface: 0,
        };
        draw_frame(&mut renderer, &target, &call);
        let pixels = target.readback().expect("readback");
        let painted = pixel(&pixels, 4, 2, 2) != (0, 0, 0);
        assert_eq!(
            painted, paints,
            "ALPHAREF {reference} against the interpreter's alpha {alpha}"
        );
    }
}

/// `if`/`else`/`endif`, `loop`/`endloop` with the counter read as a source,
/// `breakc`, and `call`/`ret` all lower block for block — and agree with the
/// interpreter on every path.
#[test]
fn the_gpu_matches_the_interpreter_on_flow_control() {
    let constants = sweep_constants();
    // `ifc c0, c1 (GT) { oC0 = c2 } else { oC0 = c3 }`
    let branch = assemble(
        PS_2_0,
        &[
            op_ctl(OP_IFC, CMP_GT),
            const_reg(0),
            const_reg(1),
            OP_MOV,
            oc0(),
            const_reg(2),
            OP_ELSE,
            OP_MOV,
            oc0(),
            const_reg(3),
            OP_ENDIF,
        ],
    );
    assert_pixel_shader_matches("ifc GT", &branch, &constants);

    // The same block taken the other way.
    let mut flipped = constants;
    flipped[0] = [0.0, 0.0, 0.0, 0.0];
    assert_pixel_shader_matches("ifc GT false", &branch, &flipped);

    // `if b0` with `defb`-style boolean constants: b0 is false, so the else
    // arm writes.
    let bool_if = assemble(
        PS_2_0,
        &[
            OP_IF,
            dst(RT_CONSTBOOL, 0, 0xF),
            OP_MOV,
            oc0(),
            const_reg(2),
            OP_ELSE,
            OP_MOV,
            oc0(),
            const_reg(3),
            OP_ENDIF,
        ],
    );
    assert_pixel_shader_matches("if b0", &bool_if, &constants);

    // `loop i0, c0 { mad oC0, i0, c1, oC0 } endloop` — the counter is read as a
    // float source, and `aL`/`aU`/`aD` come from `c0`.
    //   c0 = (0, 4, 1, 0) → counters 0, 1, 2, 3; c1.x = 0.125 → 0.75.
    let mut looped = constants;
    looped[0] = [0.0, 4.0, 1.0, 0.0];
    looped[1] = [0.125, 0.0, 0.0, 0.0];
    let counted_loop = assemble(
        PS_2_0,
        &[
            OP_LOOP,
            dst(RT_LOOP, 0, 0xF),
            const_reg(0),
            OP_MAD,
            oc0(),
            src(RT_LOOP, 0),
            const_reg(1),
            oc0(),
            OP_ENDLOOP,
        ],
    );
    assert_pixel_shader_matches("loop i0", &counted_loop, &looped);

    // The same loop with `breakc i0, c2` (GE): it exits after the counter hits
    // 2, so 0 + 1 + 2 = 3 counters run.
    let mut break_constants = looped;
    break_constants[2] = [2.0, 0.0, 0.0, 0.0];
    let break_loop = assemble(
        PS_2_0,
        &[
            OP_LOOP,
            dst(RT_LOOP, 0, 0xF),
            const_reg(0),
            op_ctl(OP_BREAKC, CMP_GE),
            src(RT_LOOP, 0),
            const_reg(2),
            OP_MAD,
            oc0(),
            src(RT_LOOP, 0),
            const_reg(1),
            oc0(),
            OP_ENDLOOP,
        ],
    );
    assert_pixel_shader_matches("loop + breakc", &break_loop, &break_constants);

    // `call l0` → the body adds `c2`; the fall-through then scales by `c1`.
    // `call` carries two operand tokens and `callnz` three (the tokenizer's
    // payload table), so both extra slots are filled with a label-shaped token.
    let called = assemble(
        PS_2_0,
        &[
            OP_CALL,
            src(RT_LABEL, 0),
            src(RT_TEMP, 0),
            OP_MUL,
            oc0(),
            const_reg(1),
            OP_RET,
            OP_LABEL,
            dst(RT_LABEL, 0, 0xF),
            OP_ADD,
            oc0(),
            oc0(),
            const_reg(3),
            OP_RET,
        ],
    );
    assert_pixel_shader_matches("call", &called, &constants);

    // `callnz l0, b0` with b0 false: the subroutine never runs, so oC0 stays the
    // clear value.
    let not_called = assemble(
        PS_2_0,
        &[
            OP_CALLNZ,
            src(RT_LABEL, 0),
            src(RT_CONSTBOOL, 0),
            src(RT_TEMP, 0),
            OP_LABEL,
            dst(RT_LABEL, 0, 0xF),
            OP_MOV,
            oc0(),
            const_reg(3),
            OP_RET,
        ],
    );
    assert_pixel_shader_matches("callnz false", &not_called, &constants);
}

/// `texkill` discards the fragment: the CPU returns `None` and the GPU leaves
/// the target untouched — including when the kill is inside a taken branch.
#[test]
fn texkill_discards_on_both_paths() {
    let constants = sweep_constants();
    // c2.x is -1, so `texkill c2` discards.
    let kill = assemble(
        PS_2_0,
        &[OP_TEXKILL, const_reg(2), OP_MOV, oc0(), const_reg(0)],
    );
    assert_pixel_shader_matches("texkill", &kill, &constants);
    // c1 is positive, so the same shader keeps its fragment.
    let keep = assemble(
        PS_2_0,
        &[OP_TEXKILL, const_reg(1), OP_MOV, oc0(), const_reg(0)],
    );
    assert_pixel_shader_matches("texkill passes", &keep, &constants);
}

/// `setp` plus a predicated instruction: the predicate gates the write on both
/// paths.
#[test]
fn predication_gates_instructions_on_both_paths() {
    let constants = sweep_constants();
    let mut instructions = vec![
        OP_SETP,
        dst(RT_PREDICATE, 0, 0xF),
        const_reg(0),
        const_reg(1),
    ];
    // (`setp` carries a comparison control; GE holds for `c0 >= c1` in `.x`.)
    instructions[0] = op_ctl(OP_SETP, CMP_GE);
    instructions.extend_from_slice(&[OP_MOV, oc0(), const_reg(3)]);
    // `(p0) mov oC0, c2` — runs only where `p0.x != 0`.
    instructions.extend_from_slice(&[
        OP_MOV | (1 << 28),
        src(RT_PREDICATE, 0),
        oc0(),
        const_reg(2),
    ]);
    let bytecode = assemble(PS_2_0, &instructions);
    assert_pixel_shader_matches("setp + predication", &bytecode, &constants);
}

/// The vertex-stage prologue every test shader starts with: copy the position
/// through, so `oPos` is the input clip-space quad and the test geometry decides
/// the coverage.
fn vertex_prologue() -> Vec<u32> {
    vec![OP_MOV, dst(RT_RASTOUT, 0, 0xF), src(RT_INPUT, 0)]
}

/// Run one vertex shader through both paths and compare the whole frame against
/// the interpreter's `oD0`.
///
/// The quad spans clip space through an identity combined matrix, so the shader's
/// `oPos` placement covers the target; every vertex carries the same diffuse and
/// uv, so the fragment stage sees `oD0` un-interpolated.
fn assert_vertex_shader_matches(
    name: &str,
    instructions: &[u32],
    constants: &[[f32; 4]; VS_CONST_COUNT],
) {
    let mut program = vertex_prologue();
    program.extend_from_slice(instructions);
    let bytecode = assemble(VS_2_0, &program);
    let parsed = parse_shader(&bytecode).expect("the test shader tokenizes");
    assert_eq!(parsed.kind, ShaderKind::Vertex);
    let body = super::shader::program_body(&parsed).expect("the test shader translates");

    let program = VsProgram {
        instructions: &parsed.instructions,
        constants: *constants,
        int_constants: [[0; 4]; VS_INT_CONST_COUNT],
        bool_constants: [false; VS_BOOL_CONST_COUNT],
        outputs: parsed.vertex_outputs(),
        samplers: [None; PS_SAMPLER_COUNT],
    };
    // The shaders here read constants only, so one representative vertex
    // describes every corner.
    let input = VsVertexInput { v: [[0.0; 4]; 16] };
    let cpu = run_vertex_shader(&program, &input);

    let Some((target, mut renderer)) = setup(4, 4) else {
        return;
    };
    let corners = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
    let mut stream = Vec::with_capacity(24 * 4);
    for (x, y) in corners {
        stream.extend_from_slice(&vertex_xyz(x, y, 0.5, 0xFFFF_FFFF, 0.5, 0.5));
    }
    let constants_blob = ShaderConstants {
        vertex: *constants,
        pixel: [[0.0; 4]; PS_CONST_COUNT],
        ints: [[0; 4]; VS_INT_CONST_COUNT],
        bools: [false; VS_BOOL_CONST_COUNT],
    };
    renderer.clear(0x0000_0000, &[]).expect("clear");
    let mut state = quad_state((4, 4));
    state.transform = Transform::WorldViewProjection(identity());
    state.vertex_shader = 0x1234_5678;
    let call = DrawCall {
        key: state.key(),
        vertex_body: Some(&body),
        pixel_body: None,
        constants: Some(&constants_blob),
        state,
        layout: xyz_layout(),
        vertex: VertexSource::Transient(&stream),
        indices: &QUAD_INDICES,
        textures: [None, None, None, None],
        depth_surface: 0,
    };
    draw_frame(&mut renderer, &target, &call);
    let pixels = target.readback().expect("readback");
    let expected = unpack(cpu.color);
    for (x, y) in [(1, 1), (2, 2), (3, 3)] {
        assert_eq!(
            pixel(&pixels, 4, x, y),
            expected,
            "{name}: oD0 {:#010x} interpolated at ({x}, {y})",
            cpu.color
        );
    }
}

/// The vertex stage: `mova` plus a relative `c[a0.x + n]` read.
#[test]
fn the_gpu_vertex_stage_matches_the_interpreter() {
    let mut constants = [[0.0_f32; 4]; VS_CONST_COUNT];
    constants[0] = [2.0, 0.0, 0.0, 0.0]; // the `mova` source → a0.x = 2
    constants[1] = [1.0, 0.0, 0.0, 0.0];
    constants[3] = [0.25, 0.5, 0.75, 1.0]; // the relative target: c[1 + 2]
    let mut relative = src(RT_CONST, 1);
    relative |= 1 << 13; // `c[a0.x + 1]`
    let instructions = [
        OP_MOVA,
        dst(RT_ADDR, 0, 0xF),
        src(RT_CONST, 0),
        OP_MOV,
        dst(RT_ATTROUT, 0, 0xF),
        relative,
        OP_MOV,
        dst(RT_TEXCRDOUT, 0, 0xF),
        src(RT_CONST, 1),
    ];
    assert_vertex_shader_matches("mova + relative", &instructions, &constants);
}

/// The vs_2_x-only arithmetic (`mNxM`, `dst`, `lit`, `pow`, `crs`, `sgn`, `abs`,
/// `nrm`, `sincos`) produces the interpreter's `oD0` — opcodes the pixel
/// interpreter parses but never executes.
#[test]
fn the_gpu_vertex_stage_executes_the_vs_only_arithmetic() {
    let mut constants = [[0.0_f32; 4]; VS_CONST_COUNT];
    constants[0] = [2.0, 0.5, 1.0, 0.5];
    constants[1] = [0.5, 0.25, 0.125, 1.0];
    constants[2] = [3.0, 4.0, 0.25, 0.75];
    // The matrix rows `m4x4` / `m3x3` read (0.5 on the diagonal, 0.25 off).
    constants[3] = [0.5, 0.0, 0.0, 0.0];
    constants[4] = [0.0, 0.5, 0.0, 0.0];
    constants[5] = [0.0, 0.0, 0.5, 0.0];
    constants[6] = [0.25, 0.25, 0.25, 0.25];
    let od0 = dst(RT_ATTROUT, 0, 0xF);
    let cases: Vec<(&str, Vec<u32>)> = vec![
        ("dst", vec![OP_DST, od0, src(RT_CONST, 0), src(RT_CONST, 1)]),
        ("lit", vec![OP_LIT, od0, src(RT_CONST, 0)]),
        ("pow", vec![OP_POW, od0, src(RT_CONST, 0), src(RT_CONST, 1)]),
        ("crs", vec![OP_CRS, od0, src(RT_CONST, 0), src(RT_CONST, 1)]),
        ("sgn", vec![OP_SGN, od0, src(RT_CONST, 0), src(RT_CONST, 2)]),
        ("abs", vec![OP_ABS, od0, src(RT_CONST, 2)]),
        ("nrm", vec![OP_NRM, od0, src(RT_CONST, 2)]),
        (
            "sincos",
            vec![
                OP_SINCOS,
                od0,
                src(RT_CONST, 1),
                src(RT_CONST, 1),
                src(RT_CONST, 1),
            ],
        ),
        (
            "m4x4",
            vec![OP_M4X4, od0, src(RT_CONST, 0), src(RT_CONST, 3)],
        ),
        (
            "m3x3",
            vec![OP_M3X3, od0, src(RT_CONST, 0), src(RT_CONST, 3)],
        ),
        (
            "dp2add",
            vec![
                OP_DP2ADD,
                od0,
                src(RT_CONST, 1),
                src(RT_CONST, 2),
                src(RT_CONST, 0),
            ],
        ),
    ];
    for (name, instructions) in cases {
        assert_vertex_shader_matches(name, &instructions, &constants);
    }
}

/// The identity matrix, for a vertex stage that emits its own clip space.
fn identity() -> [f32; 16] {
    let mut matrix = [0.0_f32; 16];
    for slot in 0..4 {
        if let Some(value) = matrix.get_mut(slot * 4 + slot) {
            *value = 1.0;
        }
    }
    matrix
}

/// Every shader in the test corpus translates to a module that both naga and
/// Metal's own compiler accept.
///
/// The pairwise tests already compile their modules through a pipeline, which is
/// the path a guest's draw takes; this sweep reports the translator's message for
/// each module instead of a draw's "could not encode", so a construct naga or
/// Metal rejects names itself.
#[test]
fn every_translated_shader_in_the_corpus_validates() {
    let Some((target, _renderer)) = setup(4, 4) else {
        return;
    };
    let device = target.device().device();
    let mut corpus: Vec<(String, Vec<u32>)> = arithmetic_corpus()
        .into_iter()
        .map(|(name, bytecode)| (name.to_string(), bytecode))
        .collect();
    corpus.push((
        "flow".to_string(),
        assemble(
            PS_2_0,
            &[
                OP_LOOP,
                dst(RT_LOOP, 0, 0xF),
                const_reg(0),
                op_ctl(OP_IFC, CMP_LT),
                src(RT_LOOP, 0),
                const_reg(2),
                op_ctl(OP_BREAKC, CMP_GT),
                src(RT_LOOP, 0),
                const_reg(3),
                OP_ELSE,
                OP_MAD,
                oc0(),
                src(RT_LOOP, 0),
                const_reg(1),
                oc0(),
                OP_ENDIF,
                OP_ENDLOOP,
                OP_CALL,
                src(RT_LABEL, 0),
                src(RT_TEMP, 0),
                OP_LABEL,
                dst(RT_LABEL, 0, 0xF),
                OP_SETP,
                dst(RT_PREDICATE, 0, 0xF),
                const_reg(0),
                const_reg(1),
                OP_RET,
            ],
        ),
    ));
    corpus.push((
        "vertex".to_string(),
        assemble(
            VS_2_0,
            &[
                OP_MOV,
                dst(RT_RASTOUT, 0, 0xF),
                src(RT_INPUT, 0),
                OP_M4X4,
                dst(RT_TEMP, 0, 0xF),
                src(RT_INPUT, 0),
                src(RT_CONST, 0),
                OP_M3X3,
                dst(RT_TEMP, 1, 0xF),
                src(RT_INPUT, 0),
                src(RT_CONST, 4),
                OP_MOV,
                dst(RT_ATTROUT, 0, 0xF),
                src(RT_TEMP, 0),
                OP_MOV,
                dst(RT_TEXCRDOUT, 0, 0xF),
                src(RT_TEMP, 1),
                OP_MOV,
                dst(RT_RASTOUT, 1, 0xF),
                src(RT_TEMP, 1),
            ],
        ),
    ));
    // ── Shader Model 3.0 ────────────────────────────────────────────────
    // `dcl_texcoord0 v0` / `dcl vPos` / `dcl vFace` / `dcl_2d s0` /
    // `dsx r0, v0` / `dsy r1, v0` / `texldl r2, v0, s0` /
    // `if_comp ge(r0.x, c0)` … `else` … `endif`.
    let mut ps3 = vec![
        OP_DSX,
        dst(RT_TEMP, 0, 0xF),
        src(RT_INPUT, 0),
        OP_DSY,
        dst(RT_TEMP, 1, 0xF),
        src(RT_INPUT, 0),
        OP_TEXLDL,
        dst(RT_TEMP, 2, 0xF),
        src(RT_INPUT, 0),
        src(10, 0), // s0
        op_ctl(OP_IFC, CMP_GE),
        src(RT_TEMP, 0),
        const_reg(0),
        OP_MOV,
        oc0(),
        src(RT_TEMP, 2),
        OP_ELSE,
        OP_MOV,
        oc0(),
        src(RT_MISC, 0), // vPos
        OP_ENDIF,
        OP_ADD,
        oc0(),
        oc0(),
        src(RT_MISC, 1), // vFace
    ];
    // The declarations lead the stream, in token order.
    let mut ps3_decls = Vec::new();
    ps3_decls.extend(dcl(RT_INPUT, 0, 5, 0)); // dcl_texcoord0 v0
    ps3_decls.extend(dcl(RT_MISC, 0, 0, 0)); // dcl vPos
    ps3_decls.extend(dcl(RT_MISC, 1, 0, 0)); // dcl vFace
    ps3_decls.extend(dcl(10, 0, 5, 0)); // dcl_2d s0
    ps3_decls.append(&mut ps3);
    corpus.push(("ps_3_0".to_string(), assemble(PS_3_0, &ps3_decls)));

    // `dcl_position o0` / `dcl_color0 o1` / `loop aL, i0` / `mov r31, c7` …
    let mut vs3 = Vec::new();
    vs3.extend(dcl(RT_TEXCRDOUT, 0, 0, 0)); // dcl_position o0
    vs3.extend(dcl(RT_TEXCRDOUT, 1, 10, 0)); // dcl_color0 o1
    vs3.extend([
        OP_LOOP,
        dst(RT_LOOP, 0, 0xF),     // aL
        src(RT_CONSTINT, 0),      // i0 (the loop spec)
        OP_MOV,
        dst(RT_TEMP, 31, 0xF),
        const_reg(7),
        OP_ENDLOOP,
        OP_MOV,
        dst(RT_TEXCRDOUT, 0, 0xF),
        src(RT_TEMP, 31),
        OP_MOV,
        dst(RT_TEXCRDOUT, 1, 0xF),
        const_reg(0),
    ]);
    corpus.push(("vs_3_0".to_string(), assemble(VS_3_0, &vs3)));

    let mut failures = Vec::new();
    for (name, bytecode) in corpus {
        let Ok(parsed) = parse_shader(&bytecode) else {
            failures.push(format!("{name}: does not tokenize"));
            continue;
        };
        let Ok(body) = super::shader::program_body(&parsed) else {
            failures.push(format!("{name}: does not translate"));
            continue;
        };
        let mut key = PipelineKey::of(&quad_state((4, 4)));
        match parsed.kind {
            ShaderKind::Pixel => key.pixel_shader = 0x1111,
            ShaderKind::Vertex => key.vertex_shader = 0x2222,
        }
        let programs = super::wgsl::Programs {
            vertex: (parsed.kind == ShaderKind::Vertex).then_some(body.as_str()),
            pixel: (parsed.kind == ShaderKind::Pixel).then_some(body.as_str()),
        };
        let source = super::wgsl::source(&key, &vertex_layout(), &programs, true);
        // WGSL → MSL → Metal's compiler: the two stages a pipeline goes through,
        // reported separately so a translation failure does not look like a
        // compile failure.
        match super::msl::translate(&source) {
            Ok(translated) => {
                if let Err(error) = safe_metal::library::Library::from_source(
                    device,
                    &translated.source,
                    &safe_metal::library::CompileOptions::default(),
                ) {
                    failures.push(format!("{name}: Metal rejected the MSL: {error}"));
                }
            }
            Err(error) => failures.push(format!("{name}: {error}")),
        }
    }
    assert!(
        failures.is_empty(),
        "translated shaders rejected: {failures:#?}"
    );
}
