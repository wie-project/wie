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

use super::state::{ARG_BLACK, Fog, PipelineKey};
use crate::d3d9_render::{
    D3DCMP_ALWAYS, D3DCMP_EQUAL, D3DCMP_GREATER, D3DCMP_GREATEREQUAL, D3DCMP_LESS,
    D3DCMP_LESSEQUAL, D3DCMP_NEVER, D3DCMP_NOTEQUAL, D3DFOG_EXP, D3DFOG_EXP2, D3DFOG_LINEAR,
    D3DTA_CURRENT, D3DTA_DIFFUSE, D3DTA_TEXTURE, D3DTOP_SELECTARG1, D3DTOP_SELECTARG2,
};

/// The `@group(0) @binding(0)` uniform block, as WGSL (see `render.rs` for the
/// byte layout, which must stay in step with this declaration).
pub(crate) const UNIFORMS: &str = "\
struct Uniforms {
    wvp: mat4x4<f32>,
    target_size: vec2<f32>,
    depth_range: vec2<f32>,
    fog_color: vec4<f32>,
    fog_params: vec4<f32>,
    // The block ends at 116 bytes; WGSL rounds the struct up to 128 (its
    // alignment is 16), which is exactly `render::UNIFORM_BYTES`.
    alpha_ref: f32,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var t0: texture_2d<f32>;
@group(0) @binding(2) var s0: sampler;
";

/// The shader module source for `key`.
#[must_use]
pub(crate) fn source(key: &PipelineKey) -> String {
    let mut src = String::from("// wie D3D9 fixed-function pipeline (generated)\n");
    src.push_str(UNIFORMS);
    src.push('\n');
    push_io_structs(&mut src, key);
    if let Some(function) = fog_function(key) {
        push_fog_function(&mut src, key, function);
    }
    push_vertex(&mut src, key);
    push_fragment(&mut src, key);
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
fn push_io_structs(src: &mut String, key: &PipelineKey) {
    src.push_str("struct VsIn {\n");
    if key.pre_transformed {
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
    match key.fog {
        Fog::Vertex(D3DFOG_LINEAR | D3DFOG_EXP | D3DFOG_EXP2) => {
            src.push_str("    out.fog = vertex_fog(depth);\n");
        }
        // Both fog modes `NONE` with fog enabled: the CPU's per-vertex factors are
        // 0.0, which tints the primitive with the fog color everywhere.
        Fog::Vertex(_) => src.push_str("    out.fog = 0.0;\n"),
        Fog::Pixel(_) | Fog::Off => src.push_str("    out.fog = 1.0;\n"),
    }
    src.push_str("    return out;\n}\n\n");
}

/// The fragment stage: the color/alpha combiner, alpha test, fog, and the blend
/// input.
fn push_fragment(src: &mut String, key: &PipelineKey) {
    src.push_str("@fragment\nfn fs_main(in: VsOut) -> @location(0) vec4<f32> {\n");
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
    match key.fog {
        Fog::Pixel(_) => {
            src.push_str("    rgb = mix(u.fog_color.rgb, rgb, fog_factor(in.depth));\n")
        }
        Fog::Vertex(_) => src.push_str("    rgb = mix(u.fog_color.rgb, rgb, in.fog);\n"),
        Fog::Off => {}
    }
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
        let source = source(&key());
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
        let source = source(&bare);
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
        let source = source(&k);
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
        let textured = source(&k);
        assert_eq!(textured.matches("textureSample").count(), 1, "{textured}");
        assert!(textured.contains("texel.rgb * diffuse.rgb"), "{textured}");
        assert!(textured.contains("texel.a * diffuse.a"), "{textured}");
        // Select ops carry one argument through.
        let mut select = stage_ops();
        select.color_op = D3DTOP_SELECTARG1;
        select.color_arg2 = ARG_BLACK;
        k.stage = Some(select);
        let selected = source(&k);
        assert!(selected.contains("let color = texel.rgb;"), "{selected}");
        // The black argument contributes 0.0 on the alpha channel.
        k.stage = Some(StageOps {
            alpha_op: D3DTOP_MODULATE,
            alpha_arg2: ARG_BLACK,
            ..select
        });
        let with_black = source(&k);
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
        let pixel_source = source(&pixel);
        assert!(pixel_source.contains("fn fog_factor"), "{pixel_source}");
        assert!(
            pixel_source.contains("mix(u.fog_color.rgb, rgb, fog_factor(in.depth))"),
            "{pixel_source}"
        );

        let mut vertex = key();
        vertex.fog = Fog::Vertex(D3DFOG_EXP2);
        let vertex_source = source(&vertex);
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
            let source = source(&k);
            assert!(
                source.contains(&format!("alpha_byte {needle} u.alpha_ref")),
                "func {func}: {source}"
            );
        }
        let mut always = key();
        always.alpha_func = Some(D3DCMP_ALWAYS);
        assert!(
            !source(&always).contains("discard"),
            "ALWAYS never discards"
        );
        let mut never = key();
        never.alpha_func = Some(D3DCMP_NEVER);
        assert!(source(&never).contains("discard;"), "NEVER always discards");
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
        let a = source(&key());
        let b = source(&blended);
        assert_eq!(a, b, "blend/depth live in the pipeline state, not the WGSL");
        assert_ne!(key(), blended);
        assert_eq!(DepthState::disabled().func, D3DCMP_ALWAYS);
    }
}
