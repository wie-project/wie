//! The D3D9 device state one GPU draw consumes, and the pipeline key derived
//! from it.
//!
//! Everything here is a plain value: no Metal type appears in this module, so the
//! state mapping is testable without a GPU, and [`PipelineKey`] can be a hash key
//! for the pipeline cache without dragging a device into the comparison.
//!
//! # What is a key and what is a uniform
//!
//! The CPU renderer's fragment stage is a chain of *branches* (blend on/off,
//! depth compare, alpha test, fog mode, color op), and each branch is a
//! different shader. Those branches — and the vertex layout, which decides which
//! attributes exist — are the key, so a pipeline is compiled once per state
//! combination and reused. Continuous values (matrices, viewport, depth range,
//! alpha reference, fog color/start/end/density) ride a uniform buffer and cost
//! nothing.
//!
//! # Lenient decoding mirrors the CPU renderer
//!
//! The software rasterizer falls back on unknown state values instead of
//! rejecting them: an unknown `D3DCMP_*` always passes, an unknown `D3DBLEND_*`
//! is `ONE`, an unknown color/alpha op is `SELECTARG1`, an unknown address mode
//! clamps. [`DrawState::normalized`] reproduces those fallbacks here, so the GPU
//! path never renders a value the CPU renderer would have treated differently.
//! `SetRenderState` rejects out-of-range values before they reach either path, so
//! this is defence, not a live code path.

use crate::d3d9_render::{
    D3DBLEND_DESTALPHA, D3DBLEND_DESTCOLOR, D3DBLEND_INVDESTALPHA, D3DBLEND_INVDESTCOLOR,
    D3DBLEND_INVSRCALPHA, D3DBLEND_INVSRCCOLOR, D3DBLEND_ONE, D3DBLEND_SRCALPHA, D3DBLEND_SRCCOLOR,
    D3DBLEND_ZERO, D3DBLENDOP_ADD, D3DBLENDOP_REVSUBTRACT, D3DBLENDOP_SUBTRACT, D3DCMP_ALWAYS,
    D3DCMP_EQUAL, D3DCMP_GREATER, D3DCMP_GREATEREQUAL, D3DCMP_LESS, D3DCMP_LESSEQUAL, D3DCMP_NEVER,
    D3DCMP_NOTEQUAL, D3DFOG_NONE, D3DTA_CURRENT, D3DTA_DIFFUSE, D3DTA_TEXTURE, D3DTADDRESS_CLAMP,
    D3DTADDRESS_WRAP, D3DTEXF_LINEAR, D3DTEXF_POINT, D3DTOP_DISABLE, D3DTOP_MODULATE,
    D3DTOP_SELECTARG1, D3DTOP_SELECTARG2, RenderState, TextureStageState,
};
use crate::d3d9_shader::{PS_CONST_COUNT, VS_BOOL_CONST_COUNT, VS_CONST_COUNT, VS_INT_CONST_COUNT};
use crate::gdi32::IRect;

/// A stage argument the CPU renderer resolves to transparent black (`_ => 0` in
/// `sample::stage_arg`).
///
/// It needs its own value because every small integer in the `D3DTA_*` space is
/// already a real argument (0 is `D3DTA_DIFFUSE`), so "unknown" cannot be
/// signalled by leaving the value alone.
pub(crate) const ARG_BLACK: u32 = u32::MAX;

/// How a draw's vertex positions become clip space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Transform {
    /// `D3DFVF_XYZ`: the fixed-function world × view × projection transform
    /// (row-vector convention, exactly the CPU renderer's combined matrix).
    WorldViewProjection([f32; 16]),
    /// `D3DFVF_XYZRHW`: the positions are already screen-space pixels.
    PreTransformed,
}

/// The `D3DVIEWPORT9` a draw maps into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ViewportState {
    /// Viewport left edge in target texels.
    pub x: u32,
    /// Viewport top edge in target texels.
    pub y: u32,
    /// Viewport width in texels.
    pub width: u32,
    /// Viewport height in texels.
    pub height: u32,
    /// Near depth (`MinZ`).
    pub min_z: f32,
    /// Far depth (`MaxZ`).
    pub max_z: f32,
}

