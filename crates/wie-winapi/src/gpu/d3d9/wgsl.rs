//! The WGSL the fixed-function pipeline compiles from a [`PipelineKey`].
//!
//! # Why generate source instead of a fixed shader with dynamic branches
//!
//! The CPU renderer's fragment stage is a chain of branches (blend on/off,
//! depth, alpha test, fog, color/alpha ops) and its vertex stage has four
//! interchangeable layouts (XYZ/XYZRHW, optional diffuse, optional uv). A single
//! shader with every branch on a uniform costs a uniform read and a branch per
//! fragment and still needs the attribute set to be decided at pipeline creation.
//! Generating one shader per state combination keeps the hot path branch-free and
//! lets the pipeline key be the whole contract. The result is a small, readable
//! module per state — cheap to compile, and it caches for the life of the
//! process.
//!
//! # Matching the CPU renderer, not a GPU
//!
//! Three deliberate departures from what a modern GPU pipeline would do, each
//! there because the CPU renderer is the reference:
//!
//! - **Depth is remapped from `[-1,1]` NDC.** `clip_to_viewport` maps NDC z with
//!   `(z + 1) * 0.5` before scaling into `MinZ..MaxZ`, so the shader does the
//!   same remap and hands the pipeline a `[0,1]` depth. WebGPU's own depth range
//!   then only applies `MinZ..MaxZ`.
//! - **The diffuse color interpolates affinely.** `blend_colors` uses the raw
//!   barycentric weights, not `perspective()` — so the color varying is
//!   `@interpolate(linear)`. Texture coordinates and depth *are*
//!   perspective-correct on both paths.
//! - **Vertex fog interpolates affinely.** `rasterize_triangle` mixes the
//!   per-vertex fog factors with the raw weights, so that varying is
//!   `@interpolate(linear)` too.

use super::render::VertexLayout;
use super::state::{ARG_BLACK, Fog, PipelineKey};
use crate::d3d9_render::{
    D3DCMP_ALWAYS, D3DCMP_EQUAL, D3DCMP_GREATER, D3DCMP_GREATEREQUAL, D3DCMP_LESS,
    D3DCMP_LESSEQUAL, D3DCMP_NEVER, D3DCMP_NOTEQUAL, D3DFOG_EXP, D3DFOG_EXP2, D3DFOG_LINEAR,
    D3DTA_CURRENT, D3DTA_DIFFUSE, D3DTA_TEXTURE, D3DTOP_SELECTARG1, D3DTOP_SELECTARG2,
};

/// The `@group(0) @binding(0)` uniform block's fixed-function prefix, as WGSL
/// (see `render.rs` for the byte layout, which must stay in step with this
/// declaration).
///
/// A fixed-function draw's block ends here: no shader of its pipeline can read a
/// constant register, so the struct declares none, and the draw writes 128 bytes
/// rather than 4 KB. [`uniform_block`] adds the files for a pipeline with a
/// programmable stage.
const UNIFORM_PREFIX: &str = "\
struct Uniforms {
    wvp: mat4x4<f32>,
    target_size: vec2<f32>,
    depth_range: vec2<f32>,
    fog_color: vec4<f32>,
    fog_params: vec4<f32>,
    // The fixed-function prefix ends at 116 bytes; WGSL rounds the struct up to
    // 128 (its alignment is 16), which is where the constant files start.
    alpha_ref: f32,
";

/// The constant files: a programmable draw's `c`/`i`/`b` registers.
///
/// They are continuous values, so they ride the uniform block and cost a write,
/// never a pipeline. They follow the 128-byte prefix, which is where
/// `render::uniform_bytes` puts them.
const UNIFORM_CONSTANTS: &str = "    // vs_c0..255 / ps_c0..255 — the float constant registers.
    vs_c: array<vec4<f32>, 256>,
    ps_c: array<vec4<f32>, 256>,
    // i0..i15 — the integer constant registers (`loops` read them as their spec).
    vs_i: array<vec4<i32>, 16>,
    // b0..b15 — the boolean constant registers, four to a `vec4<u32>` because a
    // uniform array's element stride must be a multiple of 16 (`render.rs`
    // writes lane `b % 4` of quad `b / 4`).
    vs_b: array<vec4<u32>, 4>,
";

