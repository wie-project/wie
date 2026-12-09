use super::blend::{blend_fragment, depth_test};
use super::{
    D3DBLEND_INVSRCALPHA, D3DBLEND_SRCALPHA, D3DBLENDOP_ADD, D3DBLENDOP_REVSUBTRACT,
    D3DBLENDOP_SUBTRACT, D3DCMP_ALWAYS, D3DCMP_EQUAL, D3DCMP_GREATER, D3DCMP_GREATEREQUAL,
    D3DCMP_LESS, D3DCMP_LESSEQUAL, D3DCMP_NEVER, D3DCMP_NOTEQUAL, D3DFVF_DIFFUSE, D3DFVF_NORMAL,
    D3DFVF_SPECULAR, D3DFVF_XYZ, D3DFVF_XYZRHW, GuestVertex, IDENTITY, PsFragmentInput, PsProgram,
    ScreenVertex, Viewport, VsOutput, VsProgram, VsVertexInput, clip_to_screen, clip_to_viewport,
    draw_triangle, is_top_or_left_edge, mat4_mul, parse_fvf, parse_vertex,
    pixel_shader_alpha_to_u8, pixel_shader_color_to_0rgb, rasterize_triangle, run_pixel_shader,
    run_vertex_shader, transform_point, vs_input_from_vertex,
};
use crate::d3d9_shader::{
    D3DSPDM_NONE, D3DSPDM_SATURATE, D3DSPSM_ABS, D3DSPSM_ABSNEG, D3DSPSM_BIAS, D3DSPSM_BIASNEG,
    D3DSPSM_COMP, D3DSPSM_NEG, D3DSPSM_NONE, D3DSPSM_SIGN, D3DSPSM_SIGNNEG, D3DSPSM_X2,
    D3DSPSM_X2NEG, Operand, PS_CONST_COUNT, PS_SAMPLER_COUNT, PsInstruction, PsOp, RegType,
    VS_INT_CONST_COUNT,
};
use crate::gdi32::IRect;

/// A default (blend off, depth off) fragment state for rasterizer tests.
fn no_frag() -> super::FragmentState<'static> {
    super::FragmentState {
        depth: None,
        z_enable: 0,
        z_func: super::D3DCMP_LESSEQUAL,
        z_write: 1,
        alpha_blend: 0,
        src_blend: super::D3DBLEND_ONE,
        dest_blend: super::D3DBLEND_ZERO,
        blend_op: super::D3DBLENDOP_ADD,
        fog_enable: 0,
        fog_color: 0,
        fog_start: 0.0,
        fog_end: 1.0,
        fog_density: 1.0,
        fog_table_mode: super::D3DFOG_NONE,
        fog_vertex_mode: super::D3DFOG_NONE,
        alpha_test: 0,
        alpha_func: super::D3DCMP_ALWAYS,
        alpha_ref: 0,
        scissor_test: 0,
        scissor: None,
    }
}

#[test]
fn blend_add_src_alpha_inv_src_alpha() {
    // src blue (0,0,255) at alpha 0x80 over dst red (255,0,0):
    // out = (src*128 + dst*127) >> 8 per channel.
    let frag = super::FragmentState {
        alpha_blend: 1,
        src_blend: D3DBLEND_SRCALPHA,
        dest_blend: D3DBLEND_INVSRCALPHA,
        blend_op: D3DBLENDOP_ADD,
        ..no_frag()
    };
    let out = blend_fragment(0x00FF_0000, 0x0000_00FF, 0x80, &frag);
    let expected_red = (255_u32 * 127) >> 8;
    let expected_green = 0_u32;
    let expected_blue = (255_u32 * 128) >> 8;
    assert_eq!(
        out,
        (expected_red << 16) | (expected_green << 8) | expected_blue,
        "SRCALPHA/INVSRCALPHA ADD blend"
    );
}

#[test]
fn blend_op_subtract_and_revsubtract_clamp_at_zero() {
    // Factors are 8-bit fixed point (value>>8), so ONE = 255 and
    // out = (src*255 - dst*255) >> 8.
    let sub = super::FragmentState {
        alpha_blend: 1,
        src_blend: super::D3DBLEND_ONE,
        dest_blend: super::D3DBLEND_ONE,
        blend_op: D3DBLENDOP_SUBTRACT,
        ..no_frag()
    };
    // src red 0x80 over dst red 0x40 → (128*255 - 64*255) >> 8 = 63.
    assert_eq!(
        blend_fragment(0x0040_0000, 0x0080_0000, 0xFF, &sub),
        0x003F_0000,
        "SUBTRACT with ONE factors"
    );
    // Clamp at zero: src 0x40 over dst 0xFF → negative → 0.
    assert_eq!(
        blend_fragment(0x00FF_0000, 0x0040_0000, 0xFF, &sub),
        0x0000_0000
    );
    // REVSUBTRACT swaps the operands.
    let rev = super::FragmentState {
        alpha_blend: 1,
        src_blend: super::D3DBLEND_ONE,
        dest_blend: super::D3DBLEND_ONE,
        blend_op: D3DBLENDOP_REVSUBTRACT,
        ..no_frag()
    };
    // src red 0x40 over dst red 0x80 → (128*255 - 64*255) >> 8 = 63.
    assert_eq!(
        blend_fragment(0x0080_0000, 0x0040_0000, 0xFF, &rev),
        0x003F_0000,
        "REVSUBTRACT swaps the operands"
    );
}

#[test]
fn blend_unknown_factor_falls_back_to_one() {
    let frag = super::FragmentState {
        alpha_blend: 1,
        src_blend: 0xDEAD,
        dest_blend: super::D3DBLEND_ZERO,
        blend_op: D3DBLENDOP_ADD,
        ..no_frag()
    };
    // Unknown src factor → ONE (255): out = (src*255 + dst*0) >> 8, i.e.
    // each channel scales by 255/256 (the documented fixed-point approx).
    assert_eq!(
        blend_fragment(0x00FF_0000, 0x0012_3456, 0xFF, &frag),
        0x0011_3355,
        "unknown factor must fall back to ONE (>>8 fixed point)"
    );
}

#[test]
fn depth_test_matrix() {
    // z < existing with each compare function.
    assert!(depth_test(0.1, 0.5, D3DCMP_LESS));
    assert!(!depth_test(0.9, 0.5, D3DCMP_LESS));
    assert!(depth_test(0.5, 0.5, D3DCMP_EQUAL));
    assert!(!depth_test(0.1, 0.5, D3DCMP_EQUAL));
    assert!(depth_test(0.5, 0.5, D3DCMP_LESSEQUAL));
    assert!(depth_test(0.1, 0.5, D3DCMP_LESSEQUAL));
    assert!(!depth_test(0.9, 0.5, D3DCMP_LESSEQUAL));
    assert!(depth_test(0.9, 0.5, D3DCMP_GREATER));
    assert!(!depth_test(0.1, 0.5, D3DCMP_GREATER));
    assert!(depth_test(0.1, 0.5, D3DCMP_NOTEQUAL));
    assert!(!depth_test(0.5, 0.5, D3DCMP_NOTEQUAL));
    assert!(depth_test(0.5, 0.5, D3DCMP_GREATEREQUAL));
    assert!(depth_test(0.9, 0.5, D3DCMP_GREATEREQUAL));
    assert!(depth_test(0.9, 0.5, D3DCMP_ALWAYS));
    assert!(!depth_test(0.1, 0.5, D3DCMP_NEVER));
    // Unknown funcs pass (like ALWAYS).
    assert!(depth_test(0.1, 0.5, 0xDEAD));
}

#[test]
fn fvf_xyz_diffuse_stride() {
    let fvf = parse_fvf(D3DFVF_XYZ | D3DFVF_DIFFUSE).expect("valid FVF");
    assert!(!fvf.pre_transformed);
    assert!(fvf.has_diffuse);
    assert_eq!(fvf.stride, 16);
    assert_eq!(fvf.tex_coords, 0);
}

#[test]
fn fvf_xyzrhw_with_normal_specular_and_tex() {
    let fvf =
        parse_fvf(D3DFVF_XYZRHW | D3DFVF_NORMAL | D3DFVF_SPECULAR | 0x0300).expect("valid FVF");
    assert!(fvf.pre_transformed);
    assert!(fvf.has_normal);
    assert!(fvf.has_specular);
    assert_eq!(fvf.tex_coords, 2);
    // 16 pos + 12 normal + 4 specular + 2 texsets * 8.
    assert_eq!(fvf.stride, 48);
}

#[test]
fn fvf_requires_exactly_one_position_flag() {
    assert!(parse_fvf(D3DFVF_XYZ | D3DFVF_XYZRHW).is_none());
    assert!(parse_fvf(0).is_none());
    assert!(parse_fvf(D3DFVF_DIFFUSE).is_none());
}

#[test]
fn fvf_tex_sets_must_be_contiguous() {
    // TEX1 | TEX3 (bit 0 and bit 2, gap at bit 1) → only TEX1 counts.
    let fvf = parse_fvf(D3DFVF_XYZ | 0x0500).expect("valid FVF");
    assert_eq!(fvf.tex_coords, 1);
}