/// One resolved `D3DBLEND_*` / `D3DBLENDOP_*` triple applied to the color
/// channels (`D3DRS_SRCBLEND`, `D3DRS_DESTBLEND`, `D3DRS_BLENDOP`).
///
/// The factors stay in their `D3DBLEND_*` encoding so the key matches the guest's
/// state byte for byte; `render.rs` maps them to `safe_metal`'s `BlendFactor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BlendState {
    /// `D3DRS_SRCBLEND`.
    pub src: u32,
    /// `D3DRS_DESTBLEND`.
    pub dst: u32,
    /// `D3DRS_BLENDOP`.
    pub op: u32,
}

/// The depth state a draw runs with (`D3DRS_ZENABLE`, `ZWRITEENABLE`, `ZFUNC`).
///
/// `D3DZB_FALSE` disables both test and write; `D3DZB_USEW` writes without
/// testing — the CPU renderer's `depth_testing` / `depth_writing` split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DepthState {
    /// The depth test runs (`ZENABLE` is TRUE, i.e. neither FALSE nor USEW).
    pub test: bool,
    /// Fragments write depth (`ZENABLE` enabled *and* `ZWRITEENABLE`).
    pub write: bool,
    /// `D3DRS_ZFUNC`.
    pub func: u32,
}

impl DepthState {
    /// A draw with no depth surface bound: no test, no write.
    #[must_use]
    pub(crate) fn disabled() -> Self {
        Self {
            test: false,
            write: false,
            func: D3DCMP_ALWAYS,
        }
    }
}

/// The alpha test (`D3DRS_ALPHATESTENABLE`, `ALPHAFUNC`, `ALPHAREF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AlphaTest {
    /// `D3DRS_ALPHAFUNC`.
    pub func: u32,
    /// `D3DRS_ALPHAREF`.
    pub reference: u8,
}

/// The fog stage (`D3DRS_FOGENABLE` + the two mode states).
///
/// Pixel fog (`D3DRS_FOGTABLEMODE` non-`NONE`) takes precedence and derives its
/// factor from the interpolated depth; otherwise vertex fog interpolates a
/// per-vertex factor from `D3DRS_FOGVERTEXMODE`. Both modes `NONE` with fog
/// enabled means a factor of 0 everywhere — the CPU renderer's behaviour, which
/// tints the whole primitive with `D3DRS_FOGCOLOR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Fog {
    /// `D3DRS_FOGENABLE` is FALSE: no fog stage.
    Off,
    /// Pixel fog with a `D3DFOG_*` mode.
    Pixel(u32),
    /// Vertex fog with a `D3DFOG_*` mode.
    Vertex(u32),
}

/// The continuous fog values (`D3DRS_FOGCOLOR/START/END/DENSITY`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FogParams {
    /// `D3DRS_FOGCOLOR` (a `D3DCOLOR`; the shader masks it to 0RGB).
    pub color: u32,
    /// `D3DRS_FOGSTART`.
    pub start: f32,
    /// `D3DRS_FOGEND`.
    pub end: f32,
    /// `D3DRS_FOGDENSITY`.
    pub density: f32,
}

/// One texture stage's `D3DTSS_*` color and alpha op (stage 0 only — the CPU
/// renderer models a single stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct StageOps {
    /// `D3DTSS_COLOROP`.
    pub color_op: u32,
    /// `D3DTSS_COLORARG1`.
    pub color_arg1: u32,
    /// `D3DTSS_COLORARG2`.
    pub color_arg2: u32,
    /// `D3DTSS_ALPHAOP`.
    pub alpha_op: u32,
    /// `D3DTSS_ALPHAARG1`.
    pub alpha_arg1: u32,
    /// `D3DTSS_ALPHAARG2`.
    pub alpha_arg2: u32,
}

impl StageOps {
    /// The stage's ops from its `SetTextureStageState`/`SetSamplerState` record,
    /// with every op the CPU renderer does not implement folded onto the value it
    /// falls back to (`SELECTARG1`).
    #[must_use]
    pub(crate) fn from_stage(stage: &TextureStageState) -> Self {
        Self {
            color_op: normalize_op(stage.color_op),
            color_arg1: normalize_arg(stage.color_arg1),
            color_arg2: normalize_arg(stage.color_arg2),
            alpha_op: normalize_op(stage.alpha_op),
            alpha_arg1: normalize_arg(stage.alpha_arg1),
            alpha_arg2: normalize_arg(stage.alpha_arg2),
        }
    }
}