/// The bindings the block and the four stage slots live at.
const UNIFORM_BINDINGS: &str = "\
@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var t0: texture_2d<f32>;
@group(0) @binding(2) var t1: texture_2d<f32>;
@group(0) @binding(3) var t2: texture_2d<f32>;
@group(0) @binding(4) var t3: texture_2d<f32>;
@group(0) @binding(5) var s0: sampler;
@group(0) @binding(6) var s1: sampler;
@group(0) @binding(7) var s2: sampler;
@group(0) @binding(8) var s3: sampler;
";

/// The uniform block and its bindings, with the constant files only when
/// `programmable`.
///
/// The struct's size is the uniform buffer's size: `render::uniform_bytes` writes
/// exactly what this declares, and a shader that indexed a file it does not
/// declare would fail validation here rather than read past the binding.
#[must_use]
pub(crate) fn uniform_block(programmable: bool) -> String {
    let mut block = String::from(UNIFORM_PREFIX);
    if programmable {
        block.push_str(UNIFORM_CONSTANTS);
    }
    block.push_str("};\n\n");
    block.push_str(UNIFORM_BINDINGS);
    block
}

/// The translated bodies of the draw's bound programmable stages.
///
/// `None` for a stage means the fixed-function generator produces it; `Some` is
/// the text `shader::program` produced at `Create*Shader` time.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Programs<'a> {
    /// The bound vertex shader's body.
    pub vertex: Option<&'a str>,
    /// The bound pixel shader's body.
    pub pixel: Option<&'a str>,
}

/// The shader module source for `key`.
#[must_use]
pub(crate) fn source(
    key: &PipelineKey,
    layout: &VertexLayout,
    programs: &Programs<'_>,
    programmable: bool,
) -> String {
    let label = if programs.vertex.is_some() || programs.pixel.is_some() {
        "// wie D3D9 programmable pipeline (generated)"
    } else {
        "// wie D3D9 fixed-function pipeline (generated)"
    };
    let mut src = String::from(label);
    src.push('\n');
    src.push_str(&uniform_block(programmable));
    src.push('\n');
    push_io_structs(&mut src, key, layout);
    // The translated bodies call these; a module with two programmable stages
    // would otherwise define them twice.
    src.push_str(&super::shader::helpers());
    if let Some(function) = fog_function(key) {
        push_fog_function(&mut src, key, function);
    }
    match programs.vertex {
        Some(body) => {
            src.push_str(body);
            push_program_vertex(&mut src, key, layout);
        }
        None => push_vertex(&mut src, key),
    }
    match programs.pixel {
        Some(body) => {
            src.push_str(body);
            push_program_fragment(&mut src, key);
        }
        None => push_fragment(&mut src, key),
    }
    src
}

/// The name of the fog-factor function this key needs, if any.
///
/// Pixel fog derives the factor from the interpolated depth in the fragment
/// stage; vertex fog derives it from the same depth per vertex, so each becomes
/// one small function with the mode's formula baked in.
#[must_use]
fn fog_function(key: &PipelineKey) -> Option<&'static str> {
    match key.fog {
        Fog::Pixel(D3DFOG_LINEAR | D3DFOG_EXP | D3DFOG_EXP2) => Some("fog_factor"),
        Fog::Vertex(D3DFOG_LINEAR | D3DFOG_EXP | D3DFOG_EXP2) => Some("vertex_fog"),
        Fog::Off | Fog::Pixel(_) | Fog::Vertex(_) => None,
    }
}