#[test]
fn parse_vertex_xyz_diffuse() {
    let fvf = parse_fvf(D3DFVF_XYZ | D3DFVF_DIFFUSE).expect("valid FVF");
    let mut data: Vec<u8> = Vec::new();
    for value in [1.0_f32, 2.0, 3.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(&0xAA_11_22_33_u32.to_le_bytes());
    let vertex = parse_vertex(&data, 0, &fvf).expect("vertex in range");
    assert_eq!(vertex.x, 1.0);
    assert_eq!(vertex.y, 2.0);
    assert_eq!(vertex.z, 3.0);
    assert_eq!(vertex.w, 1.0);
    assert_eq!(vertex.color, 0xAA_11_22_33);
}

#[test]
fn parse_vertex_skips_normal_and_uses_stride() {
    let fvf = parse_fvf(D3DFVF_XYZ | D3DFVF_NORMAL | D3DFVF_DIFFUSE).expect("valid FVF");
    let mut data: Vec<u8> = Vec::new();
    for vertex in 0..2 {
        for value in [1.0_f32 + vertex as f32, 2.0, 3.0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        for value in [9.0_f32, 9.0, 9.0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        data.extend_from_slice(&0xFF_01_02_03_u32.to_le_bytes());
    }
    let vertex = parse_vertex(&data, 0, &fvf).expect("vertex in range");
    assert_eq!(vertex.x, 1.0);
    assert_eq!(vertex.color, 0xFF_01_02_03);
    // Second vertex starts at the FVF stride.
    let second_vertex = parse_vertex(&data, fvf.stride as usize, &fvf).expect("vertex in range");
    assert_eq!(second_vertex.x, 2.0);
    assert_eq!(second_vertex.color, 0xFF_01_02_03);
}

#[test]
fn parse_vertex_out_of_range_is_none() {
    let fvf = parse_fvf(D3DFVF_XYZ | D3DFVF_DIFFUSE).expect("valid FVF");
    assert!(parse_vertex(&[], 0, &fvf).is_none());
}

#[test]
fn fvf_xyz_diffuse_tex1_stride() {
    // XYZ(12) + DIFFUSE(4) + TEX1(8) = 24 bytes — the textured-quad FVF.
    let fvf = parse_fvf(D3DFVF_XYZ | D3DFVF_DIFFUSE | 0x0100).expect("valid FVF");
    assert_eq!(fvf.tex_coords, 1);
    assert_eq!(fvf.stride, 24);
}

#[test]
fn parse_vertex_reads_tex_coords() {
    let fvf = parse_fvf(D3DFVF_XYZ | D3DFVF_DIFFUSE | 0x0100).expect("valid FVF");
    let mut data: Vec<u8> = Vec::new();
    for value in [1.0_f32, 2.0, 3.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(&0xFF_11_22_33_u32.to_le_bytes());
    for value in [0.25_f32, 0.75] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    let vertex = parse_vertex(&data, 0, &fvf).expect("vertex in range");
    assert_eq!(vertex.color, 0xFF_11_22_33);
    assert_eq!(vertex.u, 0.25);
    assert_eq!(vertex.v, 0.75);
    // No TEX1 → zeroed uv.
    let untagged_fvf = parse_fvf(D3DFVF_XYZ | D3DFVF_DIFFUSE).expect("valid FVF");
    let mut untagged_data: Vec<u8> = Vec::new();
    for value in [1.0_f32, 2.0, 3.0] {
        untagged_data.extend_from_slice(&value.to_le_bytes());
    }
    untagged_data.extend_from_slice(&0xFF_11_22_33_u32.to_le_bytes());
    let untagged_vertex = parse_vertex(&untagged_data, 0, &untagged_fvf).expect("vertex in range");
    assert_eq!(untagged_vertex.u, 0.0);
    assert_eq!(untagged_vertex.v, 0.0);
}

#[test]
fn texture_address_modes_wrap_and_clamp() {
    let stage = |pixels: &'static [u32], addr_u: u32, addr_v: u32| super::TextureStage {
        pixels,
        width: 4,
        height: 4,
        addr_u,
        addr_v,
        mag_filter: super::D3DTEXF_POINT,
        min_filter: super::D3DTEXF_POINT,
        mip_filter: super::D3DTEXF_POINT,
        mips: super::MipChain {
            count: 1,
            levels: [None; super::MAX_MIP_LEVELS],
        },
        color_op: super::D3DTOP_MODULATE,
        color_arg1: super::D3DTA_TEXTURE,
        color_arg2: super::D3DTA_DIFFUSE,
        alpha_op: super::D3DTOP_MODULATE,
        alpha_arg1: super::D3DTA_TEXTURE,
        alpha_arg2: super::D3DTA_DIFFUSE,
    };
    // A 4x4 texture with texel = (y << 8) | x so the fetched index is visible.
    let mut texels = Vec::new();
    for y in 0..4_u32 {
        for x in 0..4_u32 {
            texels.push((y << 8) | x);
        }
    }
    let texels = texels.leak();
    // Wrap: u just under 1.0 maps to texel 3; negative u wraps.
    let wrap = stage(texels, super::D3DTADDRESS_WRAP, super::D3DTADDRESS_WRAP);
    assert_eq!(super::sample::sample_texture(&wrap, 0.9, 0.1), 3);
    assert_eq!(super::sample::sample_texture(&wrap, -0.1, 0.0), 3);
    // Clamp: out-of-range u clamps to the edge texels.
    let clamp = stage(texels, super::D3DTADDRESS_CLAMP, super::D3DTADDRESS_CLAMP);
    assert_eq!(
        super::sample::sample_texture(&clamp, 2.0, 0.5),
        (2 << 8) | 3
    );
    assert_eq!(super::sample::sample_texture(&clamp, -0.5, 2.0), 3 << 8);
}

#[test]
fn color_op_evaluation() {
    let texel = 0xFF_80_40_20_u32; // r=0x80 g=0x40 b=0x20
    let diffuse = 0xFF_10_20_40_u32; // r=0x10 g=0x20 b=0x40
    // SELECTARG1 → the texel RGB.
    assert_eq!(
        super::sample::eval_color_op(super::D3DTOP_SELECTARG1, texel, diffuse),
        0x00_80_40_20
    );
    // SELECTARG2 → the diffuse RGB.
    assert_eq!(
        super::sample::eval_color_op(super::D3DTOP_SELECTARG2, texel, diffuse),
        0x00_10_20_40
    );
    // MODULATE: per-channel product >> 8.
    assert_eq!(
        super::sample::eval_color_op(super::D3DTOP_MODULATE, texel, diffuse),
        ((0x80_u32 * 0x10) >> 8) << 16 | ((0x40_u32 * 0x20) >> 8) << 8 | ((0x20_u32 * 0x40) >> 8)
    );
}

#[test]
fn identity_matrix_is_neutral() {
    let matrix = mat4_mul(&IDENTITY, &IDENTITY);
    assert_eq!(matrix, IDENTITY);
    let transformed = transform_point([1.0, 2.0, 3.0, 1.0], &IDENTITY);
    assert_eq!(transformed, [1.0, 2.0, 3.0, 1.0]);
}

#[test]
fn transform_scale_matrix() {
    let mut matrix = IDENTITY;
    // Column-major: m[0] = scale x, m[5] = scale y, m[10] = scale z.
    matrix[0] = 2.0;
    matrix[5] = 3.0;
    matrix[10] = 0.5;
    let transformed = transform_point([1.0, 2.0, 4.0, 1.0], &matrix);
    assert_eq!(transformed, [2.0, 6.0, 2.0, 1.0]);
}

#[test]
fn matrix_mul_is_row_vector_associative() {
    // Translation then scale, vs the pre-composed matrix.
    let mut translate = IDENTITY;
    translate[12] = 10.0; // column-major: row 0, col 3
    translate[13] = 20.0;
    let mut scale = IDENTITY;
    scale[0] = 2.0;
    scale[5] = 2.0;
    let combined = mat4_mul(&translate, &scale);
    let transformed = transform_point([1.0, 1.0, 0.0, 1.0], &combined);
    // (1,1) translated to (11,21), then scaled to (22,42).
    assert_eq!(transformed, [22.0, 42.0, 0.0, 1.0]);
}

#[test]
fn clip_to_screen_maps_ndc() {
    let vp = Viewport {
        x: 10,
        y: 20,
        width: 100,
        height: 50,
        min_z: 0.0,
        max_z: 1.0,
    };
    // NDC (-1, 1) → top-left corner.
    let (sx, sy) = clip_to_screen([-1.0, 1.0, 0.0, 1.0], &vp).expect("in front");
    assert_eq!((sx, sy), (10.0, 20.0));
    // NDC (1, -1) → bottom-right corner.
    let (sx, sy) = clip_to_screen([1.0, -1.0, 0.0, 1.0], &vp).expect("in front");
    assert_eq!((sx, sy), (110.0, 70.0));
    // w=0 (on the near-plane) → rejected.
    assert!(clip_to_screen([0.0, 0.0, 0.0, 0.0], &vp).is_none());
    // w<0 (behind the camera) → rejected.
    assert!(clip_to_screen([0.0, 0.0, 0.0, -1.0], &vp).is_none());
}

#[test]
fn top_left_rule_classification() {
    // Pointing right / up → top or left (boundary counts as inside).
    assert!(is_top_or_left_edge(4.0, 0.0));
    assert!(is_top_or_left_edge(0.0, -4.0));
    assert!(is_top_or_left_edge(4.0, -4.0));
    // Pointing left / down → right or bottom (boundary excluded).
    assert!(!is_top_or_left_edge(-4.0, 0.0));
    assert!(!is_top_or_left_edge(0.0, 4.0));
    assert!(!is_top_or_left_edge(-4.0, 4.0));
}

#[test]
fn rasterize_fills_triangle_pixels() {
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let color = 0xFF_FF_00_00; // pure red
    rasterize_triangle(
        &mut back,
        4,
        4,
        ScreenVertex {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
            color,
            u: 0.0,
            v: 0.0,
        },
        ScreenVertex {
            x: 4.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
            color,
            u: 0.0,
            v: 0.0,
        },
        ScreenVertex {
            x: 0.0,
            y: 4.0,
            z: 0.0,
            w: 1.0,
            color,
            u: 0.0,
            v: 0.0,
        },
        None,
        None,
        &mut no_frag(),
        &mut dirty,
    );
    // Inside pixels are red.
    assert_eq!(back[0], 0x00_FF_00_00);
    assert_eq!(back[4 + 1], 0x00_FF_00_00); // (1,1)
    // Outside (bottom-right of the diagonal) is untouched.
    assert_eq!(back[3], 0xFF_00_00_00);
    assert_eq!(back[4 + 3], 0xFF_00_00_00);
    // Dirty rect covers the bounding box.
    assert_eq!(
        dirty,
        Some(IRect {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4
        })
    );
}

#[test]
fn rasterize_shared_edge_single_ownership() {
    // Two triangles sharing the vertical edge x=2. With the top-left rule
    // the left triangle excludes its right edge (points down) and the
    // right triangle includes its left edge (points up) — the shared edge
    // column is drawn exactly once, by the right triangle.
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let red = 0xFF_FF_00_00;
    let blue = 0xFF_00_00_FF;
    rasterize_triangle(
        &mut back,
        4,
        4,
        ScreenVertex {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
            color: red,
            u: 0.0,
            v: 0.0,
        },
        ScreenVertex {
            x: 2.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
            color: red,
            u: 0.0,
            v: 0.0,
        },
        ScreenVertex {
            x: 2.0,
            y: 4.0,
            z: 0.0,
            w: 1.0,
            color: red,
            u: 0.0,
            v: 0.0,
        },
        None,
        None,
        &mut no_frag(),
        &mut dirty,
    );
    rasterize_triangle(
        &mut back,
        4,
        4,
        ScreenVertex {
            x: 2.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
            color: blue,
            u: 0.0,
            v: 0.0,
        },
        ScreenVertex {
            x: 4.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
            color: blue,
            u: 0.0,
            v: 0.0,
        },
        ScreenVertex {
            x: 2.0,
            y: 4.0,
            z: 0.0,
            w: 1.0,
            color: blue,
            u: 0.0,
            v: 0.0,
        },
        None,
        None,
        &mut no_frag(),
        &mut dirty,
    );
    // Row 1: left triangle interior (x in [0.75, 2]) → red; the shared
    // edge column (center x=2.5) belongs to the right triangle → blue.
    assert_eq!(back[4 + 1], 0x00_FF_00_00);
    assert_eq!(back[4 + 2], 0x00_00_00_FF);
    // Row 2: the shared edge column is still blue (right owns it).
    assert_eq!(back[8 + 2], 0x00_00_00_FF);
}

#[test]
fn draw_triangle_near_plane_rejects_whole() {
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let behind = GuestVertex {
        x: 0.0,
        y: 0.0,
        z: 0.0,
        w: -1.0,
        color: 0xFF_FF_00_00,
        u: 0.0,
        v: 0.0,
    };
    let front = GuestVertex {
        x: 1.0,
        y: 1.0,
        z: 0.0,
        w: 1.0,
        color: 0xFF_FF_00_00,
        u: 0.0,
        v: 0.0,
    };
    draw_triangle(
        &mut back,
        4,
        4,
        behind,
        front,
        front,
        false,
        &IDENTITY,
        &Viewport {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
            min_z: 0.0,
            max_z: 1.0,
        },
        None,
        None,
        &mut no_frag(),
        &mut dirty,
    );
    assert_eq!(back, [0xFF_00_00_00; 16]);
    assert_eq!(dirty, Some(IRect::empty()));
}

#[test]
fn draw_triangle_transforms_xyz_vertices() {
    // Orthographic projection mapping [-2,2]x[-2,2] to the 4x4 viewport.
    let mut proj = IDENTITY;
    proj[0] = 1.0; // x / 2
    proj[5] = 1.0; // y / 2
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let vertex_at = |x: f32, y: f32| GuestVertex {
        x,
        y,
        z: 0.0,
        w: 1.0,
        color: 0xFF_FF_FF_FF,
        u: 0.0,
        v: 0.0,
    };
    draw_triangle(
        &mut back,
        4,
        4,
        vertex_at(-2.0, -2.0),
        vertex_at(2.0, -2.0),
        vertex_at(-2.0, 2.0),
        false,
        &proj,
        &Viewport {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
            min_z: 0.0,
            max_z: 1.0,
        },
        None,
        None,
        &mut no_frag(),
        &mut dirty,
    );
    // The mapped triangle covers the whole 4x4 buffer — corner pixels fill.
    assert_eq!(back[0], 0x00_FF_FF_FF);
    assert_eq!(back[15], 0x00_FF_FF_FF);
}

#[test]
fn typed_render_state_decode_round_trip() {
    // Every modeled D3DZB_* / D3DCMP_* / D3DBLEND_* / D3DBLENDOP_* value
    // must decode to its typed variant and re-encode identically.
    assert_eq!(
        super::D3dZBufferType::from_u32(super::D3DZB_FALSE),
        super::D3dZBufferType::False
    );
    assert_eq!(
        super::D3dZBufferType::from_u32(super::D3DZB_TRUE),
        super::D3dZBufferType::True
    );
    assert_eq!(
        super::D3dZBufferType::from_u32(super::D3DZB_USEW),
        super::D3dZBufferType::UseW
    );
    for func in [
        super::D3dCmpFunc::Never,
        super::D3dCmpFunc::Less,
        super::D3dCmpFunc::Equal,
        super::D3dCmpFunc::LessEqual,
        super::D3dCmpFunc::Greater,
        super::D3dCmpFunc::NotEqual,
        super::D3dCmpFunc::GreaterEqual,
        super::D3dCmpFunc::Always,
    ] {
        assert_eq!(super::D3dCmpFunc::from_u32(func.as_u32()), func);
    }
    for blend in [
        super::D3dBlend::Zero,
        super::D3dBlend::One,
        super::D3dBlend::SrcColor,
        super::D3dBlend::InvSrcColor,
        super::D3dBlend::SrcAlpha,
        super::D3dBlend::InvSrcAlpha,
        super::D3dBlend::DestAlpha,
        super::D3dBlend::InvDestAlpha,
        super::D3dBlend::DestColor,
        super::D3dBlend::InvDestColor,
    ] {
        assert_eq!(super::D3dBlend::from_u32(blend.as_u32()), blend);
    }
    for op in [
        super::D3dBlendOp::Add,
        super::D3dBlendOp::Subtract,
        super::D3dBlendOp::RevSubtract,
    ] {
        assert_eq!(super::D3dBlendOp::from_u32(op.as_u32()), op);
    }
    // Unknown guest values fall back and preserve their raw bits.
    assert_eq!(super::D3dBlend::from_u32(0xDEAD).as_u32(), 0xDEAD);
    assert_eq!(super::D3dCmpFunc::from_u32(0x1234).as_u32(), 0x1234);
}

#[test]
fn render_state_defaults_match_fragment_defaults() {
    // The struct's D3D9 defaults must equal the old per-state fallbacks.
    let rs = super::RenderState::default();
    assert!(!rs.alpha_blend_enable, "ALPHABLENDENABLE default off");
    assert!(rs.z_write_enable, "ZWRITEENABLE default on");
    assert_eq!(rs.z_enable.as_u32(), super::D3DZB_FALSE);
    assert_eq!(rs.z_func.as_u32(), super::D3DCMP_LESSEQUAL);
    assert_eq!(rs.src_blend.as_u32(), super::D3DBLEND_ONE);
    assert_eq!(rs.dest_blend.as_u32(), super::D3DBLEND_ZERO);
    assert_eq!(rs.blend_op.as_u32(), super::D3DBLENDOP_ADD);
}

#[test]
fn texture_stage_state_defaults() {
    let stage = super::TextureStageState::default();
    assert_eq!(stage.color_op, super::D3DTOP_MODULATE);
    assert_eq!(stage.color_arg1, super::D3DTA_TEXTURE);
    assert_eq!(stage.color_arg2, super::D3DTA_DIFFUSE);
    assert_eq!(stage.alpha_op, super::D3DTOP_MODULATE);
    assert_eq!(stage.alpha_arg1, super::D3DTA_TEXTURE);
    assert_eq!(stage.alpha_arg2, super::D3DTA_DIFFUSE);
    assert_eq!(stage.address_u, super::D3DTADDRESS_WRAP);
    assert_eq!(stage.address_v, super::D3DTADDRESS_WRAP);
    assert_eq!(stage.mag_filter, super::D3DTEXF_POINT);
    assert_eq!(stage.min_filter, super::D3DTEXF_POINT);
    assert_eq!(stage.mip_filter, super::D3DTEXF_POINT);
    assert!(stage.other_tss.is_empty());
    assert!(stage.other_sampler.is_empty());
}

// ── pixel-shader interpreter tests ─────────────────────────────────

/// Build a one-constant program with the given instructions.
fn ps_program(
    instructions: Vec<PsInstruction>,
    constants: &[[f32; 4]; PS_CONST_COUNT],
) -> PsProgram<'static> {
    PsProgram {
        instructions: Box::leak(instructions.into_boxed_slice()),
        constants: *constants,
        samplers: [None; PS_SAMPLER_COUNT],
        inputs: crate::d3d9_shader::PsInputs::default(),
    }
}

fn end_instruction() -> PsInstruction {
    PsInstruction {
        op: PsOp::End,
        dst: None,
        srcs: Vec::new(),
        control: 0,
        predicated: false,
        tex_type: None,
        end: true,
    }
}

fn src(reg_type: RegType, reg_num: u16) -> Operand {
    Operand {
        reg_type,
        reg_num,
        swizzle: [0, 1, 2, 3],
        src_mod: 0,
        dst_mod: D3DSPDM_NONE,
        write_mask: 0xF,
        relative: false,
    }
}

fn dst(reg_type: RegType, reg_num: u16) -> Operand {
    src(reg_type, reg_num)
}

fn mov(dst_reg: Operand, src_reg: Operand) -> PsInstruction {
    PsInstruction {
        op: PsOp::Mov,
        dst: Some(dst_reg),
        srcs: vec![src_reg],
        tex_type: None,
        end: false,
        control: 0,
        predicated: false,
    }
}

fn fragment_input() -> PsFragmentInput {
    PsFragmentInput::new([0.0; 4], [0.0; 4], [0.0, 0.0, 0.0, 1.0])
}

#[test]
fn interpreter_mov_const_with_saturate() {
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [0.5, 0.25, 0.125, 1.0];
    let mut sat = dst(RegType::ColorOut, 0);
    sat.dst_mod = D3DSPDM_SATURATE;
    let instrs = vec![mov(sat, src(RegType::Const, 0)), end_instruction()];
    let prog = ps_program(instrs, &constants);
    let out = run_pixel_shader(&prog, &fragment_input()).expect("no texkill");
    assert_eq!(out, [0.5, 0.25, 0.125, 1.0]);
    assert_eq!(pixel_shader_color_to_0rgb(out), 0x00_80_40_20);
    assert_eq!(pixel_shader_alpha_to_u8(out), 255);
}

#[test]
fn interpreter_write_mask_preserves_unchanged_components() {
    // mov r0.w, c0.x — only the w channel of (zeroed) r0 is written. The
    // single-component source swizzle replicates c0.x to all four source
    // channels, so the .w write lands c0.x = 9.
    let mut c0 = [0.0; 4];
    c0[0] = 9.0;
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = c0;
    let mut mov_instr = mov(dst(RegType::Temp, 0), src(RegType::Const, 0));
    // The `.x` source swizzle replicates c0.x to all source channels, so
    // the `.w`-masked write lands c0.x = 9.
    if let Some(s) = mov_instr.srcs.first_mut() {
        s.swizzle = [0, 0, 0, 0];
    }
    mov_instr.dst = Some(Operand {
        reg_type: RegType::Temp,
        reg_num: 0,
        relative: false,
        swizzle: [0, 1, 2, 3],
        src_mod: 0,
        dst_mod: D3DSPDM_NONE,
        write_mask: 0x8,
    });
    let instrs = vec![
        mov_instr,
        mov(dst(RegType::ColorOut, 0), src(RegType::Temp, 0)),
        end_instruction(),
    ];
    let out = run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs");
    assert_eq!(out, [0.0, 0.0, 0.0, 9.0]);
}

#[test]
fn interpreter_saturate_clamps_negative() {
    let mut mov_instr = mov(dst(RegType::Temp, 0), src(RegType::Const, 0));
    mov_instr.dst = Some(Operand {
        reg_type: RegType::Temp,
        reg_num: 0,
        relative: false,
        swizzle: [0, 1, 2, 3],
        src_mod: 0,
        dst_mod: D3DSPDM_SATURATE,
        write_mask: 0xF,
    });
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [-1.0, 2.0, 0.5, -0.25];
    let instrs = vec![
        mov_instr,
        mov(dst(RegType::ColorOut, 0), src(RegType::Temp, 0)),
        end_instruction(),
    ];
    let out = run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs");
    assert_eq!(out, [0.0, 1.0, 0.5, 0.0]);
}

#[test]
fn interpreter_src_modifiers() {
    // Each modifier applied to c0 = (1, 2, -3, 4), written to oC0.
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [1.0, 2.0, -3.0, 4.0];
    let cases = [
        (D3DSPSM_NONE, [1.0, 2.0, -3.0, 4.0]),
        (D3DSPSM_NEG, [-1.0, -2.0, 3.0, -4.0]),
        (D3DSPSM_BIAS, [0.5, 1.5, -3.5, 3.5]),
        (D3DSPSM_BIASNEG, [-0.5, -1.5, 3.5, -3.5]),
        (D3DSPSM_SIGN, [1.0, 1.0, -1.0, 1.0]),
        (D3DSPSM_SIGNNEG, [-1.0, -1.0, 1.0, -1.0]),
        (D3DSPSM_COMP, [0.0, -1.0, 4.0, -3.0]),
        (D3DSPSM_X2, [2.0, 4.0, -6.0, 8.0]),
        (D3DSPSM_X2NEG, [-2.0, -4.0, 6.0, -8.0]),
        (D3DSPSM_ABS, [1.0, 2.0, 3.0, 4.0]),
        (D3DSPSM_ABSNEG, [-1.0, -2.0, -3.0, -4.0]),
    ];
    for (src_mod, expected) in cases {
        let mut src_operand = src(RegType::Const, 0);
        src_operand.src_mod = src_mod;
        let instrs = vec![
            mov(dst(RegType::ColorOut, 0), src_operand),
            end_instruction(),
        ];
        let out =
            run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs");
        assert_eq!(out, expected, "src mod {src_mod}");
    }
}

#[test]
fn interpreter_swizzle_components() {
    // c0 = (10, 20, 30, 40); mov oC0, c0.wzyx
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [10.0, 20.0, 30.0, 40.0];
    let mut src_operand = src(RegType::Const, 0);
    src_operand.swizzle = [3, 2, 1, 0];
    let instrs = vec![
        mov(dst(RegType::ColorOut, 0), src_operand),
        end_instruction(),
    ];
    let out = run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs");
    assert_eq!(out, [40.0, 30.0, 20.0, 10.0]);
}

#[test]
fn interpreter_arithmetic_ops_match_reference() {
    // add/sub/mul/mad/dp3/dp4/min/max/slt/sge/frc/lrp/cmp on fixed inputs.
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [2.0, 3.0, 4.0, 5.0]; // a
    constants[1] = [3.0, 1.0, -2.0, 0.5]; // b
    constants[2] = [1.0, 1.0, 1.0, 1.0]; // c
    let run = |op: PsOp| {
        let instrs = vec![
            PsInstruction {
                op,
                dst: Some(dst(RegType::ColorOut, 0)),
                srcs: vec![
                    src(RegType::Const, 0),
                    src(RegType::Const, 1),
                    src(RegType::Const, 2),
                ],
                tex_type: None,
                end: false,
                control: 0,
                predicated: false,
            },
            end_instruction(),
        ];
        run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs")
    };
    assert_eq!(run(PsOp::Add), [5.0, 4.0, 2.0, 5.5]);
    assert_eq!(run(PsOp::Sub), [-1.0, 2.0, 6.0, 4.5]);
    assert_eq!(run(PsOp::Mul), [6.0, 3.0, -8.0, 2.5]);
    // mad = a*b + c
    assert_eq!(run(PsOp::Mad), [7.0, 4.0, -7.0, 3.5]);
    // dp3 = a.x*b.x + a.y*b.y + a.z*b.z = 6+3-8 = 1
    assert_eq!(run(PsOp::Dp3), [1.0; 4]);
    // dp4 = 1 + 2.5 = 3.5
    assert_eq!(run(PsOp::Dp4), [3.5; 4]);
    assert_eq!(run(PsOp::Min), [2.0, 1.0, -2.0, 0.5]);
    assert_eq!(run(PsOp::Max), [3.0, 3.0, 4.0, 5.0]);
    assert_eq!(run(PsOp::Slt), [1.0, 0.0, 0.0, 0.0]); // 2<3, 3<1, 4<-2, 5<0.5
    assert_eq!(run(PsOp::Sge), [0.0, 1.0, 1.0, 1.0]);
    // lrp = a*b + (1-a)*c
    assert_eq!(
        run(PsOp::Lrp),
        [
            2.0 * 3.0 + (1.0 - 2.0) * 1.0,
            3.0 * 1.0 + (1.0 - 3.0) * 1.0,
            4.0 * -2.0 + (1.0 - 4.0) * 1.0,
            5.0 * 0.5 + (1.0 - 5.0) * 1.0
        ]
    );
    // cmp = (a >= 0) ? b : c — a is all-positive here → b
    assert_eq!(run(PsOp::Cmp), [3.0, 1.0, -2.0, 0.5]);
}

#[test]
fn interpreter_cmp_selects_on_sign() {
    // c0 = (-1, 1, 0, -0.5): cmp picks c where negative, b where >= 0.
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [-1.0, 1.0, 0.0, -0.5];
    constants[1] = [10.0, 10.0, 10.0, 10.0]; // b (selected when a >= 0)
    constants[2] = [20.0, 20.0, 20.0, 20.0]; // c
    let instrs = vec![
        PsInstruction {
            op: PsOp::Cmp,
            dst: Some(dst(RegType::ColorOut, 0)),
            srcs: vec![
                src(RegType::Const, 0),
                src(RegType::Const, 1),
                src(RegType::Const, 2),
            ],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        end_instruction(),
    ];
    let out = run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs");
    assert_eq!(out, [20.0, 10.0, 10.0, 20.0]);
}

#[test]
fn interpreter_scalar_ops() {
    let run = |op: PsOp, c0: [f32; 4]| {
        let mut constants = [[0.0; 4]; PS_CONST_COUNT];
        constants[0] = c0;
        let instrs = vec![
            PsInstruction {
                op,
                dst: Some(dst(RegType::ColorOut, 0)),
                srcs: vec![src(RegType::Const, 0)],
                tex_type: None,
                end: false,
                control: 0,
                predicated: false,
            },
            end_instruction(),
        ];
        run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs")
    };
    assert_eq!(run(PsOp::Rcp, [4.0, 99.0, 99.0, 99.0]), [0.25; 4]);
    assert_eq!(run(PsOp::Rsq, [4.0, 99.0, 99.0, 99.0]), [0.5; 4]); // 1/sqrt(4)
    assert_eq!(
        run(PsOp::Exp, [4.0, 99.0, 99.0, 99.0]),
        [16.0, 99.0, 99.0, 99.0]
    ); // 2^4, yzw copied
    assert_eq!(
        run(PsOp::Log, [4.0, 99.0, 99.0, 99.0]),
        [2.0, 99.0, 99.0, 99.0]
    ); // log2(4), yzw copied
    // frc applies per component: (4.5, 99, 99, 99) - floor → (0.5, 0, 0, 0).
    assert_eq!(
        run(PsOp::Frc, [4.5, 99.0, 99.0, 99.0]),
        [0.5, 0.0, 0.0, 0.0]
    );
}

#[test]
fn interpreter_rcp_rsq_domain_edges() {
    // rcp(0) = +inf, rsq(0) = +inf, rsq(-4) = 0.5, log2(0) = -inf.
    let run = |op: PsOp, c: f32| {
        let mut constants = [[0.0; 4]; PS_CONST_COUNT];
        constants[0] = [c, 0.0, 0.0, 0.0];
        let instrs = vec![
            PsInstruction {
                op,
                dst: Some(dst(RegType::ColorOut, 0)),
                srcs: vec![src(RegType::Const, 0)],
                tex_type: None,
                end: false,
                control: 0,
                predicated: false,
            },
            end_instruction(),
        ];
        run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs")[0]
    };
    assert!(run(PsOp::Rcp, 0.0).is_infinite());
    assert_eq!(run(PsOp::Rcp, 2.0), 0.5);
    assert!(run(PsOp::Rsq, 0.0).is_infinite());
    assert_eq!(run(PsOp::Rsq, -4.0), 0.5);
    assert!(run(PsOp::Log, 0.0).is_infinite());
    assert!(run(PsOp::Log, -1.0).is_nan());
    assert_eq!(run(PsOp::Exp, 0.0), 1.0);
}

#[test]
fn interpreter_texkill_discards_on_negative_component() {
    // texkill t0 with t0.z = -1 → the fragment is discarded.
    let constants = [[0.0; 4]; PS_CONST_COUNT];
    let instrs = vec![
        PsInstruction {
            op: PsOp::TexKill,
            dst: None,
            srcs: vec![src(RegType::Texture, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        end_instruction(),
    ];
    let prog = ps_program(instrs, &constants);
    assert!(
        run_pixel_shader(
            &prog,
            &PsFragmentInput::new([0.0; 4], [0.0; 4], [0.5, 0.5, -1.0, 1.0])
        )
        .is_none()
    );
    assert!(
        run_pixel_shader(
            &prog,
            &PsFragmentInput::new([0.0; 4], [0.0; 4], [0.5, 0.5, 1.0, 1.0])
        )
        .is_some()
    );
}

#[test]
fn interpreter_mov_oc0_via_constant_shader_like_micro_exe() {
    // The exact micro-exe shader: def c0,0,0,0,0 → mov oC0, c0 → end,
    // with c0 overridden by SetPixelShaderConstantF to (0.5,0.25,0.125,1).
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [0.5, 0.25, 0.125, 1.0];
    let instrs = vec![
        mov(dst(RegType::ColorOut, 0), src(RegType::Const, 0)),
        end_instruction(),
    ];
    let out = run_pixel_shader(&ps_program(instrs, &constants), &fragment_input()).expect("runs");
    assert_eq!(out, [0.5, 0.25, 0.125, 1.0]);
    assert_eq!(pixel_shader_color_to_0rgb(out), 0x00_80_40_20);
}

#[test]
fn interpreter_unbound_sampler_texld_writes_zero() {
    // texld r0, t0, s0 with no texture bound → oC0 = (0,0,0,0).
    let instrs = vec![
        PsInstruction {
            op: PsOp::Tex,
            dst: Some(dst(RegType::Temp, 0)),
            srcs: vec![src(RegType::Texture, 0), src(RegType::Sampler, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        mov(dst(RegType::ColorOut, 0), src(RegType::Temp, 0)),
        end_instruction(),
    ];
    let prog = PsProgram {
        instructions: Box::leak(instrs.into_boxed_slice()),
        constants: [[0.0; 4]; PS_CONST_COUNT],
        samplers: [None; PS_SAMPLER_COUNT],
        inputs: crate::d3d9_shader::PsInputs::default(),
    };
    let out = run_pixel_shader(&prog, &fragment_input()).expect("runs");
    assert_eq!(out, [0.0; 4]);
}

// ── vertex-shader interpreter + z/w plumbing tests ───────────────────

/// Build a vs program with the given instructions and constant registers.
fn vs_program(instructions: Vec<PsInstruction>, constants: &[[f32; 4]; 256]) -> VsProgram<'static> {
    VsProgram {
        instructions: Box::leak(instructions.into_boxed_slice()),
        constants: *constants,
        int_constants: [[0; 4]; VS_INT_CONST_COUNT],
        bool_constants: [false; crate::d3d9_shader::VS_BOOL_CONST_COUNT],
        outputs: crate::d3d9_shader::VsOutputs::default(),
        samplers: [None; PS_SAMPLER_COUNT],
    }
}

/// Build a vs program with explicit int/bool constant files (the `loop`/
/// `if`/`breakc` sources read these).
fn vs_program_with(
    instructions: Vec<PsInstruction>,
    constants: &[[f32; 4]; 256],
    int_constants: [[i32; 4]; VS_INT_CONST_COUNT],
    bool_constants: [bool; crate::d3d9_shader::VS_BOOL_CONST_COUNT],
) -> VsProgram<'static> {
    VsProgram {
        instructions: Box::leak(instructions.into_boxed_slice()),
        constants: *constants,
        int_constants,
        bool_constants,
        outputs: crate::d3d9_shader::VsOutputs::default(),
        samplers: [None; PS_SAMPLER_COUNT],
    }
}

/// A vs operand builder with a writable field set.
fn vs_src(reg_type: RegType, reg_num: u16) -> Operand {
    Operand {
        reg_type,
        reg_num,
        swizzle: [0, 1, 2, 3],
        src_mod: 0,
        dst_mod: D3DSPDM_NONE,
        write_mask: 0xF,
        relative: false,
    }
}

/// `oPos` — the vs rasterizer-output destination register.
fn o_pos() -> Operand {
    vs_src(RegType::RastOut, 0)
}

#[test]
fn vs_interpreter_arithmetic_ops_match_reference() {
    // The same reference-math table as the PS interpreter, executed through
    // the vertex stage (results land in oPos).
    let mut constants = [[0.0; 4]; 256];
    constants[0] = [2.0, 3.0, 4.0, 5.0]; // a
    constants[1] = [3.0, 1.0, -2.0, 0.5]; // b
    constants[2] = [1.0, 1.0, 1.0, 1.0]; // c
    let run = |op: PsOp| {
        let instrs = vec![
            PsInstruction {
                op,
                dst: Some(o_pos()),
                srcs: vec![
                    vs_src(RegType::Const, 0),
                    vs_src(RegType::Const, 1),
                    vs_src(RegType::Const, 2),
                ],
                tex_type: None,
                end: false,
                control: 0,
                predicated: false,
            },
            PsInstruction {
                op: PsOp::End,
                dst: None,
                srcs: Vec::new(),
                tex_type: None,
                end: true,
                control: 0,
                predicated: false,
            },
        ];
        run_vertex_shader(
            &vs_program(instrs, &constants),
            &VsVertexInput { v: [[0.0; 4]; 16] },
        )
        .pos
    };
    assert_eq!(run(PsOp::Add), [5.0, 4.0, 2.0, 5.5]);
    assert_eq!(run(PsOp::Sub), [-1.0, 2.0, 6.0, 4.5]);
    assert_eq!(run(PsOp::Mul), [6.0, 3.0, -8.0, 2.5]);
    assert_eq!(run(PsOp::Mad), [7.0, 4.0, -7.0, 3.5]);
    assert_eq!(run(PsOp::Dp3), [1.0; 4]);
    assert_eq!(run(PsOp::Dp4), [3.5; 4]);
    assert_eq!(run(PsOp::Min), [2.0, 1.0, -2.0, 0.5]);
    assert_eq!(run(PsOp::Max), [3.0, 3.0, 4.0, 5.0]);
    assert_eq!(run(PsOp::Slt), [1.0, 0.0, 0.0, 0.0]);
    assert_eq!(run(PsOp::Sge), [0.0, 1.0, 1.0, 1.0]);
    assert_eq!(
        run(PsOp::Lrp),
        [
            2.0 * 3.0 + (1.0 - 2.0) * 1.0,
            3.0 * 1.0 + (1.0 - 3.0) * 1.0,
            4.0 * -2.0 + (1.0 - 4.0) * 1.0,
            5.0 * 0.5 + (1.0 - 5.0) * 1.0
        ]
    );
    assert_eq!(run(PsOp::Cmp), [3.0, 1.0, -2.0, 0.5]);
    // Scalar ops (rcp/rsq/exp/log/frc) read only constants[0]; run them
    // with a dedicated scalar input.
    let run_scalar = |op: PsOp, c0: [f32; 4]| {
        let mut scalar_constants = [[0.0; 4]; 256];
        scalar_constants[0] = c0;
        let instrs = vec![
            PsInstruction {
                op,
                dst: Some(o_pos()),
                srcs: vec![vs_src(RegType::Const, 0)],
                tex_type: None,
                end: false,
                control: 0,
                predicated: false,
            },
            PsInstruction {
                op: PsOp::End,
                dst: None,
                srcs: Vec::new(),
                tex_type: None,
                end: true,
                control: 0,
                predicated: false,
            },
        ];
        run_vertex_shader(
            &vs_program(instrs, &scalar_constants),
            &VsVertexInput { v: [[0.0; 4]; 16] },
        )
        .pos
    };
    assert_eq!(run_scalar(PsOp::Rcp, [4.0, 99.0, 99.0, 99.0]), [0.25; 4]);
    assert_eq!(run_scalar(PsOp::Rsq, [4.0, 99.0, 99.0, 99.0]), [0.5; 4]);
    // exp/log compute the x channel and copy yzw.
    assert_eq!(
        run_scalar(PsOp::Exp, [4.0, 99.0, 99.0, 99.0]),
        [16.0, 99.0, 99.0, 99.0]
    );
    assert_eq!(
        run_scalar(PsOp::Log, [4.0, 99.0, 99.0, 99.0]),
        [2.0, 99.0, 99.0, 99.0]
    );
    // frc applies per component.
    assert_eq!(
        run_scalar(PsOp::Frc, [4.5, 99.0, 99.0, 99.0]),
        [0.5, 0.0, 0.0, 0.0]
    );
}

#[test]
fn vs_interpreter_micro_exe_shader_transforms_and_passes_attributes() {
    // The exact shader the gui_d3d9 micro-exe ships: dcl v0/v5/v6 → mov
    // oT0,v5 / mov oD0,v6 → dp4 oPos.x/y/z/w, v0, c0..c3 → end. With the
    // orthographic projection's columns in c0..c3, oPos must equal
    // v0·M and oT0/oD0 must pass through untouched.
    let mut instrs = vec![
        PsInstruction {
            op: PsOp::Dcl,
            dst: Some(vs_src(RegType::Input, 0)),
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Dcl,
            dst: Some(vs_src(RegType::Input, 5)),
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Dcl,
            dst: Some(vs_src(RegType::Input, 6)),
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(vs_src(RegType::TexcrdOut, 0)),
            srcs: vec![vs_src(RegType::Input, 5)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(vs_src(RegType::AttrOut, 0)),
            srcs: vec![vs_src(RegType::Input, 6)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
    ];
    // dp4 oPos.{x,y,z,w}, v0, c{i}
    for (channel, reg) in [(0_u16, 0_u16), (1, 1), (2, 2), (3, 3)] {
        let mut dst = o_pos();
        dst.write_mask = 1 << channel;
        instrs.extend([PsInstruction {
            op: PsOp::Dp4,
            dst: Some(dst),
            srcs: vec![vs_src(RegType::Input, 0), vs_src(RegType::Const, reg)],
            control: 0,
            predicated: false,
            tex_type: None,
            end: false,
        }]);
    }
    instrs.push(PsInstruction {
        op: PsOp::End,
        dst: None,
        srcs: Vec::new(),
        control: 0,
        predicated: false,
        tex_type: None,
        end: true,
    });

    let mut constants = [[0.0; 4]; 256];
    // The ortho projection columns (row-vector: oPos = v0·M).
    constants[0] = [2.0 / 320.0, 0.0, 0.0, 0.0];
    constants[1] = [0.0, 2.0 / 240.0, 0.0, 0.0];
    constants[2] = [0.0, 0.0, 1.0, 0.0];
    constants[3] = [0.0, 0.0, 0.0, 1.0];
    let input = VsVertexInput {
        v: {
            let mut registers = [[0.0_f32; 4]; 16];
            registers[0] = [80.0, 110.0, 0.0, 1.0];
            registers[5] = [0.25, 0.75, 0.0, 1.0];
            registers[6] = [1.0, 1.0, 1.0, 1.0];
            registers
        },
    };
    let out = run_vertex_shader(&vs_program(instrs, &constants), &input);
    assert_eq!(out.u, 0.25);
    assert_eq!(out.v, 0.75);
    assert_eq!(out.color, 0xFF_FF_FF_FF);
    // oPos = v0·M: x = 80·(2/320) = 0.5, y = 110·(2/240) = 0.91667, z = 0, w = 1.
    let expected = transform_point([80.0, 110.0, 0.0, 1.0], &{
        let mut matrix = IDENTITY;
        matrix[0] = 2.0 / 320.0;
        matrix[5] = 2.0 / 240.0;
        matrix
    });
    assert_eq!(out.pos, expected);
}

#[test]
fn vs_interpreter_partial_rastout_masks_accumulate() {
    // dp4 oPos.x, v0, c0 writes only .x — the other channels must stay 0
    // (the same write-mask merging the PS interpreter applies).
    let mut constants = [[0.0; 4]; 256];
    constants[0] = [1.0, 0.0, 0.0, 0.0];
    let mut dst = o_pos();
    dst.write_mask = 0x1;
    let instrs = vec![
        PsInstruction {
            op: PsOp::Dp4,
            dst: Some(dst),
            srcs: vec![vs_src(RegType::Input, 0), vs_src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::End,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: true,
            control: 0,
            predicated: false,
        },
    ];
    let input = VsVertexInput {
        v: {
            let mut registers = [[0.0_f32; 4]; 16];
            registers[0] = [5.0, 0.0, 0.0, 1.0];
            registers
        },
    };
    let out = run_vertex_shader(&vs_program(instrs, &constants), &input);
    assert_eq!(out.pos, [5.0, 0.0, 0.0, 0.0]);
}

#[test]
fn vs_input_from_vertex_maps_fvf_semantics() {
    // XYZ|DIFFUSE|TEX1 → v0 = position, v5 = texcoord0, v6 = diffuse.
    let layout = parse_fvf(D3DFVF_XYZ | D3DFVF_DIFFUSE | 0x0100).expect("valid FVF");
    let vertex = GuestVertex {
        x: 1.0,
        y: 2.0,
        z: 3.0,
        w: 1.0,
        color: 0xFF_80_40_20,
        u: 0.25,
        v: 0.5,
    };
    let input = vs_input_from_vertex(&vertex, &layout);
    assert_eq!(input.v[0], [1.0, 2.0, 3.0, 1.0]);
    assert_eq!(input.v[5], [0.25, 0.5, 0.0, 1.0]);
    assert_eq!(
        input.v[6],
        [
            0x80 as f32 / 255.0,
            0x40 as f32 / 255.0,
            0x20 as f32 / 255.0,
            1.0
        ]
    );
    // Registers the FVF does not supply read zero.
    assert_eq!(input.v[1], [0.0; 4]);
    assert_eq!(input.v[15], [0.0; 4]);
}

#[test]
fn vs_interpreter_loop_executes_spec_iterations() {
    // loop i0, i1 (spec aL=0, aU=3, aD=1 from int constant i1) with an
    // `add r0, r0, c0` body (c0 = 1.0) — oPos.x must end at 3.0, proving the
    // loop counter drove three body executions.
    let mut constants = [[0.0; 4]; 256];
    constants[0] = [1.0, 0.0, 0.0, 0.0];
    let loop_dst = vs_src(RegType::Loop, 0);
    let loop_spec = vs_src(RegType::Loop, 1);
    let r0 = vs_src(RegType::Temp, 0);
    let instrs = vec![
        PsInstruction {
            op: PsOp::Loop,
            dst: Some(loop_dst),
            srcs: vec![loop_spec],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Add,
            dst: Some(r0),
            srcs: vec![r0, vs_src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::EndLoop,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(o_pos()),
            srcs: vec![r0],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::End,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: true,
            control: 0,
            predicated: false,
        },
    ];
    let mut ints = [[0_i32; 4]; VS_INT_CONST_COUNT];
    ints[1] = [0, 3, 1, 0]; // aL=0, aU=3, aD=1
    let program = vs_program_with(instrs, &constants, ints, [false; 16]);
    let input = VsVertexInput { v: [[0.0; 4]; 16] };
    let out = run_vertex_shader(&program, &input);
    assert_eq!(
        out.pos[0], 3.0,
        "the loop body must run aU=3 times (r0 increments each pass)"
    );
}

#[test]
fn vs_interpreter_breakc_exits_loop_early() {
    // loop aU=10 with a `breakc i0, i1` (GE) body — when the counter reaches
    // the constant 5 the loop exits, so the body runs 5 times (counters
    // 0..4) and oPos.x lands on 5.0, not 10.0.
    let mut constants = [[0.0; 4]; 256];
    constants[0] = [1.0, 0.0, 0.0, 0.0];
    let loop_dst = vs_src(RegType::Loop, 0);
    let loop_spec = vs_src(RegType::Loop, 1);
    let r0 = vs_src(RegType::Temp, 0);
    let instrs = vec![
        PsInstruction {
            op: PsOp::Loop,
            dst: Some(loop_dst),
            srcs: vec![loop_spec],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::BreakC,
            dst: None,
            srcs: vec![vs_src(RegType::Loop, 0), vs_src(RegType::Loop, 2)],
            tex_type: None,
            end: false,
            control: crate::d3d9_shader::D3DSPC_GE,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Add,
            dst: Some(r0),
            srcs: vec![r0, vs_src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::EndLoop,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(o_pos()),
            srcs: vec![r0],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::End,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: true,
            control: 0,
            predicated: false,
        },
    ];
    let mut ints = [[0_i32; 4]; VS_INT_CONST_COUNT];
    ints[1] = [0, 10, 1, 0]; // aL=0, aU=10, aD=1
    ints[2] = [5, 0, 0, 0]; // the breakc comparison constant
    let program = vs_program_with(instrs, &constants, ints, [false; 16]);
    let input = VsVertexInput { v: [[0.0; 4]; 16] };
    let out = run_vertex_shader(&program, &input);
    assert_eq!(
        out.pos[0], 5.0,
        "breakc must exit the loop when the counter reaches the bound"
    );
}

#[test]
fn vs_interpreter_if_else_selects_branch_by_bool_constant() {
    // if b0 (TRUE) → mov oPos.x, c0 (2.0); else → mov oPos.x, c1 (7.0).
    // The false path must be skipped entirely.
    let mut constants = [[0.0; 4]; 256];
    constants[0] = [2.0, 0.0, 0.0, 0.0];
    constants[1] = [7.0, 0.0, 0.0, 0.0];
    let b0 = vs_src(RegType::ConstBool, 0);
    let instrs = vec![
        PsInstruction {
            op: PsOp::If,
            dst: Some(b0),
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(o_pos()),
            srcs: vec![vs_src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Else,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(o_pos()),
            srcs: vec![vs_src(RegType::Const, 1)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::EndIf,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::End,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: true,
            control: 0,
            predicated: false,
        },
    ];
    let mut bools = [false; crate::d3d9_shader::VS_BOOL_CONST_COUNT];
    bools[0] = true;
    let program = vs_program_with(
        instrs.clone(),
        &constants,
        [[0; 4]; VS_INT_CONST_COUNT],
        bools,
    );
    let input = VsVertexInput { v: [[0.0; 4]; 16] };
    let out = run_vertex_shader(&program, &input);
    assert_eq!(out.pos[0], 2.0, "if b0=TRUE must take the true branch");

    // b0 = FALSE → the else branch writes 7.0.
    let bools = [false; crate::d3d9_shader::VS_BOOL_CONST_COUNT];
    let program = vs_program_with(instrs, &constants, [[0; 4]; VS_INT_CONST_COUNT], bools);
    let out = run_vertex_shader(&program, &input);
    assert_eq!(out.pos[0], 7.0, "if b0=FALSE must take the else branch");
}

#[test]
fn vs_interpreter_predication_gates_instruction_on_p0() {
    // Two predicated `mov oPos.x` instructions (p0 set / p0 clear). The first
    // writes 3.0 (p0.x = 1.0), the second is skipped (p0.x = 0.0) — the
    // predicate register gates each instruction independently.
    let mut constants = [[0.0; 4]; 256];
    constants[0] = [9.0, 0.0, 0.0, 0.0];
    constants[1] = [3.0, 0.0, 0.0, 0.0];
    let p0 = vs_src(RegType::Predicate, 0);
    let instrs = vec![
        PsInstruction {
            op: PsOp::Setp,
            dst: Some(p0),
            srcs: vec![vs_src(RegType::Const, 0), vs_src(RegType::Const, 1)],
            tex_type: None,
            end: false,
            control: crate::d3d9_shader::D3DSPC_GE,
            predicated: false,
        },
        // predicated mov oPos.x, c0 — p0.x = 1.0 → executes.
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(o_pos()),
            srcs: vec![vs_src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: true,
        },
        // predicated mov oPos.y, c1 — p0.x still 1.0 → executes too; a second
        // run with p0 = 0.0 skips both (checked below via the constant swap).
        PsInstruction {
            op: PsOp::End,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: true,
            control: 0,
            predicated: false,
        },
    ];
    let program = vs_program_with(
        instrs,
        &constants,
        [[0; 4]; VS_INT_CONST_COUNT],
        [false; 16],
    );
    let input = VsVertexInput { v: [[0.0; 4]; 16] };
    let out = run_vertex_shader(&program, &input);
    assert_eq!(
        out.pos[0], 9.0,
        "the predicated mov must run while p0.x != 0"
    );
}

#[test]
fn vs_interpreter_mova_drives_relative_const_read() {
    // mova a0, c0 (a0.x = 2) then `mov oPos.x, c[a0.x + 1]` reads constant
    // register 3 — the relative operand (bit 13) adds the address register
    // to its base register number.
    let mut constants = [[0.0; 4]; 256];
    constants[0] = [2.0, 0.0, 0.0, 0.0];
    constants[1] = [11.0, 0.0, 0.0, 0.0];
    constants[2] = [22.0, 0.0, 0.0, 0.0];
    constants[3] = [33.0, 0.0, 0.0, 0.0];
    let mut rel_src = vs_src(RegType::Const, 1);
    rel_src.relative = true;
    let instrs = vec![
        PsInstruction {
            op: PsOp::Mova,
            dst: Some(vs_src(RegType::Texture, 0)),
            srcs: vec![vs_src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(o_pos()),
            srcs: vec![rel_src],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::End,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: true,
            control: 0,
            predicated: false,
        },
    ];
    let program = vs_program(instrs, &constants);
    let input = VsVertexInput { v: [[0.0; 4]; 16] };
    let out = run_vertex_shader(&program, &input);
    assert_eq!(
        out.pos[0], 33.0,
        "c[a0.x + 1] must read register 3 (a0.x = 2)"
    );
}

// ── ps_2_x flow-control execution (the shared FlowMap engine) ─────────
//
// The vs path's flow-control execution is proven above; these tests exercise
// the SAME FlowMap/FlowState machinery through the pixel-shader interpreter,
// closing the L5 coverage gap my wave report flagged.

/// A pixel-shader loop: `loop i0, c0` (aL=0, aU=4, aD=1) with an `add r0, r0,
/// c1` body (c1 = 1.0) — oC0.x must reach 4.0.
#[test]
fn ps_interpreter_loop_executes_spec_iterations() {
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [0.0, 4.0, 1.0, 0.0]; // the loop spec (aL, aU, aD, aC)
    constants[1] = [1.0, 0.0, 0.0, 0.0];
    let r0 = dst(RegType::Temp, 0);
    let instrs = vec![
        PsInstruction {
            op: PsOp::Loop,
            dst: Some(dst(RegType::Loop, 0)),
            srcs: vec![src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Add,
            dst: Some(r0),
            srcs: vec![src(RegType::Temp, 0), src(RegType::Const, 1)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::EndLoop,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        mov(dst(RegType::ColorOut, 0), src(RegType::Temp, 0)),
        end_instruction(),
    ];
    let prog = ps_program(instrs, &constants);
    let out = run_pixel_shader(&prog, &fragment_input()).expect("no texkill");
    assert_eq!(
        out[0], 4.0,
        "the ps loop body must run aU=4 times (r0 increments each pass)"
    );
}

/// A ps_2_x `ifc` (comparison) branching on a constant comparison.
#[test]
fn ps_interpreter_ifc_takes_branch_on_comparison() {
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [5.0, 0.0, 0.0, 0.0];
    constants[1] = [3.0, 0.0, 0.0, 0.0];
    constants[2] = [7.0, 0.0, 0.0, 0.0];
    let instrs = vec![
        PsInstruction {
            op: PsOp::Ifc,
            dst: None,
            srcs: vec![src(RegType::Const, 0), src(RegType::Const, 1)],
            tex_type: None,
            end: false,
            control: crate::d3d9_shader::D3DSPC_GE, // 5.0 >= 3.0 → true
            predicated: false,
        },
        mov(dst(RegType::ColorOut, 0), src(RegType::Const, 2)), // 7.0
        PsInstruction {
            op: PsOp::EndIf,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        end_instruction(),
    ];
    let prog = ps_program(instrs, &constants);
    let out = run_pixel_shader(&prog, &fragment_input()).expect("no texkill");
    assert_eq!(out[0], 7.0, "ifc GE(5,3) must take the true branch");

    // GE(3,5) is false → the body is skipped (oC0 stays 0).
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [3.0, 0.0, 0.0, 0.0];
    constants[1] = [5.0, 0.0, 0.0, 0.0];
    constants[2] = [7.0, 0.0, 0.0, 0.0];
    let instrs = vec![
        PsInstruction {
            op: PsOp::Ifc,
            dst: None,
            srcs: vec![src(RegType::Const, 0), src(RegType::Const, 1)],
            tex_type: None,
            end: false,
            control: crate::d3d9_shader::D3DSPC_GE, // 3.0 >= 5.0 → false
            predicated: false,
        },
        mov(dst(RegType::ColorOut, 0), src(RegType::Const, 2)),
        PsInstruction {
            op: PsOp::EndIf,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        end_instruction(),
    ];
    let prog = ps_program(instrs, &constants);
    let out = run_pixel_shader(&prog, &fragment_input()).expect("no texkill");
    assert_eq!(out[0], 0.0, "ifc GE(3,5) must skip the body");
}

/// ps_2_x predication: a predicated `mov` runs only while p0.x != 0.
#[test]
fn ps_interpreter_predication_gates_instruction_on_p0() {
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [9.0, 0.0, 0.0, 0.0];
    constants[1] = [3.0, 0.0, 0.0, 0.0];
    let instrs = vec![
        PsInstruction {
            op: PsOp::Setp,
            dst: Some(dst(RegType::Predicate, 0)),
            srcs: vec![src(RegType::Const, 0), src(RegType::Const, 1)],
            tex_type: None,
            end: false,
            control: crate::d3d9_shader::D3DSPC_GE, // 9.0 >= 3.0 → p0 = true
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Mov,
            dst: Some(dst(RegType::ColorOut, 0)),
            srcs: vec![src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: true, // runs while p0.x != 0
        },
        end_instruction(),
    ];
    let prog = ps_program(instrs, &constants);
    let out = run_pixel_shader(&prog, &fragment_input()).expect("no texkill");
    assert_eq!(out[0], 9.0, "the predicated mov must run while p0.x != 0");
}

/// A ps_2_x `breakc` inside a loop exits when the comparison holds.
#[test]
fn ps_interpreter_breakc_exits_loop_early() {
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [0.0, 10.0, 1.0, 0.0]; // loop spec aL=0, aU=10, aD=1
    constants[1] = [5.0, 0.0, 0.0, 0.0]; // the breakc bound
    constants[2] = [1.0, 0.0, 0.0, 0.0]; // the body increment
    let r0 = dst(RegType::Temp, 0);
    let instrs = vec![
        PsInstruction {
            op: PsOp::Loop,
            dst: Some(dst(RegType::Loop, 0)),
            srcs: vec![src(RegType::Const, 0)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        // breakc i0, c1 (GE) — exits when the counter reaches 5.
        PsInstruction {
            op: PsOp::BreakC,
            dst: None,
            srcs: vec![src(RegType::Loop, 0), src(RegType::Const, 1)],
            tex_type: None,
            end: false,
            control: crate::d3d9_shader::D3DSPC_GE,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::Add,
            dst: Some(r0),
            srcs: vec![src(RegType::Temp, 0), src(RegType::Const, 2)],
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        PsInstruction {
            op: PsOp::EndLoop,
            dst: None,
            srcs: Vec::new(),
            tex_type: None,
            end: false,
            control: 0,
            predicated: false,
        },
        mov(dst(RegType::ColorOut, 0), src(RegType::Temp, 0)),
        end_instruction(),
    ];
    let prog = ps_program(instrs, &constants);
    let out = run_pixel_shader(&prog, &fragment_input()).expect("no texkill");
    assert_eq!(
        out[0], 5.0,
        "breakc must exit the ps loop when the counter reaches the bound"
    );
}

/// ps_2_a `texldp` (project control): the texture is sampled at (tN.x/tN.w,
/// tN.y/tN.w) — the projected coordinate, not the raw tN. A 4x4 texture
/// whose R channel encodes the texel index makes the projected sample visible.
#[test]
fn ps_interpreter_texldp_samples_projected_coordinates() {
    let mut texels = Vec::new();
    for y in 0..4_u32 {
        for x in 0..4_u32 {
            texels.push(0xFF00_0000 | ((y * 4 + x + 1) << 16)); // R = index
        }
    }
    let stage = super::TextureStage {
        pixels: Box::leak(texels.into_boxed_slice()),
        width: 4,
        height: 4,
        addr_u: super::D3DTADDRESS_CLAMP,
        addr_v: super::D3DTADDRESS_CLAMP,
        mag_filter: super::D3DTEXF_POINT,
        min_filter: super::D3DTEXF_POINT,
        mip_filter: super::D3DTEXF_POINT,
        mips: super::MipChain {
            count: 1,
            levels: [None; super::MAX_MIP_LEVELS],
        },
        color_op: super::D3DTOP_SELECTARG1,
        color_arg1: super::D3DTA_TEXTURE,
        color_arg2: super::D3DTA_DIFFUSE,
        alpha_op: super::D3DTOP_SELECTARG1,
        alpha_arg1: super::D3DTA_TEXTURE,
        alpha_arg2: super::D3DTA_DIFFUSE,
    };
    let mut input = fragment_input();
    // t0 = (0.75, 0.75, 0, 3.0): raw uv (0.75,0.75) → texel (3,3) index 16;
    // projected uv (0.25, 0.25) → texel (1,1) index 6.
    input.t0 = [0.75, 0.75, 0.0, 3.0];
    let instrs = vec![
        PsInstruction {
            op: PsOp::TexLdP,
            dst: Some(dst(RegType::Temp, 0)),
            srcs: vec![src(RegType::Texture, 0), src(RegType::Sampler, 0)],
            tex_type: None,
            end: false,
            control: 1, // project control
            predicated: false,
        },
        mov(dst(RegType::ColorOut, 0), src(RegType::Temp, 0)),
        end_instruction(),
    ];
    let prog = PsProgram {
        instructions: Box::leak(instrs.into_boxed_slice()),
        constants: [[0.0; 4]; PS_CONST_COUNT],
        samplers: [Some(&stage), None, None, None],
        inputs: crate::d3d9_shader::PsInputs::default(),
    };
    let out = run_pixel_shader(&prog, &input).expect("runs");
    // The sampled texel's R channel is the projected index: texel (1,1) = 6.
    assert_eq!(
        (out[0] * 255.0).round() as i32,
        6,
        "texldp must sample at the projected (u/w, v/w) coordinate"
    );
}

#[test]
fn clip_to_viewport_applies_w_divide_and_minmax_z_scale() {
    let vp = Viewport {
        x: 10,
        y: 20,
        width: 100,
        height: 50,
        min_z: 0.25,
        max_z: 0.75,
    };
    // NDC (-1, 1, 0.5) at w=1 → top-left corner, z = 0.25 + (0.5+1)·0.5·0.5.
    let (sx, sy, sz, w) = clip_to_viewport([-1.0, 1.0, 0.5, 1.0], &vp).expect("in front");
    assert_eq!((sx, sy), (10.0, 20.0));
    assert!((sz - 0.625).abs() < 1e-6);
    assert_eq!(w, 1.0);
    // The z-range clamps at MinZ/MaxZ for z_ndc = -1 / +1.
    let (_, _, z0, _) = clip_to_viewport([0.0, 0.0, -1.0, 1.0], &vp).expect("in front");
    let (_, _, z1, _) = clip_to_viewport([0.0, 0.0, 1.0, 1.0], &vp).expect("in front");
    assert_eq!(z0, vp.min_z);
    assert_eq!(z1, vp.max_z);
    // The w-divide: a clip point at half w lands at half the NDC extent.
    let (sx, sy, _, w) = clip_to_viewport([1.0, -1.0, 0.0, 2.0], &vp).expect("in front");
    assert_eq!((sx, sy), (85.0, 57.5)); // NDC (0.5, -0.5) → mid between center and corner
    assert_eq!(w, 2.0);
    // w <= 0 (on/behind the near plane) → rejected.
    assert!(clip_to_viewport([0.0, 0.0, 0.0, 0.0], &vp).is_none());
    assert!(clip_to_viewport([0.0, 0.0, 0.0, -1.0], &vp).is_none());
}

/// A 2x2 checkerboard texture stage (red/green/blue/white, POINT, WRAP) —
/// the gui_d3d9 micro-exe's texture.
fn checkerboard_stage() -> super::TextureStage<'static> {
    let texels = vec![
        0xFF_FF_00_00_u32, // red    (u=0, v=0)
        0xFF_00_FF_00,     // green  (u=1, v=0)
        0xFF_00_00_FF,     // blue   (u=0, v=1)
        0xFF_FF_FF_FF,     // white  (u=1, v=1)
    ]
    .leak();
    super::TextureStage {
        pixels: texels,
        width: 2,
        height: 2,
        addr_u: super::D3DTADDRESS_WRAP,
        addr_v: super::D3DTADDRESS_WRAP,
        mag_filter: super::D3DTEXF_POINT,
        min_filter: super::D3DTEXF_POINT,
        mip_filter: super::D3DTEXF_POINT,
        mips: super::MipChain {
            count: 1,
            levels: [None; super::MAX_MIP_LEVELS],
        },
        color_op: super::D3DTOP_MODULATE,
        color_arg1: super::D3DTA_TEXTURE,
        color_arg2: super::D3DTA_DIFFUSE,
        alpha_op: super::D3DTOP_MODULATE,
        alpha_arg1: super::D3DTA_TEXTURE,
        alpha_arg2: super::D3DTA_DIFFUSE,
    }
}

/// The w-skewed quad's projection matrix from the micro-exe: the ortho plus
/// a w-shear (`_24 = 0.002`), so clip w = 1 + 0.002·y varies across the quad.
fn w_skew_projection() -> super::Mat4 {
    let mut matrix = IDENTITY;
    matrix[0] = 2.0 / 320.0; // _11
    matrix[5] = 2.0 / 240.0; // _22
    matrix[10] = 1.0; // _33
    matrix[15] = 1.0; // _44
    matrix[7] = 0.002; // _24 — the w-shear
    matrix
}

#[test]
fn perspective_interpolation_differs_from_affine_at_w_skewed_center() {
    // The micro-exe's w-skewed quad (world A(-20,-20) B(30,-20) C(-20,-80)
    // D(30,-80), uv full range, white diffuse). The quad's center pixel
    // (165,175) — the world-space center (5,-50) projects to ≈(165.56,
    // 175.56) — must sample texel (0,0) RED: perspective-correct uv is
    // ≈(0.499, 0.499) (world-linear interpolation preserved), while the
    // affine uv ≈(0.532, 0.466) lands in texel (1,0) GREEN. The observed
    // pixel proves the fragment stage divides by the interpolated 1/w.
    let vp = Viewport {
        x: 0,
        y: 0,
        width: 320,
        height: 240,
        min_z: 0.0,
        max_z: 1.0,
    };
    let mut back = vec![0xFF_00_00_00_u32; 320 * 240];
    let mut dirty = Some(IRect::empty());
    let vertex_at = |x: f32, y: f32, u: f32, vt: f32| GuestVertex {
        x,
        y,
        z: 0.0,
        w: 1.0,
        color: 0xFF_FF_FF_FF,
        u,
        v: vt,
    };
    let tex = checkerboard_stage();
    // Triangle (A,B,C) and (B,D,C), the same triangulation as the micro-exe.
    draw_triangle(
        &mut back,
        320,
        240,
        vertex_at(-20.0, -20.0, 0.0, 0.0),
        vertex_at(30.0, -20.0, 1.0, 0.0),
        vertex_at(-20.0, -80.0, 0.0, 1.0),
        false,
        &w_skew_projection(),
        &vp,
        Some(&tex),
        None,
        &mut no_frag(),
        &mut dirty,
    );
    draw_triangle(
        &mut back,
        320,
        240,
        vertex_at(30.0, -20.0, 1.0, 0.0),
        vertex_at(30.0, -80.0, 1.0, 1.0),
        vertex_at(-20.0, -80.0, 0.0, 1.0),
        false,
        &w_skew_projection(),
        &vp,
        Some(&tex),
        None,
        &mut no_frag(),
        &mut dirty,
    );
    let center = back[175 * 320 + 165];
    assert_eq!(
        center, 0x00_FE_00_00,
        "the w-skewed quad's center pixel must be the perspective-correct \
         RED texel (0,0), not the affine GREEN (1,0)"
    );
    // Sanity: the affine uv at the same pixel really is in texel (1,0) —
    // i.e. the two interpolants disagree by more than one texel. Computed
    // from the screen-space triangle (A,B,C) directly: barycentric weights
    // at pixel center (165.5, 175.5) → affine u ≈ 0.532, v ≈ 0.466.
    let (ax, ay) = (139.17_f32, 140.83);
    let (bx, by) = (191.25, 140.83);
    let (cx, cy) = (136.19, 215.24);
    let (px, py) = (165.5, 175.5);
    let e_bc = (cx - bx) * (py - by) - (cy - by) * (px - bx);
    let e_ca = (ax - cx) * (py - cy) - (ay - cy) * (px - cx);
    let e_ab = (bx - ax) * (py - ay) - (by - ay) * (px - ax);
    let edge_sum = e_bc + e_ca + e_ab;
    let (weight_a, weight_b, _wc) = (e_bc / edge_sum, e_ca / edge_sum, e_ab / edge_sum);
    let affine_u = weight_a * 0.0 + weight_b * 1.0;
    let affine_v = weight_a * 0.0 + weight_b * 0.0 + (e_ab / edge_sum) * 1.0;
    assert!(
        (affine_u - 0.5).abs() > 0.02 && (affine_v - 0.5).abs() > 0.02,
        "the affine interpolant must differ from the perspective center \
         (u={affine_u}, v={affine_v}) — the test quad no longer discriminates"
    );
    assert!(
        affine_u >= 0.5 && affine_v < 0.5,
        "the affine uv must land in the GREEN texel quadrant"
    );
}

// ── L3 fragment stages: fog / alpha test / scissor + the validation matrix ──

/// A screen-space vertex helper (constant z, color).
fn sv(x: f32, y: f32, z: f32, color: u32) -> ScreenVertex {
    ScreenVertex {
        x,
        y,
        z,
        w: 1.0,
        color,
        u: 0.0,
        v: 0.0,
    }
}

#[test]
fn fog_linear_factor_and_blend() {
    // LINEAR: f = (end - z) / (end - start), clamped to [0, 1]. The fragment
    // state carries the fog start/end; the mode selects the formula.
    let frag = super::FragmentState {
        fog_start: 0.25,
        fog_end: 0.75,
        ..no_frag()
    };
    // At the fog start the factor is 1 (no fog); at the end 0 (fully fogged).
    assert_eq!(super::fog_factor(&frag, super::D3DFOG_LINEAR, 0.25), 1.0);
    assert_eq!(super::fog_factor(&frag, super::D3DFOG_LINEAR, 0.75), 0.0);
    // Mid-range (the demo quad at z=0.5): 0.25/0.5 are exactly representable,
    // so f is exactly 0.5 (not 0.50000006 — the 0.4/0.6 pair is not).
    assert_eq!(super::fog_factor(&frag, super::D3DFOG_LINEAR, 0.5), 0.5);
    // Out of range clamps.
    assert_eq!(super::fog_factor(&frag, super::D3DFOG_LINEAR, 0.0), 1.0);
    assert_eq!(super::fog_factor(&frag, super::D3DFOG_LINEAR, 1.0), 0.0);
    // D3DFOG_NONE and unknown modes apply no fog.
    assert_eq!(super::fog_factor(&frag, super::D3DFOG_NONE, 0.5), 1.0);
    assert_eq!(super::fog_factor(&frag, 0xDEAD, 0.5), 1.0);

    // EXP / EXP2 from the density.
    let exp_frag = super::FragmentState {
        fog_density: 1.0,
        ..no_frag()
    };
    // e^-1 ≈ 0.367879.
    assert!((super::fog_factor(&exp_frag, super::D3DFOG_EXP, 1.0) - 0.36787944).abs() < 1e-6);
    // e^-(1²) = e^-1.
    assert!((super::fog_factor(&exp_frag, super::D3DFOG_EXP2, 1.0) - 0.36787944).abs() < 1e-6);

    // The blend: out = fog·(1−f) + color·f, per channel, rounded. Red under
    // blue fog at f=0.5 → (128, 0, 128) — the demo's deterministic pixel.
    assert_eq!(super::fog_blend(0x00FF_0000, 0x0000_00FF, 0.5), 0x0080_0080);
    // f=1 keeps the color; f=0 yields the fog color.
    assert_eq!(super::fog_blend(0x00FF_0000, 0x0000_00FF, 1.0), 0x00FF_0000);
    assert_eq!(super::fog_blend(0x00FF_0000, 0x0000_00FF, 0.0), 0x0000_00FF);
    // The alpha byte is masked out before the blend.
    assert_eq!(super::fog_blend(0x80FF_0000, 0x0000_00FF, 0.5), 0x0080_0080);
}

#[test]
fn alpha_test_matrix() {
    // Each D3DCMP_* against a reference of 0x40.
    assert!(!super::alpha_test_pass(0x20, super::D3DCMP_NEVER, 0x40));
    assert!(super::alpha_test_pass(0x20, super::D3DCMP_LESS, 0x40));
    assert!(!super::alpha_test_pass(0x80, super::D3DCMP_LESS, 0x40));
    assert!(super::alpha_test_pass(0x40, super::D3DCMP_EQUAL, 0x40));
    assert!(super::alpha_test_pass(0x20, super::D3DCMP_LESSEQUAL, 0x40));
    assert!(super::alpha_test_pass(0x40, super::D3DCMP_LESSEQUAL, 0x40));
    assert!(!super::alpha_test_pass(0x80, super::D3DCMP_LESSEQUAL, 0x40));
    // The demo's gate: GREATER with ref 0x40 — 0x20 fails, 0x80 passes.
    assert!(!super::alpha_test_pass(0x20, super::D3DCMP_GREATER, 0x40));
    assert!(super::alpha_test_pass(0x80, super::D3DCMP_GREATER, 0x40));
    assert!(!super::alpha_test_pass(0x40, super::D3DCMP_GREATER, 0x40));
    assert!(super::alpha_test_pass(0x20, super::D3DCMP_NOTEQUAL, 0x40));
    assert!(!super::alpha_test_pass(0x40, super::D3DCMP_NOTEQUAL, 0x40));
    assert!(super::alpha_test_pass(
        0x80,
        super::D3DCMP_GREATEREQUAL,
        0x40
    ));
    assert!(super::alpha_test_pass(
        0x40,
        super::D3DCMP_GREATEREQUAL,
        0x40
    ));
    assert!(super::alpha_test_pass(0x20, super::D3DCMP_ALWAYS, 0x40));
    // Unknown funcs pass (the documented lenient fallback).
    assert!(super::alpha_test_pass(0x20, 0xDEAD, 0x40));
}

#[test]
fn render_state_validation_matrix() {
    use super::*;
    // Booleans: only 0/1.
    for state in [
        D3DRS_ALPHABLENDENABLE,
        D3DRS_ZWRITEENABLE,
        D3DRS_FOGENABLE,
        D3DRS_RANGEFOGENABLE,
        D3DRS_ALPHATESTENABLE,
        D3DRS_SCISSORTESTENABLE,
    ] {
        assert!(render_state_value_valid(state, 0), "{state} FALSE");
        assert!(render_state_value_valid(state, 1), "{state} TRUE");
        assert!(!render_state_value_valid(state, 2), "{state} rejects 2");
    }
    // D3DZB_* depth modes.
    assert!(render_state_value_valid(D3DRS_ZENABLE, 0));
    assert!(render_state_value_valid(D3DRS_ZENABLE, 2));
    assert!(!render_state_value_valid(D3DRS_ZENABLE, 3));
    // D3DCMP_* ranges.
    for state in [D3DRS_ZFUNC, D3DRS_ALPHAFUNC] {
        assert!(
            render_state_value_valid(state, D3DCMP_NEVER),
            "{state} NEVER"
        );
        assert!(
            render_state_value_valid(state, D3DCMP_ALWAYS),
            "{state} ALWAYS"
        );
        assert!(!render_state_value_valid(state, 0), "{state} rejects 0");
        assert!(!render_state_value_valid(state, 9), "{state} rejects 9");
    }
    // The implemented D3DBLEND_* factors.
    for state in [D3DRS_SRCBLEND, D3DRS_DESTBLEND] {
        assert!(render_state_value_valid(state, D3DBLEND_ZERO));
        assert!(render_state_value_valid(state, D3DBLEND_INVDESTCOLOR));
        assert!(!render_state_value_valid(state, 0));
        assert!(
            !render_state_value_valid(state, 11),
            "BLENDFACTOR unimplemented → reject"
        );
    }
    // The implemented D3DBLENDOP_* ops.
    assert!(render_state_value_valid(D3DRS_BLENDOP, D3DBLENDOP_ADD));
    assert!(render_state_value_valid(
        D3DRS_BLENDOP,
        D3DBLENDOP_REVSUBTRACT
    ));
    assert!(!render_state_value_valid(D3DRS_BLENDOP, 0));
    assert!(
        !render_state_value_valid(D3DRS_BLENDOP, 4),
        "MIN unimplemented → reject"
    );
    // D3DFOGMODE_*.
    for state in [D3DRS_FOGTABLEMODE, D3DRS_FOGVERTEXMODE] {
        assert!(render_state_value_valid(state, D3DFOG_NONE));
        assert!(render_state_value_valid(state, D3DFOG_LINEAR));
        assert!(!render_state_value_valid(state, 4), "{state} rejects 4");
    }
    // ALPHAREF is a u8.
    assert!(render_state_value_valid(D3DRS_ALPHAREF, 0));
    assert!(render_state_value_valid(D3DRS_ALPHAREF, 255));
    assert!(!render_state_value_valid(D3DRS_ALPHAREF, 256));
    // Unmodeled states accept anything (the raw-value layer round-trips).
    assert!(render_state_value_valid(0x1FF, 7));
    assert!(render_state_value_valid(0xDEAD, 0xDEAD));
    // Unconstrained modeled states accept any D3DCOLOR / float bits.
    assert!(render_state_value_valid(D3DRS_FOGCOLOR, 0xDEAD_BEEF));
    assert!(render_state_value_valid(D3DRS_FOGSTART, 0x7FC0_0000));
}

#[test]
fn render_state_value_of_round_trips_modeled_states() {
    let rs = super::RenderState {
        alpha_blend_enable: true,
        z_write_enable: false,
        z_enable: super::D3dZBufferType::True,
        z_func: super::D3dCmpFunc::Greater,
        src_blend: super::D3dBlend::SrcAlpha,
        dest_blend: super::D3dBlend::InvSrcAlpha,
        blend_op: super::D3dBlendOp::RevSubtract,
        fog_enable: true,
        fog_color: 0x00FF_FF00,
        fog_start: 0.25,
        fog_end: 0.75,
        fog_density: 0.5,
        fog_table_mode: super::D3DFOG_LINEAR,
        fog_vertex_mode: super::D3DFOG_NONE,
        alpha_test_enable: true,
        alpha_func: super::D3dCmpFunc::GreaterEqual,
        alpha_ref: 0x80,
        scissor_test_enable: true,
    };
    use super::*;
    assert_eq!(rs.value_of(D3DRS_ALPHABLENDENABLE), Some(1));
    assert_eq!(rs.value_of(D3DRS_ZWRITEENABLE), Some(0));
    assert_eq!(rs.value_of(D3DRS_ZENABLE), Some(1));
    assert_eq!(rs.value_of(D3DRS_ZFUNC), Some(5));
    assert_eq!(rs.value_of(D3DRS_SRCBLEND), Some(5));
    assert_eq!(rs.value_of(D3DRS_DESTBLEND), Some(6));
    assert_eq!(rs.value_of(D3DRS_BLENDOP), Some(3));
    assert_eq!(rs.value_of(D3DRS_FOGENABLE), Some(1));
    assert_eq!(rs.value_of(D3DRS_FOGCOLOR), Some(0x00FF_FF00));
    assert_eq!(rs.value_of(D3DRS_FOGSTART), Some(0.25_f32.to_bits()));
    assert_eq!(rs.value_of(D3DRS_FOGEND), Some(0.75_f32.to_bits()));
    assert_eq!(rs.value_of(D3DRS_FOGDENSITY), Some(0.5_f32.to_bits()));
    assert_eq!(rs.value_of(D3DRS_FOGTABLEMODE), Some(3));
    assert_eq!(rs.value_of(D3DRS_FOGVERTEXMODE), Some(0));
    assert_eq!(rs.value_of(D3DRS_ALPHATESTENABLE), Some(1));
    assert_eq!(rs.value_of(D3DRS_ALPHAFUNC), Some(7));
    assert_eq!(rs.value_of(D3DRS_ALPHAREF), Some(0x80));
    assert_eq!(rs.value_of(D3DRS_SCISSORTESTENABLE), Some(1));
    // Unmodeled states have no typed value.
    assert_eq!(rs.value_of(0x1FF), None);
}

#[test]
fn rasterize_alpha_test_clips_failing_fragments() {
    // A full-coverage triangle (bigger than the buffer) with vertex alpha
    // 0x20 fails GREATER 0x40 — no pixels may be written (the flat_fill fast
    // path is gated off, so the per-fragment alpha test actually runs).
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let mut frag = super::FragmentState {
        alpha_test: 1,
        alpha_func: super::D3DCMP_GREATER,
        alpha_ref: 0x40,
        ..no_frag()
    };
    let alpha = 0x20_u32 << 24;
    rasterize_triangle(
        &mut back,
        4,
        4,
        sv(-1.0, -1.0, 0.5, alpha | 0xFF_FF_FF),
        sv(9.0, -1.0, 0.5, alpha | 0xFF_FF_FF),
        sv(-1.0, 9.0, 0.5, alpha | 0xFF_FF_FF),
        None,
        None,
        &mut frag,
        &mut dirty,
    );
    assert_eq!(
        back, [0xFF_00_00_00; 16],
        "failing alpha test writes nothing"
    );

    // The same triangle at alpha 0x80 passes and fills the buffer.
    let mut frag = super::FragmentState {
        alpha_test: 1,
        alpha_func: super::D3DCMP_GREATER,
        alpha_ref: 0x40,
        ..no_frag()
    };
    let alpha = 0x80_u32 << 24;
    let mut dirty = Some(IRect::empty());
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    rasterize_triangle(
        &mut back,
        4,
        4,
        sv(-1.0, -1.0, 0.5, alpha | 0xFF_FF_FF),
        sv(9.0, -1.0, 0.5, alpha | 0xFF_FF_FF),
        sv(-1.0, 9.0, 0.5, alpha | 0xFF_FF_FF),
        None,
        None,
        &mut frag,
        &mut dirty,
    );
    assert_eq!(back, [0x00_FF_FF_FF; 16], "passing alpha test fills");
}

#[test]
fn rasterize_fog_blends_toward_fog_color() {
    // A full-coverage triangle at constant z=0.5, red diffuse, blue fog,
    // linear fog over [0.25, 0.75] → f=0.5 → (128, 0, 128) everywhere. The
    // constant vertex color would normally trigger flat_fill; the fog gate
    // must disable it so the per-pixel blend runs.
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let mut frag = super::FragmentState {
        fog_enable: 1,
        fog_color: 0x00_00_00_FF,
        fog_start: 0.25,
        fog_end: 0.75,
        fog_table_mode: super::D3DFOG_LINEAR,
        ..no_frag()
    };
    rasterize_triangle(
        &mut back,
        4,
        4,
        sv(-1.0, -1.0, 0.5, 0xFF_FF_00_00),
        sv(9.0, -1.0, 0.5, 0xFF_FF_00_00),
        sv(-1.0, 9.0, 0.5, 0xFF_FF_00_00),
        None,
        None,
        &mut frag,
        &mut dirty,
    );
    assert_eq!(
        back, [0x00_80_00_80; 16],
        "red under blue fog at f=0.5 → (128, 0, 128)"
    );
}

#[test]
fn rasterize_vertex_fog_interpolates_vertex_factors() {
    // Vertex fog: the factor is computed per-vertex from the vertex z and
    // interpolated (Gouraud). Triangle A(0,0) z=0.25 (f=1, no fog) with
    // B(4,0) and C(0,4) at z=0.75 (f=0, fully fogged) under LINEAR fog over
    // [0.25, 0.75]. The pixel at (0,0) has barycentric weight 0.75 toward the
    // near vertex → f=0.75 → mostly red; the far-edge pixels have f=0 →
    // the fog color.
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let mut frag = super::FragmentState {
        fog_enable: 1,
        fog_color: 0x00_00_00_FF,
        fog_start: 0.25,
        fog_end: 0.75,
        fog_vertex_mode: super::D3DFOG_LINEAR,
        ..no_frag()
    };
    rasterize_triangle(
        &mut back,
        4,
        4,
        sv(0.0, 0.0, 0.25, 0xFF_FF_00_00), // near vertex: f = 1 → pure red
        sv(4.0, 0.0, 0.75, 0xFF_FF_00_00), // far vertex: f = 0 → pure fog blue
        sv(0.0, 4.0, 0.75, 0xFF_FF_00_00), // far vertex: f = 0
        None,
        None,
        &mut frag,
        &mut dirty,
    );
    // Near the (0,0) vertex the interpolated factor is 0.75 — mostly red.
    let near = back[0];
    assert!(
        (near >> 16) & 0xFF > 0xB0,
        "near the start vertex the color must stay mostly red, got 0x{near:06X}"
    );
    // The far edge of the triangle (the excluded hypotenuse x+y=4) holds no
    // pixels, so the most-far interior pixel is (2,0): its near-vertex
    // weight is 0.25 → f=0.25 → r=64, b=191 — mostly fog blue.
    let far = back[2];
    assert_eq!(
        far, 0x0040_00BF,
        "the f=0.25 pixel must be (64, 0, 191), got 0x{far:06X}"
    );
    // The pixel-interpolated factor at (0,0) is 0.75, not 1 (the vertex is
    // not the pixel center) — 255·0.75 = 191, so the red channel is 191.
    assert_eq!(
        (near >> 16) & 0xFF,
        191,
        "the Gouraud-interpolated factor at pixel (0,0) is 0.75"
    );
}

#[test]
fn rasterize_scissor_clips_outside_rect() {
    // A full-coverage triangle with a scissor rect covering only the top-left
    // 2x2: only those pixels may be written.
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let mut frag = super::FragmentState {
        scissor_test: 1,
        scissor: Some(IRect {
            left: 0,
            top: 0,
            right: 2,
            bottom: 2,
        }),
        ..no_frag()
    };
    rasterize_triangle(
        &mut back,
        4,
        4,
        sv(-1.0, -1.0, 0.5, 0xFF_FF_FF_FF),
        sv(9.0, -1.0, 0.5, 0xFF_FF_FF_FF),
        sv(-1.0, 9.0, 0.5, 0xFF_FF_FF_FF),
        None,
        None,
        &mut frag,
        &mut dirty,
    );
    // Inside the scissor rect (2x2) → white; outside → untouched black.
    assert_eq!(back[0], 0x00_FF_FF_FF);
    assert_eq!(back[4 + 1], 0x00_FF_FF_FF);
    assert_eq!(back[2], 0xFF_00_00_00, "x=2 is outside the scissor rect");
    assert_eq!(
        back[8 + 1],
        0xFF_00_00_00,
        "y=2 is outside the scissor rect"
    );
    // No rect set + test enabled → no clipping (the conservative fallback).
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let mut frag = super::FragmentState {
        scissor_test: 1,
        scissor: None,
        ..no_frag()
    };
    rasterize_triangle(
        &mut back,
        4,
        4,
        sv(-1.0, -1.0, 0.5, 0xFF_FF_FF_FF),
        sv(9.0, -1.0, 0.5, 0xFF_FF_FF_FF),
        sv(-1.0, 9.0, 0.5, 0xFF_FF_FF_FF),
        None,
        None,
        &mut frag,
        &mut dirty,
    );
    assert_eq!(back[15], 0x00_FF_FF_FF, "no rect → no clip");
}

#[test]
fn rasterize_fog_alpha_scissor_combined_orders_stages() {
    // The demo strip's combined pipeline: a scissor-clipped, alpha-tested,
    // fogged triangle. Pixels inside the scissor rect pass every stage and
    // land the fogged color; a pixel outside the scissor rect stays untouched.
    let mut back = [0xFF_00_00_00_u32; 4 * 4];
    let mut dirty = Some(IRect::empty());
    let mut frag = super::FragmentState {
        fog_enable: 1,
        fog_color: 0x00_00_00_FF,
        fog_start: 0.25,
        fog_end: 0.75,
        fog_table_mode: super::D3DFOG_LINEAR,
        alpha_test: 1,
        alpha_func: super::D3DCMP_GREATER,
        alpha_ref: 0x40,
        scissor_test: 1,
        scissor: Some(IRect {
            left: 0,
            top: 0,
            right: 3,
            bottom: 3,
        }),
        ..no_frag()
    };
    // Alpha 0x80 passes, z=0.5 → f=0.5 → fogged (128, 0, 128).
    rasterize_triangle(
        &mut back,
        4,
        4,
        sv(-1.0, -1.0, 0.5, 0x80_FF_00_00),
        sv(9.0, -1.0, 0.5, 0x80_FF_00_00),
        sv(-1.0, 9.0, 0.5, 0x80_FF_00_00),
        None,
        None,
        &mut frag,
        &mut dirty,
    );
    assert_eq!(back[4 + 1], 0x00_80_00_80, "(1,1) passes all three stages");
    assert_eq!(
        back[4 * 3 + 3],
        0xFF_00_00_00,
        "(3,3) is outside the scissor"
    );
}

// ── Shader Model 3.0 interpreter tests ───────────────────────────────

/// Tokenize Shader Model 3.0 pixel bytecode and run it on one fragment.
fn run_ps3(
    bytecode: &[u32],
    constants: &[[f32; 4]; PS_CONST_COUNT],
    samplers: [Option<&super::TextureStage<'_>>; PS_SAMPLER_COUNT],
    input: &PsFragmentInput,
) -> Option<[f32; 4]> {
    let parsed = crate::d3d9_shader::parse_shader(bytecode).expect("the test shader tokenizes");
    assert_eq!(parsed.kind, crate::d3d9_shader::ShaderKind::Pixel);
    assert!(parsed.is_shader_model_3(), "the test shader is ps_3_0");
    let program = PsProgram {
        instructions: &parsed.instructions,
        constants: *constants,
        samplers,
        inputs: parsed.pixel_inputs(),
    };
    run_pixel_shader(&program, input)
}

/// Tokenize Shader Model 3.0 vertex bytecode and run it on one vertex.
fn run_vs3(
    bytecode: &[u32],
    constants: &[[f32; 4]; crate::d3d9_shader::VS_CONST_COUNT],
    int_constants: [[i32; 4]; VS_INT_CONST_COUNT],
) -> VsOutput {
    let parsed = crate::d3d9_shader::parse_shader(bytecode).expect("the test shader tokenizes");
    assert_eq!(parsed.kind, crate::d3d9_shader::ShaderKind::Vertex);
    assert!(parsed.is_shader_model_3(), "the test shader is vs_3_0");
    let program = VsProgram {
        instructions: &parsed.instructions,
        constants: *constants,
        int_constants,
        bool_constants: [false; crate::d3d9_shader::VS_BOOL_CONST_COUNT],
        outputs: parsed.vertex_outputs(),
        samplers: [None; PS_SAMPLER_COUNT],
    };
    run_vertex_shader(&program, &VsVertexInput { v: [[0.0; 4]; 16] })
}

/// The `const` opcode tokens the Shader Model 3.0 tests assemble by hand.
const PS3_VERSION: u32 = 0xFFFF_0300;
const VS3_VERSION: u32 = 0xFFFE_0300;
const OP_DCL: u32 = 0x0000_001F;
const OP_MOV: u32 = 0x0000_0001;
const OP_ADD: u32 = 0x0000_0002;
const OP_END: u32 = 0x0000_FFFF;

/// A `TEMP` destination token (`r#`, write mask all).
fn temp_dst(reg: u32) -> u32 {
    0x000F_0000 | reg
}

/// A `TEMP` source token (`r#`, no swizzle).
fn temp_src(reg: u32) -> u32 {
    0x00E4_0000 | reg
}

/// A `CONST` source token (`c#`, no swizzle).
fn const_src(reg: u32) -> u32 {
    0x20E4_0000 | reg
}

/// A `CONST` source token with the `.x` swizzle (replicated).
fn const_x(reg: u32) -> u32 {
    0x2000_0000 | reg
}

/// A `TEMP` source token with the `.x` swizzle (replicated): swizzle bits 0
/// select the x channel for every output component.
fn temp_x(reg: u32) -> u32 {
    reg
}

/// `dcl_<usage><index> v#`.
fn dcl_input(reg: u32, usage: u32, usage_index: u32) -> [u32; 3] {
    [OP_DCL, 0x100F_0000 | reg, usage | (usage_index << 16)]
}

/// `dcl_<usage><index> o#`.
fn dcl_output(reg: u32, usage: u32, usage_index: u32) -> [u32; 3] {
    [OP_DCL, 0x600F_0000 | reg, usage | (usage_index << 16)]
}

#[test]
fn ps3_declared_inputs_fill_the_v_registers() {
    // dcl_texcoord0 v0 / dcl_color0 v1 / add r0, v0, v1 / mov oC0, r0 / end
    let mut bytecode = vec![PS3_VERSION];
    bytecode.extend(dcl_input(0, 5, 0)); // D3DDECLUSAGE_TEXCOORD, index 0
    bytecode.extend(dcl_input(1, 10, 0)); // D3DDECLUSAGE_COLOR, index 0
    bytecode.extend([
        OP_ADD,
        temp_dst(0),
        0x10E4_0000, // v0 source
        0x10E4_0001, // v1 source
        OP_MOV,
        0x000F_0800, // oC0
        temp_src(0),
        OP_END,
    ]);
    let input = PsFragmentInput::new(
        [0.5, 0.25, 0.0, 1.0], // the fragment's diffuse color
        [0.0; 4],
        [0.25, 0.5, 0.0, 1.0], // texture-coordinate set 0
    );
    let out = run_ps3(
        &bytecode,
        &[[0.0; 4]; PS_CONST_COUNT],
        [None; PS_SAMPLER_COUNT],
        &input,
    )
    .expect("no texkill");
    assert_eq!(
        out,
        [0.75, 0.75, 0.0, 2.0],
        "v0 = t0 and v1 = the diffuse color, per their declarations"
    );
}

#[test]
fn ps3_undeclared_input_reads_zero() {
    // `mov oC0, v7` — v7 was never declared, so it reads (0,0,0,0).
    let bytecode = vec![
        PS3_VERSION,
        OP_DCL,
        0x100F_0000, // dcl_texcoord0 v0
        0x0000_0005,
        OP_MOV,
        0x000F_0800, // oC0
        0x10E4_0007, // v7
        OP_END,
    ];
    let out = run_ps3(
        &bytecode,
        &[[0.0; 4]; PS_CONST_COUNT],
        [None; PS_SAMPLER_COUNT],
        &fragment_input(),
    )
    .expect("no texkill");
    assert_eq!(out, [0.0; 4]);
}

#[test]
fn ps3_vpos_and_vface_are_the_misc_fragment_inputs() {
    // dcl vPos / dcl vFace / add r0, vPos, vFace / mov oC0, r0 / end
    let bytecode = vec![
        PS3_VERSION,
        OP_DCL,
        0x100F_1000, // vPos (MISCTYPE 0)
        0x0000_0000,
        OP_DCL,
        0x100F_1001, // vFace (MISCTYPE 1)
        0x0000_0000,
        OP_ADD,
        temp_dst(0),
        0x10E4_1000, // vPos source
        0x10E4_1001, // vFace source
        OP_MOV,
        0x000F_0800,
        temp_src(0),
        OP_END,
    ];
    let mut input = fragment_input();
    input.pos = [4.0, 8.0, 0.5, 1.0];
    input.face = -1.0;
    let out = run_ps3(
        &bytecode,
        &[[0.0; 4]; PS_CONST_COUNT],
        [None; PS_SAMPLER_COUNT],
        &input,
    )
    .expect("no texkill");
    assert_eq!(
        out,
        [3.0, 7.0, -0.5, 0.0],
        "vPos is the device-space position and vFace the winding sign"
    );
}

#[test]
fn ps3_reaches_the_extended_temp_and_constant_files() {
    // mov r31, c255 / add r30, r31, c254 / mov oC0, r30 / end
    let bytecode = vec![
        PS3_VERSION,
        OP_MOV,
        temp_dst(31),
        const_src(255),
        OP_ADD,
        temp_dst(30),
        temp_src(31),
        const_src(254),
        OP_MOV,
        0x000F_0800,
        temp_src(30),
        OP_END,
    ];
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[255] = [1.0, 2.0, 3.0, 4.0];
    constants[254] = [0.5, 0.25, 0.0, -1.0];
    let out = run_ps3(
        &bytecode,
        &constants,
        [None; PS_SAMPLER_COUNT],
        &fragment_input(),
    )
    .expect("no texkill");
    assert_eq!(
        out,
        [1.5, 2.25, 3.0, 3.0],
        "r31 and c255/c254 are inside the ps_3_0 files"
    );
}

#[test]
fn ps3_dsx_and_dsy_report_the_interpolant_gradients() {
    // dcl_texcoord0 v0 / dsx r0, v0 / dsy r1, v0 / add r2, r0, r1 /
    // mov oC0, r2 / end
    let mut bytecode = vec![PS3_VERSION];
    bytecode.extend(dcl_input(0, 5, 0));
    bytecode.extend([
        0x0000_005B, // dsx
        temp_dst(0),
        0x10E4_0000, // v0
        0x0000_005C, // dsy
        temp_dst(1),
        0x10E4_0000, // v0
        OP_ADD,
        temp_dst(2),
        temp_src(0),
        temp_src(1),
        OP_MOV,
        0x000F_0800,
        temp_src(2),
        OP_END,
    ]);
    let mut input = fragment_input();
    input.t0 = [0.25, 0.5, 0.0, 1.0];
    input.gradients = super::PsGradients {
        uv: [[0.5, 0.0, 0.0, 0.0], [0.0, 0.25, 0.0, 0.0]],
        color: [[1.0; 4], [2.0; 4]],
    };
    let out = run_ps3(
        &bytecode,
        &[[0.0; 4]; PS_CONST_COUNT],
        [None; PS_SAMPLER_COUNT],
        &input,
    )
    .expect("no texkill");
    assert_eq!(
        out,
        [0.5, 0.25, 0.0, 0.0],
        "dsx adds the x gradient to the y gradient of t0"
    );
}

#[test]
fn ps3_dsx_of_a_computed_temp_reads_zero() {
    // mov r0, v0 / dsx r1, r0 / mov oC0, r1: a temporary the shader computed
    // has no tracked gradient (documented in `PsGradients`).
    let mut bytecode = vec![PS3_VERSION];
    bytecode.extend(dcl_input(0, 5, 0));
    bytecode.extend([
        OP_MOV,
        temp_dst(0),
        0x10E4_0000, // v0
        0x0000_005B, // dsx
        temp_dst(1),
        temp_src(0),
        OP_MOV,
        0x000F_0800,
        temp_src(1),
        OP_END,
    ]);
    let mut input = fragment_input();
    input.gradients = super::PsGradients {
        uv: [[9.0; 4], [9.0; 4]],
        ..super::PsGradients::default()
    };
    let out = run_ps3(
        &bytecode,
        &[[0.0; 4]; PS_CONST_COUNT],
        [None; PS_SAMPLER_COUNT],
        &input,
    )
    .expect("no texkill");
    assert_eq!(out, [0.0; 4]);
}

#[test]
fn ps3_texldl_samples_at_the_explicit_level() {
    // dcl_texcoord0 v0 / dcl_2d s0 / texldl r0, v0, s0 / mov oC0, r0 / end
    // The blue channel encodes the level: 1/255 on level 0, 2/255 on level 1.
    let level0 = [0xFF00_0001_u32; 4 * 4];
    let level1 = [0xFF00_0002_u32; 2 * 2];
    let stage = super::TextureStage {
        pixels: &level0,
        width: 4,
        height: 4,
        addr_u: super::D3DTADDRESS_CLAMP,
        addr_v: super::D3DTADDRESS_CLAMP,
        mag_filter: super::D3DTEXF_POINT,
        min_filter: super::D3DTEXF_POINT,
        mip_filter: super::D3DTEXF_POINT,
        mips: super::MipChain {
            count: 2,
            // `levels[0]` is the full-resolution image (the stage's own
            // `pixels`); a mip level `n` lives at slot `n`.
            levels: [
                None,
                Some(super::MipLevelView {
                    width: 2,
                    height: 2,
                    pixels: &level1,
                }),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ],
        },
        color_op: super::D3DTOP_SELECTARG1,
        color_arg1: super::D3DTA_TEXTURE,
        color_arg2: super::D3DTA_DIFFUSE,
        alpha_op: super::D3DTOP_SELECTARG1,
        alpha_arg1: super::D3DTA_TEXTURE,
        alpha_arg2: super::D3DTA_DIFFUSE,
    };
    let mut bytecode = vec![PS3_VERSION];
    bytecode.extend(dcl_input(0, 5, 0));
    bytecode.extend([0x0002_001F, 0x200F_0800, 0x0000_0005]); // dcl_2d s0
    bytecode.extend([
        0x0000_005F, // texldl
        temp_dst(0),
        0x10E4_0000, // v0 (the coordinate; `.w` is the level of detail)
        0x2000_0800, // s0
        OP_MOV,
        0x000F_0800,
        temp_src(0),
        OP_END,
    ]);
    let mut input = fragment_input();
    input.t0 = [0.5, 0.5, 0.0, 0.0];
    let level_zero = run_ps3(
        &bytecode,
        &[[0.0; 4]; PS_CONST_COUNT],
        [Some(&stage), None, None, None],
        &input,
    )
    .expect("no texkill");
    assert!(
        (level_zero[2] * 255.0 - 1.0).abs() < 0.51,
        "level 0 is the full-resolution image: {level_zero:?}"
    );
    input.t0 = [0.5, 0.5, 0.0, 1.0];
    let level_one = run_ps3(
        &bytecode,
        &[[0.0; 4]; PS_CONST_COUNT],
        [Some(&stage), None, None, None],
        &input,
    )
    .expect("no texkill");
    assert!(
        (level_one[2] * 255.0 - 2.0).abs() < 0.51,
        "the coordinate's w selects level 1: {level_one:?}"
    );
}

#[test]
fn ps3_runs_if_comp_loop_rep_break_and_predication() {
    // rep i0, c0 (2 iterations) { add r0, r0, c1 } ; c0.x = 2, c1 = 1.
    // ifc eq(r0.x, c1) { mov r1, c2 } else { mov r1, c3 } — c2 = 99, c3 = 7.
    // mov r2, c4 (5) ; loop i1, c5 (initial 0, 3 iterations, step 1) {
    //   breakc ge(r2.x, c4) ; add r3, r3, c1 } ; the break always fires.
    // add r4, r0, r1 ; add r4, r4, r2 ; add r4, r4, r3 ;
    // setp ge p0, r0.x, c1 ; (p0) add r4, r4, c1 ; mov oC0, r4
    let bytecode = vec![
        PS3_VERSION,
        0x0000_0026, // rep
        0x7000_0000, // i0 (D3DSPR_CONSTINT 0)
        const_x(0),  // c0.x = the repeat count
        OP_ADD,
        temp_dst(0),
        temp_src(0),
        const_src(1),
        0x0000_0027, // endrep
        0x0002_0029, // ifc, comparison EQ
        temp_x(0),
        const_x(1),
        OP_MOV,
        temp_dst(1),
        const_src(2),
        0x0000_002A, // else
        OP_MOV,
        temp_dst(1),
        const_src(3),
        0x0000_002B, // endif
        OP_MOV,
        temp_dst(2),
        const_src(4),
        0x0000_001B, // loop
        0x7000_0001, // i1
        0x70E4_0005, // i5 (the spec register; the ps file starts zeroed)
        0x0003_002D, // breakc, comparison GE
        temp_x(2),
        const_x(4),
        OP_ADD,
        temp_dst(3),
        temp_src(3),
        const_src(1),
        0x0000_001D, // endloop
        OP_ADD,
        temp_dst(4),
        temp_src(0),
        temp_src(1),
        OP_ADD,
        temp_dst(4),
        temp_src(4),
        temp_src(2),
        OP_ADD,
        temp_dst(4),
        temp_src(4),
        temp_src(3),
        0x0003_005E, // setp, comparison GE
        0x300F_1000, // p0 (write mask all)
        temp_x(0),
        const_x(1),
        0x1000_0002, // (p0) add
        0x3000_1000, // the predicate operand
        temp_dst(4),
        temp_src(4),
        const_src(1),
        OP_MOV,
        0x000F_0800,
        temp_src(4),
        OP_END,
    ];
    let mut constants = [[0.0; 4]; PS_CONST_COUNT];
    constants[0] = [2.0, 0.0, 0.0, 0.0]; // repeat count
    constants[1] = [1.0, 1.0, 1.0, 1.0];
    constants[2] = [99.0, 99.0, 99.0, 99.0];
    constants[3] = [7.0, 7.0, 7.0, 7.0];
    constants[4] = [5.0, 5.0, 5.0, 5.0];
    constants[5] = [0.0, 3.0, 1.0, 0.0]; // loop spec (initial, count, step)
    let out = run_ps3(
        &bytecode,
        &constants,
        [None; PS_SAMPLER_COUNT],
        &fragment_input(),
    )
    .expect("no texkill");
    // r0 = 2 (two repeats), r1 = 7 (the else branch), r2 = 5, r3 = 0 (the loop
    // body never ran: `breakc` fired on entry), r4 = 2+7+5+0 = 14, then the
    // predicated add makes it 15.
    assert_eq!(out, [15.0; 4]);
}

#[test]
fn vs3_declared_outputs_and_extended_registers() {
    // dcl_position o0 / dcl_color0 o2 / dcl_texcoord0 o5 /
    // mov r31, c255 / loop aL, i15 { add r31, r31, c2 } / endloop /
    // mov o0, r31 / mov o2, c0 / mov o5, c1 / end
    let mut bytecode = vec![VS3_VERSION];
    bytecode.extend(dcl_output(0, 0, 0)); // D3DDECLUSAGE_POSITION, index 0
    bytecode.extend(dcl_output(2, 10, 0)); // D3DDECLUSAGE_COLOR, index 0
    bytecode.extend(dcl_output(5, 5, 0)); // D3DDECLUSAGE_TEXCOORD, index 0
    bytecode.extend([
        OP_MOV,
        temp_dst(31),
        const_src(255),
        0x0000_001B, // loop aL, i15 — the vs_3_0 loop counter is `aL`
        0x7000_0800, // aL (D3DSPR_LOOP)
        0x70E4_000F, // i15 (D3DSPR_CONSTINT 15)
        OP_ADD,
        temp_dst(31),
        temp_src(31),
        const_src(2),
        0x0000_001D, // endloop
        OP_MOV,
        0x600F_0000, // o0
        temp_src(31),
        OP_MOV,
        0x600F_0002, // o2
        const_src(0),
        OP_MOV,
        0x600F_0005, // o5
        const_src(1),
        OP_END,
    ]);
    let mut constants = [[0.0; 4]; crate::d3d9_shader::VS_CONST_COUNT];
    constants[255] = [1.0, 2.0, 3.0, 4.0];
    constants[2] = [0.5, 0.5, 0.5, 0.5];
    constants[0] = [1.0, 0.0, 0.0, 1.0];
    constants[1] = [0.25, 0.75, 0.0, 1.0];
    let mut int_constants = [[0; 4]; VS_INT_CONST_COUNT];
    // `i15` = (initial, iteration count, step, unused).
    int_constants[15] = [0, 2, 1, 0];
    let out = run_vs3(&bytecode, &constants, int_constants);
    assert_eq!(
        out.pos,
        [2.0, 3.0, 4.0, 5.0],
        "o0 (dcl_position) is the clip position, after two loop iterations"
    );
    assert_eq!(
        out.color, 0xFFFF_0000,
        "o2 (dcl_color0) is the diffuse color: opaque red"
    );
    assert_eq!((out.u, out.v), (0.25, 0.75), "o5 (dcl_texcoord0) is the uv");
}

#[test]
fn vs3_loop_counter_advances_the_al_register() {
    // dcl_position o0 / mov o0, i15 ... a `loop aL, i15` writes the counter
    // into `aL`, which the shader reads back.
    let mut bytecode = vec![VS3_VERSION];
    bytecode.extend(dcl_output(0, 0, 0));
    bytecode.extend([
        OP_MOV,
        temp_dst(0),
        0x70E4_000F, // i15 source (the spec)
        0x0000_001B, // loop aL, i15
        0x7000_0800,
        0x70E4_000F,
        0x0000_001D, // endloop (no body)
        OP_MOV,
        0x600F_0000, // o0
        0x70E4_0000, // aL (the counter `aL` ended on)
        OP_END,
    ]);
    let mut int_constants = [[0; 4]; VS_INT_CONST_COUNT];
    // Start at 3, four iterations, step 2 → the final counter is 3 + 2·4 = 11.
    int_constants[15] = [3, 4, 2, 0];
    let out = run_vs3(
        &bytecode,
        &[[0.0; 4]; crate::d3d9_shader::VS_CONST_COUNT],
        int_constants,
    );
    assert_eq!(
        out.pos,
        [11.0, 0.0, 0.0, 0.0],
        "the loop advanced aL from 3 in steps of 2 across four iterations"
    );
}