/// The `D3DTSS_*`/`D3DSAMP_*` sampling state of one stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SamplerState {
    /// `D3DTADDRESS_U` (`D3DTADDRESS_WRAP`, or clamp for every other mode).
    pub address_u: u32,
    /// `D3DTADDRESS_V`.
    pub address_v: u32,
    /// `D3DSAMP_MAGFILTER`.
    pub mag_filter: u32,
    /// `D3DSAMP_MINFILTER`.
    pub min_filter: u32,
    /// `D3DSAMP_MIPFILTER`.
    pub mip_filter: u32,
}

impl SamplerState {
    /// The sampling state a sampler slot with no texture is bound with.
    ///
    /// A draw binds the transparent-black placeholder to every unused slot, so
    /// the state cannot change the output; it is part of the bind-group key, so
    /// it has to be one fixed value rather than whatever the stage happened to
    /// hold.
    #[must_use]
    pub(crate) fn placeholder() -> Self {
        Self {
            address_u: D3DTADDRESS_CLAMP,
            address_v: D3DTADDRESS_CLAMP,
            mag_filter: D3DTEXF_POINT,
            min_filter: D3DTEXF_POINT,
            mip_filter: D3DTEXF_POINT,
        }
    }

    /// The stage's sampling state with the CPU renderer's lenient fallbacks
    /// applied (`D3DTEXF_POINT` unless the requested filter is linear).
    #[must_use]
    pub(crate) fn from_stage(stage: &TextureStageState) -> Self {
        Self {
            address_u: stage.address_u,
            address_v: stage.address_v,
            mag_filter: normalize_filter(stage.mag_filter),
            min_filter: normalize_filter(stage.min_filter),
            mip_filter: normalize_filter(stage.mip_filter),
        }
    }
}

/// A draw as the GPU path needs it: every branch, no continuous value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PipelineKey {
    /// The vertex transform path (`XYZRHW` also switches the viewport to the
    /// whole target). A bound vertex shader replaces the transform, so this is
    /// `false` then whatever the FVF says.
    pub pre_transformed: bool,
    /// The bound vertex shader's bytecode hash, or 0 for the fixed-function
    /// path. The hash *is* the shader's identity for the pipeline cache: two
    /// draws with byte-identical bytecode (a re-created object) share a
    /// pipeline, and two different shaders never do.
    pub vertex_shader: u64,
    /// The bound pixel shader's bytecode hash, or 0 for the fixed-function
    /// colour/alpha combiner.
    pub pixel_shader: u64,
    /// The stream carries `D3DFVF_DIFFUSE`.
    pub has_diffuse: bool,
    /// The stream carries at least one `D3DFVF_TEX*` coordinate set.
    pub has_uv: bool,
    /// The stage-0 color/alpha ops (`None` = the untextured FFP path).
    pub stage: Option<StageOps>,
    /// The blend state (`None` = `D3DRS_ALPHABLENDENABLE` FALSE).
    pub blend: Option<BlendState>,
    /// The depth test/write pair.
    pub depth_test: bool,
    /// Whether fragments write depth.
    pub depth_write: bool,
    /// `D3DRS_ZFUNC`.
    pub depth_func: u32,
    /// The alpha test (`None` = disabled), folded to its compare function.
    pub alpha_func: Option<u32>,
    /// The fog stage.
    pub fog: Fog,
}

impl PipelineKey {
    /// The cache key for one draw.
    #[must_use]
    pub(crate) fn of(state: &DrawState) -> Self {
        Self {
            // A vertex shader emits clip space itself, so the pre-transformed
            // (screen-pixel) path does not apply — the CPU renderer ignores
            // `XYZRHW` in `transform_vertex` exactly the same way.
            pre_transformed: matches!(state.transform, Transform::PreTransformed)
                && state.vertex_shader == 0,
            vertex_shader: state.vertex_shader,
            pixel_shader: state.pixel_shader,
            has_diffuse: state.has_diffuse,
            has_uv: state.has_uv,
            stage: state.stage,
            blend: state.blend,
            depth_test: state.depth.test,
            depth_write: state.depth.write,
            depth_func: state.depth.func,
            alpha_func: state.alpha_test.map(|test| test.func),
            fog: state.fog,
        }
    }
}