/// The vertex-input and vertex-output structs, with only the attributes the
/// layout actually carries.
fn push_io_structs(src: &mut String, key: &PipelineKey, layout: &VertexLayout) {
    src.push_str("struct VsIn {\n");
    // The attribute *format* comes from the vertex buffer layout, which stays
    // `XYZRHW`-shaped even when a vertex shader replaces the transform.
    if layout.pre_transformed {
        src.push_str("    @location(0) position: vec4<f32>,\n");
    } else {
        src.push_str("    @location(0) position: vec3<f32>,\n");
    }
    if key.has_diffuse {
        src.push_str("    @location(1) color: vec4<f32>,\n");
    }
    if key.has_uv {
        src.push_str("    @location(2) uv: vec2<f32>,\n");
    }
    src.push_str("};\n\n");
    src.push_str(
        "struct VsOut {\n\
         \x20   @builtin(position) position: vec4<f32>,\n\
         \x20   @location(0) @interpolate(linear) color: vec4<f32>,\n\
         \x20   @location(1) uv: vec2<f32>,\n\
         \x20   @location(2) depth: f32,\n\
         \x20   @location(3) @interpolate(linear) fog: f32,\n\
         };\n\n",
    );
    // The fragment stage's input mirrors the varyings and adds the two builtins
    // a `ps_3_0` shader can declare: `dcl vPos` reads the pixel's device-space
    // position (`@builtin(position)`, whose `w` is `1/w`) and `dcl vFace` the
    // winding (`@builtin(front_facing)` → +1, back → -1).
    src.push_str(
        "struct FsIn {\n\
         \x20   @builtin(position) position: vec4<f32>,\n\
         \x20   @builtin(front_facing) front_face: bool,\n\
         \x20   @location(0) @interpolate(linear) color: vec4<f32>,\n\
         \x20   @location(1) uv: vec2<f32>,\n\
         \x20   @location(2) depth: f32,\n\
         \x20   @location(3) @interpolate(linear) fog: f32,\n\
         };\n\n",
    );
}

/// The fog-factor function for the key's mode, with the CPU renderer's
/// formulas (`fog_factor` in `d3d9_render/blend.rs`).
fn push_fog_function(src: &mut String, key: &PipelineKey, name: &str) {
    let mode = match key.fog {
        Fog::Pixel(mode) | Fog::Vertex(mode) => mode,
        Fog::Off => return,
    };
    src.push_str(&format!("fn {name}(z: f32) -> f32 {{\n"));
    match mode {
        D3DFOG_LINEAR => src.push_str(
            "    let span = u.fog_params.y - u.fog_params.x;\n\
             \x20   if (span == 0.0) { return 1.0; }\n\
             \x20   return clamp((u.fog_params.y - z) / span, 0.0, 1.0);\n",
        ),
        D3DFOG_EXP => src.push_str("    return clamp(exp(-z * u.fog_params.z), 0.0, 1.0);\n"),
        D3DFOG_EXP2 => src.push_str(
            "    let scaled = z * u.fog_params.z;\n\
             \x20   return clamp(exp(-(scaled * scaled)), 0.0, 1.0);\n",
        ),
        // `fog_function` only admits the three modes above.
        _ => src.push_str("    return 1.0;\n"),
    }
    src.push_str("}\n\n");
}

/// The vertex stage: clip-space position, the per-vertex depth the fog stage
/// reads, and the attribute varyings.
fn push_vertex(src: &mut String, key: &PipelineKey) {
    src.push_str("@vertex\nfn vs_main(v: VsIn) -> VsOut {\n    var out: VsOut;\n");
    if key.pre_transformed {
        // `XYZRHW` is already screen-space: pixel → NDC against the target, and
        // the depth maps straight into `MinZ..MaxZ` (the CPU's `transform_vertex`
        // pre-transformed arm). The renderer sets the whole-target viewport with a
        // `0..1` depth range for these draws, so the pipeline adds nothing.
        src.push_str(
            "    let depth = u.depth_range.x + clamp(v.position.z, 0.0, 1.0) * (u.depth_range.y - u.depth_range.x);\n\
             \x20   let ndc = vec2<f32>(v.position.x / u.target_size.x * 2.0 - 1.0, 1.0 - v.position.y / u.target_size.y * 2.0);\n\
             \x20   out.position = vec4<f32>(ndc.x, ndc.y, depth, 1.0);\n",
        );
    } else {
        src.push_str(
            "    let clip = u.wvp * vec4<f32>(v.position, 1.0);\n\
             \x20   let ndc01 = (clamp(clip.z / clip.w, -1.0, 1.0) + 1.0) * 0.5;\n\
             \x20   let depth = u.depth_range.x + ndc01 * (u.depth_range.y - u.depth_range.x);\n\
             \x20   out.position = vec4<f32>(clip.x, clip.y, ndc01 * clip.w, clip.w);\n",
        );
    }
    if key.has_diffuse {
        src.push_str("    out.color = v.color;\n");
    } else {
        // `parse_vertex`'s `D3DCOLOR_OPAQUE_WHITE`.
        src.push_str("    out.color = vec4<f32>(1.0, 1.0, 1.0, 1.0);\n");
    }
    if key.has_uv {
        src.push_str("    out.uv = v.uv;\n");
    } else {
        src.push_str("    out.uv = vec2<f32>(0.0, 0.0);\n");
    }
    src.push_str("    out.depth = depth;\n");
    push_vertex_fog(src, key);
    src.push_str("    return out;\n}\n\n");
}

/// The per-vertex fog factor both vertex paths write.
fn push_vertex_fog(src: &mut String, key: &PipelineKey) {
    match key.fog {
        Fog::Vertex(D3DFOG_LINEAR | D3DFOG_EXP | D3DFOG_EXP2) => {
            src.push_str("    out.fog = vertex_fog(depth);\n");
        }
        // Both fog modes `NONE` with fog enabled: the CPU's per-vertex factors are
        // 0.0, which tints the primitive with the fog color everywhere.
        Fog::Vertex(_) => src.push_str("    out.fog = 0.0;\n"),
        Fog::Pixel(_) | Fog::Off => src.push_str("    out.fog = 1.0;\n"),
    }
}

/// The fragment stage: the color/alpha combiner, alpha test, fog, and the blend
/// input.
fn push_fragment(src: &mut String, key: &PipelineKey) {
    src.push_str("@fragment\nfn fs_main(in: FsIn) -> @location(0) vec4<f32> {\n");
    src.push_str("    let diffuse = in.color;\n");
    match key.stage {
        Some(stage) => {
            src.push_str("    let texel = textureSample(t0, s0, in.uv);\n");
            src.push_str("    let color = ");
            push_op(
                src,
                stage.color_op,
                arg_expr(stage.color_arg1),
                arg_expr(stage.color_arg2),
                "rgb",
            );
            src.push_str(";\n    let alpha = ");
            push_op(
                src,
                stage.alpha_op,
                arg_expr(stage.alpha_arg1),
                arg_expr(stage.alpha_arg2),
                "a",
            );
            src.push_str(";\n");
        }
        None => {
            src.push_str("    let color = diffuse.rgb;\n    let alpha = diffuse.a;\n");
        }
    }
    if let Some(func) = key.alpha_func {
        push_alpha_test(src, func);
    }
    src.push_str("    var rgb = color;\n");
    push_color_fog(src, key);
    src.push_str("    return vec4<f32>(rgb, alpha);\n}\n");
}

/// The fog blend both fragment paths apply to `rgb`.
fn push_color_fog(src: &mut String, key: &PipelineKey) {
    match key.fog {
        Fog::Pixel(_) => {
            src.push_str("    rgb = mix(u.fog_color.rgb, rgb, fog_factor(in.depth));\n");
        }
        Fog::Vertex(_) => src.push_str("    rgb = mix(u.fog_color.rgb, rgb, in.fog);\n"),
        Fog::Off => {}
    }
}

/// The vertex stage of a programmable draw: build the FVF-driven `vN` inputs,
/// run the translated body, and produce the same varyings the fixed-function
/// path does.
///
/// The input mapping is `vs_input_from_vertex`'s: `v0` is the position (with
/// `w = 1` for `XYZ`), `v6` the diffuse (`0xAARRGGBB` → RGBA, or opaque white),
/// `v5` the first texture-coordinate set, and everything else zero.
fn push_program_vertex(src: &mut String, key: &PipelineKey, layout: &VertexLayout) {
    src.push_str("@vertex\nfn vs_main(v: VsIn) -> VsOut {\n");
    src.push_str("    var inputs: array<vec4<f32>, 16>;\n");
    if layout.pre_transformed {
        src.push_str("    inputs[0] = v.position;\n");
    } else {
        src.push_str("    inputs[0] = vec4<f32>(v.position, 1.0);\n");
    }
    if key.has_diffuse {
        src.push_str("    inputs[6] = v.color;\n");
    } else {
        // `parse_vertex`'s `D3DCOLOR_OPAQUE_WHITE`.
        src.push_str("    inputs[6] = vec4<f32>(1.0);\n");
    }
    if key.has_uv {
        src.push_str("    inputs[5] = vec4<f32>(v.uv, 0.0, 1.0);\n");
    }
    src.push_str("    let program = vs_program(inputs);\n");
    // `oPos` is clip space; the depth remap is the CPU viewport transform's.
    src.push_str("    let clip = program.pos;\n");
    src.push_str("    let ndc01 = (clamp(clip.z / clip.w, -1.0, 1.0) + 1.0) * 0.5;\n");
    src.push_str(
        "    let depth = u.depth_range.x + ndc01 * (u.depth_range.y - u.depth_range.x);\n",
    );
    src.push_str("    var out: VsOut;\n");
    src.push_str("    out.position = vec4<f32>(clip.x, clip.y, ndc01 * clip.w, clip.w);\n");
    // `float4_to_argb` clamps and rounds oD0 into a `D3DCOLOR` before it is
    // interpolated, so the quantisation happens here too.
    src.push_str("    out.color = round(clamp(program.color, ");
    src.push_str("vec4<f32>(0.0), vec4<f32>(1.0)) * 255.0) / 255.0;\n");
    src.push_str("    out.uv = program.uv;\n");
    src.push_str("    out.depth = depth;\n");
    push_vertex_fog(src, key);
    src.push_str("    return out;\n}\n\n");
}