/// Everything one GPU draw reads from the device (everything continuous plus the
/// key's own fields), resolved once per draw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DrawState {
    /// The vertex transform.
    pub transform: Transform,
    /// The render target's size in texels.
    pub target: (u32, u32),
    /// The viewport (`D3DVIEWPORT9`).
    pub viewport: ViewportState,
    /// The `SetScissorRect` rect, `Some` only when `D3DRS_SCISSORTESTENABLE` is
    /// TRUE (the CPU renderer's own gate).
    pub scissor: Option<IRect>,
    /// The bound vertex shader's bytecode hash (0 = the fixed-function
    /// transform).
    pub vertex_shader: u64,
    /// The bound pixel shader's bytecode hash (0 = the fixed-function combiner).
    pub pixel_shader: u64,
    /// The stream carries `D3DFVF_DIFFUSE` (otherwise the diffuse is opaque
    /// white, like the CPU decoder's `D3DCOLOR_OPAQUE_WHITE`).
    pub has_diffuse: bool,
    /// The stream carries texture coordinates.
    pub has_uv: bool,
    /// The stage-0 ops, when a texture is bound and its color op is not
    /// `D3DTOP_DISABLE`.
    pub stage: Option<StageOps>,
    /// The blend state (`None` = blending disabled).
    pub blend: Option<BlendState>,
    /// The depth state.
    pub depth: DepthState,
    /// The alpha test (`None` = disabled).
    pub alpha_test: Option<AlphaTest>,
    /// The fog stage and its continuous parameters.
    pub fog: Fog,
    /// The fog color/start/end/density.
    pub fog_params: FogParams,
}

impl DrawState {
    /// Build the state of a draw from the device's typed render state.
    ///
    /// `stage` is the bound stage-0 texture stage state (the caller has already
    /// checked that a texture is bound), and `has_depth_surface` mirrors the CPU
    /// renderer's "no depth surface bound → the fragment stage is depth-less".
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        transform: Transform,
        target: (u32, u32),
        viewport: ViewportState,
        render_state: &RenderState,
        scissor: Option<IRect>,
        stage: Option<&TextureStageState>,
        has_diffuse: bool,
        has_uv: bool,
        has_depth_surface: bool,
    ) -> Self {
        let blend = if render_state.alpha_blend_enable {
            Some(BlendState {
                src: normalize_blend_factor(render_state.src_blend.as_u32()),
                dst: normalize_blend_factor(render_state.dest_blend.as_u32()),
                op: normalize_blend_op(render_state.blend_op.as_u32()),
            })
        } else {
            None
        };
        let depth = if has_depth_surface {
            let enable = render_state.z_enable.as_u32();
            DepthState {
                // D3DZB_USEW writes without testing.
                test: enable != 0 && enable != 2,
                write: enable != 0 && render_state.z_write_enable,
                func: normalize_compare(render_state.z_func.as_u32()),
            }
        } else {
            DepthState::disabled()
        };
        let alpha_test = if render_state.alpha_test_enable {
            Some(AlphaTest {
                func: normalize_compare(render_state.alpha_func.as_u32()),
                reference: render_state.alpha_ref,
            })
        } else {
            None
        };
        let fog = if !render_state.fog_enable {
            Fog::Off
        } else if render_state.fog_table_mode != D3DFOG_NONE {
            Fog::Pixel(render_state.fog_table_mode)
        } else {
            Fog::Vertex(render_state.fog_vertex_mode)
        };
        let stage = stage
            .map(StageOps::from_stage)
            // The CPU renderer treats a disabled stage as untextured.
            .filter(|ops| ops.color_op != D3DTOP_DISABLE);
        Self {
            transform,
            target,
            viewport,
            // The draw-resolution step records a bound shader's hash here.
            vertex_shader: 0,
            pixel_shader: 0,
            scissor: if render_state.scissor_test_enable {
                scissor
            } else {
                None
            },
            has_diffuse,
            has_uv,
            stage,
            blend,
            depth,
            alpha_test,
            fog,
            fog_params: FogParams {
                color: render_state.fog_color,
                start: render_state.fog_start,
                end: render_state.fog_end,
                density: render_state.fog_density,
            },
        }
    }

    /// The shader pipeline this draw needs.
    #[must_use]
    pub(crate) fn key(&self) -> PipelineKey {
        PipelineKey::of(self)
    }
}