/// The fragment stage of a programmable draw: run the translated body, then the
/// fixed-function alpha test and fog exactly as the CPU renderer applies them to
/// `oC0` (`pixel_shader_color_to_0rgb` / `pixel_shader_alpha_to_u8`).
fn push_program_fragment(src: &mut String, key: &PipelineKey) {
    src.push_str("@fragment\nfn fs_main(in: FsIn) -> @location(0) vec4<f32> {\n");
    // `vPos` is the interpolated fragment position (`w` is `1/w`) and `vFace`
    // the winding sign, exactly the values the CPU rasterizer hands the
    // interpreter.
    src.push_str(
        "    let face = select(-1.0, 1.0, in.front_face);\n\
         \x20   let oc0 = ps_program(in.color, vec4<f32>(0.0), vec4<f32>(in.uv, 0.0, 1.0), in.position, face);\n",
    );
    src.push_str(
        "    let color = round(clamp(oc0.rgb, vec3<f32>(0.0), vec3<f32>(1.0)) * 255.0) / 255.0;\n",
    );
    src.push_str("    let alpha = round(clamp(oc0.a, 0.0, 1.0) * 255.0) / 255.0;\n");
    if let Some(func) = key.alpha_func {
        push_alpha_test(src, func);
    }
    src.push_str("    var rgb = color;\n");
    push_color_fog(src, key);
    src.push_str("    return vec4<f32>(rgb, alpha);\n}\n");
}

/// One `D3DTSS_*` combiner op over two arguments, for the `rgb` or `a` channels.
///
/// The CPU renderer falls back to `SELECTARG1` for ops outside its modeled set
/// (folded into the key by `state::StageOps`), so only the three implemented ops
/// reach here; `#[match]` keeps that visible.
fn push_op(src: &mut String, op: u32, arg1: &str, arg2: &str, channels: &str) {
    match op {
        D3DTOP_SELECTARG1 => {
            push_arg_channels(src, arg1, channels);
        }
        D3DTOP_SELECTARG2 => {
            push_arg_channels(src, arg2, channels);
        }
        // `D3DTOP_MODULATE`: component-wise, the CPU renderer's `>> 8` multiply
        // in floating point.
        _ => {
            push_arg_channels(src, arg1, channels);
            src.push_str(" * ");
            push_arg_channels(src, arg2, channels);
        }
    }
}

/// Append `arg`'s `rgb` or `a` channels as a WGSL expression.
fn push_arg_channels(src: &mut String, arg: &str, channels: &str) {
    if arg == "black" {
        src.push_str(if channels == "a" {
            "0.0"
        } else {
            "vec3<f32>(0.0)"
        });
    } else {
        src.push_str(arg);
        src.push('.');
        src.push_str(channels);
    }
}

/// The WGSL expression for one `D3DTA_*` argument.
#[must_use]
fn arg_expr(arg: u32) -> &'static str {
    match arg {
        D3DTA_TEXTURE => "texel",
        D3DTA_DIFFUSE | D3DTA_CURRENT => "diffuse",
        ARG_BLACK => "black",
        // `normalize_arg` folds every other value onto `ARG_BLACK`.
        _ => "black",
    }
}