/// The constant registers a programmable draw uploads: the device's
/// `Set*ShaderConstant*` banks plus the `def`/`defb`/`defi` values seeded when the
/// shader object was created.
///
/// These are continuous values, so they ride the uniform buffer rather than the
/// pipeline key. A fixed-function draw carries `None` and never pays the copy.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShaderConstants {
    /// `c0..c255` for the vertex stage.
    pub vertex: [[f32; 4]; VS_CONST_COUNT],
    /// `c0..c31` for the pixel stage.
    pub pixel: [[f32; 4]; PS_CONST_COUNT],
    /// `i0..i3` — the `loop`/`rep` specs and integer constants.
    pub ints: [[i32; 4]; VS_INT_CONST_COUNT],
    /// `b0..b15` — the boolean constants.
    pub bools: [bool; VS_BOOL_CONST_COUNT],
}

/// `D3DTOP_*` folded onto the two the color/alpha combiner implements plus the
/// CPU fallback (`SELECTARG1`).
#[must_use]
fn normalize_op(op: u32) -> u32 {
    match op {
        D3DTOP_DISABLE | D3DTOP_SELECTARG1 | D3DTOP_SELECTARG2 | D3DTOP_MODULATE => op,
        _ => D3DTOP_SELECTARG1,
    }
}

/// `D3DTA_*` folded onto the three arguments the CPU renderer resolves; every
/// other value is the transparent black its `_ => 0` arm returns.
#[must_use]
fn normalize_arg(arg: u32) -> u32 {
    match arg {
        D3DTA_TEXTURE | D3DTA_DIFFUSE | D3DTA_CURRENT => arg,
        _ => ARG_BLACK,
    }
}

/// `D3DBLEND_*` folded onto the factors the blend stage implements.
///
/// The CPU renderer's fallback is 255 (`ONE`) for every factor it does not
/// model, and `DESTALPHA`/`INVDESTALPHA` resolve to 0/255 because the 0RGB
/// backbuffer has no alpha channel — `render.rs` turns those two into
/// `ZERO`/`ONE` for the same reason.
#[must_use]
pub(crate) fn normalize_blend_factor(factor: u32) -> u32 {
    match factor {
        D3DBLEND_ZERO
        | D3DBLEND_ONE
        | D3DBLEND_SRCCOLOR
        | D3DBLEND_INVSRCCOLOR
        | D3DBLEND_SRCALPHA
        | D3DBLEND_INVSRCALPHA
        | D3DBLEND_DESTALPHA
        | D3DBLEND_INVDESTALPHA
        | D3DBLEND_DESTCOLOR
        | D3DBLEND_INVDESTCOLOR => factor,
        _ => D3DBLEND_ONE,
    }
}

/// `D3DBLENDOP_*` folded onto the three ops the blend stage implements.
#[must_use]
fn normalize_blend_op(op: u32) -> u32 {
    match op {
        D3DBLENDOP_ADD | D3DBLENDOP_SUBTRACT | D3DBLENDOP_REVSUBTRACT => op,
        _ => D3DBLENDOP_ADD,
    }
}

/// `D3DCMP_*` folded onto the eight compare functions (unknown → `ALWAYS`).
#[must_use]
fn normalize_compare(func: u32) -> u32 {
    match func {
        D3DCMP_NEVER | D3DCMP_LESS | D3DCMP_EQUAL | D3DCMP_LESSEQUAL | D3DCMP_GREATER
        | D3DCMP_NOTEQUAL | D3DCMP_GREATEREQUAL | D3DCMP_ALWAYS => func,
        _ => D3DCMP_ALWAYS,
    }
}

/// `D3DTEXF_*` folded onto point/linear (the CPU renderer's two filters).
#[must_use]
fn normalize_filter(filter: u32) -> u32 {
    if filter == D3DTEXF_LINEAR {
        D3DTEXF_LINEAR
    } else {
        crate::d3d9_render::D3DTEXF_POINT
    }
}