/// The alpha test, as the CPU renderer applies it: the fragment's alpha byte
/// compared against `D3DRS_ALPHAREF`, discarding on failure.
fn push_alpha_test(src: &mut String, func: u32) {
    if func == D3DCMP_ALWAYS {
        return;
    }
    if func == D3DCMP_NEVER {
        src.push_str("    discard;\n");
        return;
    }
    src.push_str("    let alpha_byte = round(alpha * 255.0);\n");
    let compare = match func {
        D3DCMP_LESS => "<",
        D3DCMP_EQUAL => "==",
        D3DCMP_LESSEQUAL => "<=",
        D3DCMP_GREATER => ">",
        D3DCMP_NOTEQUAL => "!=",
        D3DCMP_GREATEREQUAL => ">=",
        // Folded by `normalize_compare`; ALWAYS/NEVER are handled above.
        _ => ">=",
    };
    src.push_str(&format!(
        "    if (!(alpha_byte {compare} u.alpha_ref)) {{ discard; }}\n"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::d3d9_render::{D3DFOG_EXP2, D3DFOG_LINEAR, D3DTOP_MODULATE};
    use crate::gpu::d3d9::state::{BlendState, DepthState, Fog, StageOps};

    fn key() -> PipelineKey {
        PipelineKey {
            vertex_shader: 0,
            pixel_shader: 0,
            pre_transformed: true,
            has_diffuse: true,
            has_uv: true,
            stage: None,
            blend: None,
            depth_test: false,
            depth_write: false,
            depth_func: D3DCMP_LESSEQUAL,
            alpha_func: None,
            fog: Fog::Off,
        }
    }

    /// The pre-transformed `XYZRHW | DIFFUSE | TEX1` layout the tests draw with.
    fn layout(pre_transformed: bool) -> VertexLayout {
        VertexLayout {
            stride: if pre_transformed { 28 } else { 24 },
            pre_transformed,
            color_offset: Some(if pre_transformed { 16 } else { 12 }),
            uv_offset: Some(if pre_transformed { 20 } else { 16 }),
        }
    }

    fn stage_ops() -> StageOps {
        StageOps {
            color_op: D3DTOP_MODULATE,
            color_arg1: D3DTA_TEXTURE,
            color_arg2: D3DTA_DIFFUSE,
            alpha_op: D3DTOP_MODULATE,
            alpha_arg1: D3DTA_TEXTURE,
            alpha_arg2: D3DTA_DIFFUSE,
        }
    }

    /// The untextured pre-transformed quad: no texture fetch, no fog, no alpha
    /// test, and only the attributes the layout carries.
    #[test]
    fn the_plain_quad_shader_declares_only_what_it_uses() {
        let source = source(&key(), &layout(true), &Programs::default(), false);
        assert!(source.contains("fn vs_main"), "{source}");
        assert!(
            source.contains("v.position.x / u.target_size.x"),
            "{source}"
        );
        assert!(!source.contains("textureSample"), "{source}");
        assert!(!source.contains("fog_factor"), "{source}");
        assert!(!source.contains("discard"), "{source}");
        assert!(source.contains("@location(1) color: vec4<f32>"), "{source}");
        assert!(source.contains("@location(2) uv: vec2<f32>"), "{source}");
    }

    /// A layout without diffuse or uv must not declare those attributes — the
    /// pipeline builds its vertex buffer layout from the same key.
    #[test]
    fn absent_attributes_are_absent_from_the_interface() {
        let mut bare = key();
        bare.has_diffuse = false;
        bare.has_uv = false;
        let source = source(&bare, &layout(true), &Programs::default(), false);
        assert!(!source.contains("@location(1) color"), "{source}");
        assert!(!source.contains("@location(2) uv"), "{source}");
        assert!(
            source.contains("out.color = vec4<f32>(1.0, 1.0, 1.0, 1.0)"),
            "{source}"
        );
        assert!(!source.contains("textureSample"), "{source}");
    }

    /// The transformed path multiplies by the combined matrix and does the
    /// `[-1,1]` → `[0,1]` depth remap the CPU viewport transform applies.
    #[test]
    fn the_transformed_path_uses_the_matrix_and_remaps_depth() {
        let mut k = key();
        k.pre_transformed = false;
        let source = source(&k, &layout(true), &Programs::default(), false);
        assert!(
            source.contains("u.wvp * vec4<f32>(v.position, 1.0)"),
            "{source}"
        );
        assert!(
            source.contains("(clamp(clip.z / clip.w, -1.0, 1.0) + 1.0) * 0.5"),
            "{source}"
        );
        assert!(!source.contains("u.target_size.x"), "{source}");
    }

    /// A texture stage samples once and feeds both combiners.
    #[test]
    fn a_textured_stage_samples_once() {
        let mut k = key();
        k.stage = Some(stage_ops());
        let textured = source(&k, &layout(true), &Programs::default(), false);
        assert_eq!(textured.matches("textureSample").count(), 1, "{textured}");
        assert!(textured.contains("texel.rgb * diffuse.rgb"), "{textured}");
        assert!(textured.contains("texel.a * diffuse.a"), "{textured}");
        // Select ops carry one argument through.
        let mut select = stage_ops();
        select.color_op = D3DTOP_SELECTARG1;
        select.color_arg2 = ARG_BLACK;
        k.stage = Some(select);
        let selected = source(&k, &layout(true), &Programs::default(), false);
        assert!(selected.contains("let color = texel.rgb;"), "{selected}");
        // The black argument contributes 0.0 on the alpha channel.
        k.stage = Some(StageOps {
            alpha_op: D3DTOP_MODULATE,
            alpha_arg2: ARG_BLACK,
            ..select
        });
        let with_black = source(&k, &layout(true), &Programs::default(), false);
        assert!(
            with_black.contains("let alpha = texel.a * 0.0;"),
            "{with_black}"
        );
    }

    /// Pixel fog derives its factor per fragment; vertex fog interpolates the
    /// per-vertex factor and never declares the function.
    #[test]
    fn fog_variants_generate_their_own_stage() {
        let mut pixel = key();
        pixel.fog = Fog::Pixel(D3DFOG_LINEAR);
        let pixel_source = source(&pixel, &layout(true), &Programs::default(), false);
        assert!(pixel_source.contains("fn fog_factor"), "{pixel_source}");
        assert!(
            pixel_source.contains("mix(u.fog_color.rgb, rgb, fog_factor(in.depth))"),
            "{pixel_source}"
        );

        let mut vertex = key();
        vertex.fog = Fog::Vertex(D3DFOG_EXP2);
        let vertex_source = source(&vertex, &layout(true), &Programs::default(), false);
        assert!(!vertex_source.contains("fn fog_factor"), "{vertex_source}");
        assert!(
            vertex_source.contains("out.fog = vertex_fog(depth)"),
            "{vertex_source}"
        );
        assert!(
            vertex_source.contains("mix(u.fog_color.rgb, rgb, in.fog)"),
            "{vertex_source}"
        );
    }

    /// Every alpha-test function becomes the matching comparison; `ALWAYS` emits
    /// nothing and `NEVER` discards outright.
    #[test]
    fn every_alpha_test_function_maps() {
        for (func, needle) in [
            (D3DCMP_LESS, "<"),
            (D3DCMP_EQUAL, "=="),
            (D3DCMP_LESSEQUAL, "<="),
            (D3DCMP_GREATER, ">"),
            (D3DCMP_NOTEQUAL, "!="),
            (D3DCMP_GREATEREQUAL, ">="),
        ] {
            let mut k = key();
            k.alpha_func = Some(func);
            let source = source(&k, &layout(true), &Programs::default(), false);
            assert!(
                source.contains(&format!("alpha_byte {needle} u.alpha_ref")),
                "func {func}: {source}"
            );
        }
        let mut always = key();
        always.alpha_func = Some(D3DCMP_ALWAYS);
        assert!(
            !source(&always, &layout(true), &Programs::default(), false).contains("discard"),
            "ALWAYS never discards"
        );
        let mut never = key();
        never.alpha_func = Some(D3DCMP_NEVER);
        assert!(
            source(&never, &layout(true), &Programs::default(), false).contains("discard;"),
            "NEVER always discards"
        );
    }

    /// A blended draw's blend state is a pipeline key field, so two draws that
    /// differ only in blending get two pipelines (and two sources).
    #[test]
    fn blend_and_depth_state_reach_the_key_not_the_source() {
        let mut blended = key();
        blended.blend = Some(BlendState {
            src: 5,
            dst: 6,
            op: 1,
        });
        blended.depth_test = true;
        blended.depth_write = true;
        blended.depth_func = D3DCMP_LESS;
        let a = source(&key(), &layout(true), &Programs::default(), false);
        let b = source(&blended, &layout(true), &Programs::default(), false);
        assert_eq!(a, b, "blend/depth live in the pipeline state, not the WGSL");
        assert_ne!(key(), blended);
        assert_eq!(DepthState::disabled().func, D3DCMP_ALWAYS);
    }
}