/// Whether `address` is `D3DTADDRESS_WRAP`; every other mode clamps, matching
/// the CPU sampler's `address_index`.
#[must_use]
pub(crate) fn address_wraps(address: u32) -> bool {
    address == D3DTADDRESS_WRAP
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::d3d9_render::{D3DFOG_EXP, D3DFOG_LINEAR, D3DZB_FALSE, D3DZB_TRUE, D3DZB_USEW};

    fn stage() -> TextureStageState {
        TextureStageState::default()
    }

    fn render_state() -> RenderState {
        RenderState::default()
    }

    /// The untextured, unblended, depth-less draw: the FFP defaults, and the key
    /// a GDI-style quad quad gets.
    #[test]
    fn the_default_draw_is_the_plain_ffp_path() {
        let state = DrawState::new(
            Transform::PreTransformed,
            (320, 240),
            ViewportState {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
                min_z: 0.0,
                max_z: 1.0,
            },
            &render_state(),
            None,
            None,
            true,
            true,
            false,
        );
        assert_eq!(state.blend, None, "ALPHABLENDENABLE defaults to FALSE");
        assert_eq!(state.depth, DepthState::disabled());
        assert_eq!(state.alpha_test, None);
        assert_eq!(state.fog, Fog::Off);
        assert_eq!(state.stage, None, "no stage without a bound texture");
        let key = state.key();
        assert!(key.pre_transformed);
        assert!(key.has_diffuse && key.has_uv);
        assert_eq!(key.blend, None);
        assert!(!key.depth_test && !key.depth_write);
    }

    /// `D3DZB_USEW` writes depth without testing it, and `ZWRITEENABLE` gates the
    /// write half — the CPU renderer's `depth_testing`/`depth_writing` split.
    #[test]
    fn depth_state_follows_the_enable_and_write_flags() {
        let mut rs = render_state();
        rs.z_enable = crate::d3d9_render::D3dZBufferType::from_u32(D3DZB_USEW);
        rs.z_write_enable = true;
        let state = DrawState::new(
            Transform::WorldViewProjection([0.0; 16]),
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            None,
            None,
            false,
            false,
            true,
        );
        assert!(!state.depth.test, "USEW does not test");
        assert!(state.depth.write, "USEW writes depth");

        rs.z_enable = crate::d3d9_render::D3dZBufferType::from_u32(D3DZB_TRUE);
        rs.z_write_enable = false;
        let state = DrawState::new(
            Transform::WorldViewProjection([0.0; 16]),
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            None,
            None,
            false,
            false,
            true,
        );
        assert!(state.depth.test);
        assert!(!state.depth.write, "ZWRITEENABLE FALSE blocks the write");

        rs.z_enable = crate::d3d9_render::D3dZBufferType::from_u32(D3DZB_FALSE);
        let state = DrawState::new(
            Transform::WorldViewProjection([0.0; 16]),
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            None,
            None,
            false,
            false,
            true,
        );
        assert!(
            !state.depth.test && !state.depth.write,
            "FALSE disables both"
        );
    }

    /// Without a bound depth surface the fragment stage is depth-less whatever
    /// `D3DRS_ZENABLE` says — the CPU renderer's `frag.depth` is `None` then.
    #[test]
    fn a_draw_without_a_depth_surface_has_no_depth_state() {
        let mut rs = render_state();
        rs.z_enable = crate::d3d9_render::D3dZBufferType::from_u32(D3DZB_TRUE);
        let state = DrawState::new(
            Transform::WorldViewProjection([0.0; 16]),
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            None,
            None,
            false,
            false,
            false,
        );
        assert_eq!(state.depth, DepthState::disabled());
    }

    /// A `D3DTOP_DISABLE` stage renders untextured even though a texture is
    /// bound, and a stage without texture coordinates cannot sample.
    #[test]
    fn a_disabled_or_untc_stage_is_the_untextured_path() {
        let mut tss = stage();
        tss.color_op = D3DTOP_DISABLE;
        let state = DrawState::new(
            Transform::PreTransformed,
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &render_state(),
            None,
            Some(&tss),
            true,
            true,
            false,
        );
        assert_eq!(state.stage, None, "DISABLE is the untextured path");

        let tss = stage();
        let state = DrawState::new(
            Transform::PreTransformed,
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &render_state(),
            None,
            Some(&tss),
            true,
            false,
            false,
        );
        // A bound stage samples with `uv = (0, 0)` when the layout carries no
        // texture coordinates — the CPU sampler does exactly that.
        assert!(state.stage.is_some(), "a bound stage samples uv 0,0");
    }

    /// The scissor state only reaches the GPU when its enable bit is set.
    #[test]
    fn the_scissor_needs_its_enable_bit() {
        let rect = IRect {
            left: 1,
            top: 2,
            right: 3,
            bottom: 4,
        };
        let state = DrawState::new(
            Transform::PreTransformed,
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &render_state(),
            Some(rect),
            None,
            false,
            false,
            false,
        );
        assert_eq!(state.scissor, None, "SCISSORTESTENABLE defaults to FALSE");
        let mut rs = render_state();
        rs.scissor_test_enable = true;
        let state = DrawState::new(
            Transform::PreTransformed,
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            Some(rect),
            None,
            false,
            false,
            false,
        );
        assert_eq!(state.scissor, Some(rect));
    }

    /// Every blend factor the CPU blend stage implements survives normalization;
    /// the rest become `ONE` (the CPU's 255 fallback).
    #[test]
    fn blend_factors_keep_the_implemented_set() {
        for factor in 1..=10_u32 {
            assert_eq!(normalize_blend_factor(factor), factor);
        }
        assert_eq!(normalize_blend_factor(0), D3DBLEND_ONE);
        assert_eq!(normalize_blend_factor(99), D3DBLEND_ONE);
    }

    /// Unknown ops/args/filters are folded, never rejected: the CPU renderer
    /// falls back on them the same way.
    #[test]
    fn unknown_values_fold_onto_the_cpu_fallbacks() {
        assert_eq!(normalize_op(77), D3DTOP_SELECTARG1);
        assert_eq!(normalize_op(D3DTOP_MODULATE), D3DTOP_MODULATE);
        assert_eq!(normalize_arg(77), ARG_BLACK);
        assert_eq!(normalize_filter(9), crate::d3d9_render::D3DTEXF_POINT);
        assert_eq!(normalize_filter(D3DTEXF_LINEAR), D3DTEXF_LINEAR);
        assert_eq!(normalize_compare(77), D3DCMP_ALWAYS);
        assert_eq!(normalize_blend_op(9), D3DBLENDOP_ADD);
        assert!(address_wraps(D3DTADDRESS_WRAP));
        assert!(!address_wraps(3), "CLAMP and unknown modes clamp");
    }

    /// Fog state: enable gates it, table mode wins over vertex mode, and both
    /// `NONE` with fog on is the vertex-fog factor-0 case.
    #[test]
    fn fog_state_prefers_the_table_mode() {
        let mut rs = render_state();
        rs.fog_enable = true;
        rs.fog_table_mode = D3DFOG_LINEAR;
        rs.fog_vertex_mode = D3DFOG_EXP;
        let state = DrawState::new(
            Transform::PreTransformed,
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            None,
            None,
            false,
            false,
            false,
        );
        assert_eq!(state.fog, Fog::Pixel(D3DFOG_LINEAR));

        rs.fog_table_mode = D3DFOG_NONE;
        let state = DrawState::new(
            Transform::PreTransformed,
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            None,
            None,
            false,
            false,
            false,
        );
        assert_eq!(state.fog, Fog::Vertex(D3DFOG_EXP));

        rs.fog_vertex_mode = D3DFOG_NONE;
        let state = DrawState::new(
            Transform::PreTransformed,
            (8, 8),
            ViewportState {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                min_z: 0.0,
                max_z: 1.0,
            },
            &rs,
            None,
            None,
            false,
            false,
            false,
        );
        assert_eq!(state.fog, Fog::Vertex(D3DFOG_NONE), "factor 0 everywhere");
    }

    /// Two draws that differ only in a continuous value share one pipeline; two
    /// that differ in a branch do not.
    #[test]
    fn the_key_tracks_branches_only() {
        let base = DrawState::new(
            Transform::WorldViewProjection([0.0; 16]),
            (640, 480),
            ViewportState {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
                min_z: 0.0,
                max_z: 1.0,
            },
            &render_state(),
            None,
            None,
            true,
            true,
            false,
        );
        let mut moved = base;
        moved.viewport = ViewportState {
            x: 10,
            y: 20,
            width: 100,
            height: 50,
            min_z: 0.25,
            max_z: 0.75,
        };
        moved.fog_params.start = 3.0;
        moved.transform = Transform::WorldViewProjection([2.0; 16]);
        assert_eq!(base.key(), moved.key(), "continuous values are uniforms");

        let mut blended = base;
        blended.blend = Some(BlendState {
            src: D3DBLEND_SRCALPHA,
            dst: D3DBLEND_INVSRCALPHA,
            op: D3DBLENDOP_ADD,
        });
        assert_ne!(base.key(), blended.key());

        let mut pre = base;
        pre.transform = Transform::PreTransformed;
        assert_ne!(base.key(), pre.key());
    }
}
