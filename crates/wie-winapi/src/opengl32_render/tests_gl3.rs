// GL 3.x core-profile tests: framebuffer objects, renderbuffers, blit,
// pixel readback, stencil masking, vertex array objects, instancing, uniform
// buffers, and the GLSL 1.30–3.30 front end.

use super::*;

/// A 32×32 default framebuffer with an identity ortho(-1,1,-1,1) projection:
/// NDC (0,0) maps to pixel (16,16) and NDC y points UP (buffer rows are
/// top-down, so NDC +1 is row 0).
fn test_ctx() -> GlCtx {
    let mut ctx = GlCtx::new();
    gl_ensure_framebuffer(&mut ctx, 32, 32);
    gl_matrix_mode(&mut ctx, GL_PROJECTION);
    gl_ortho(&mut ctx, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0);
    gl_matrix_mode(&mut ctx, GL_MODELVIEW);
    ctx
}

/// Top-down backbuffer pixel.
fn pixel(ctx: &GlCtx, x: usize, y: usize) -> u32 {
    ctx.backbuffer
        .get(y.saturating_mul(32).saturating_add(x))
        .copied()
        .unwrap_or(0)
}

/// A guest-memory stand-in for the array/buffer reader closures.
struct Mem(Vec<u8>);

impl Mem {
    fn new(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }

    fn read(&self, va: u64, dst: &mut [u8]) -> bool {
        let start = usize::try_from(va).unwrap_or(usize::MAX);
        let end = start.saturating_add(dst.len());
        let Some(slice) = self.mem_range(start, end) else {
            return false;
        };
        dst.copy_from_slice(slice);
        true
    }

    fn mem_range(&self, start: usize, end: usize) -> Option<&[u8]> {
        self.0.get(start..end)
    }
}

fn f32_bytes(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::new();
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// RGBA bytes → `0xAARRGGBB`.
fn rgba_at(bytes: &[u8], index: usize) -> u32 {
    let base = index.saturating_mul(4);
    let get =
        |offset: usize| u32::from(bytes.get(base.saturating_add(offset)).copied().unwrap_or(0));
    (get(3) << 24) | (get(0) << 16) | (get(1) << 8) | get(2)
}

/// Draw a full-target quad (NDC -1..1) in the current color.
fn draw_full_quad(ctx: &mut GlCtx) {
    gl_begin(ctx, GL_QUADS);
    gl_vertex(ctx, -1.0, -1.0, 0.0, 1.0);
    gl_vertex(ctx, 1.0, -1.0, 0.0, 1.0);
    gl_vertex(ctx, 1.0, 1.0, 0.0, 1.0);
    gl_vertex(ctx, -1.0, 1.0, 0.0, 1.0);
    gl_end(ctx);
}

/// Compile + link a program from vertex/fragment source; returns the id
/// (asserting both stages compiled and the link succeeded).
fn build_program(ctx: &mut GlCtx, vs_src: &str, fs_src: &str) -> u32 {
    let vs = glsl::gl_create_shader(ctx, glsl::GL_VERTEX_SHADER);
    glsl::gl_shader_source(ctx, vs, vs_src);
    glsl::gl_compile_shader(ctx, vs);
    assert_eq!(
        glsl::gl_shader_compile_status(ctx, vs),
        1,
        "VS compiles: {}",
        glsl::gl_shader_info_log(ctx, vs)
    );
    let fs = glsl::gl_create_shader(ctx, glsl::GL_FRAGMENT_SHADER);
    glsl::gl_shader_source(ctx, fs, fs_src);
    glsl::gl_compile_shader(ctx, fs);
    assert_eq!(
        glsl::gl_shader_compile_status(ctx, fs),
        1,
        "FS compiles: {}",
        glsl::gl_shader_info_log(ctx, fs)
    );
    let program = glsl::gl_create_program(ctx);
    glsl::gl_attach_shader(ctx, program, vs);
    glsl::gl_attach_shader(ctx, program, fs);
    glsl::gl_link_program(ctx, program);
    assert_eq!(
        glsl::gl_program_link_status(ctx, program),
        1,
        "link ok: {}",
        glsl::gl_program_info_log(ctx, program)
    );
    glsl::gl_use_program(ctx, program);
    program
}

// ── Framebuffer objects ─────────────────────────────────────────────────

/// Allocate a texture and give it `width`×`height` RGBA storage (no upload).
fn color_texture(ctx: &mut GlCtx, width: u32, height: u32) -> u32 {
    let name = gl_gen_textures(ctx, 1).first().copied().unwrap_or(0);
    gl_bind_texture(ctx, GL_TEXTURE_2D, name);
    gl_tex_image_2d(
        ctx,
        GL_TEXTURE_2D,
        0,
        GL_RGBA,
        width,
        height,
        0,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        None,
    );
    name
}

#[test]
fn fbo_renders_offscreen_and_read_pixels_returns_the_image() {
    let mut ctx = test_ctx();
    let texture = color_texture(&mut ctx, 8, 8);
    let framebuffer = fbo::gl_gen_framebuffers(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_FRAMEBUFFER, framebuffer);
    fbo::gl_framebuffer_texture_2d(
        &mut ctx,
        fbo::GL_FRAMEBUFFER,
        fbo::GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        texture,
        0,
    );
    assert_eq!(
        fbo::gl_check_framebuffer_status(&mut ctx, fbo::GL_FRAMEBUFFER),
        fbo::GL_FRAMEBUFFER_COMPLETE
    );
    assert_eq!(
        (ctx.width, ctx.height),
        (8, 8),
        "target follows the attachment"
    );

    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    gl_color(&mut ctx, 0.0, 0.0, 1.0, 1.0);
    draw_full_quad(&mut ctx);

    let bytes = gl_read_pixels(&ctx, 0, 0, 8, 8, GL_RGBA, GL_UNSIGNED_BYTE);
    assert_eq!(bytes.len(), 8 * 8 * 4);
    assert_eq!(rgba_at(&bytes, 0), 0xFF_00_00_FF, "offscreen blue");
    assert_eq!(rgba_at(&bytes, 63), 0xFF_00_00_FF);

    // Unbinding returns to the window framebuffer and publishes the image into
    // the colour attachment (so it can be sampled by a later draw).
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_FRAMEBUFFER, 0);
    assert_eq!((ctx.width, ctx.height), (32, 32), "window target restored");
    let attached = ctx
        .textures
        .iter()
        .find(|t| t.id == texture)
        .map(|t| (t.width, t.height, t.pixels.first().copied().unwrap_or(0)));
    assert_eq!(
        attached,
        Some((8, 8, 0xFF_00_00_FF)),
        "colour attachment holds the render"
    );
}

#[test]
fn fbo_status_reports_missing_attachment() {
    let mut ctx = test_ctx();
    let framebuffer = fbo::gl_gen_framebuffers(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_FRAMEBUFFER, framebuffer);
    assert_eq!(
        fbo::gl_check_framebuffer_status(&mut ctx, fbo::GL_FRAMEBUFFER),
        fbo::GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT
    );
    // A depth-only framebuffer needs its draw buffer cleared to GL_NONE.
    let depth_rb = fbo::gl_gen_renderbuffers(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    fbo::gl_bind_renderbuffer(&mut ctx, fbo::GL_RENDERBUFFER, depth_rb);
    fbo::gl_renderbuffer_storage(
        &mut ctx,
        fbo::GL_RENDERBUFFER,
        fbo::GL_DEPTH_COMPONENT24,
        8,
        8,
    );
    fbo::gl_framebuffer_renderbuffer(
        &mut ctx,
        fbo::GL_FRAMEBUFFER,
        fbo::GL_DEPTH_ATTACHMENT,
        fbo::GL_RENDERBUFFER,
        depth_rb,
    );
    assert_eq!(
        fbo::gl_check_framebuffer_status(&mut ctx, fbo::GL_FRAMEBUFFER),
        fbo::GL_FRAMEBUFFER_INCOMPLETE_DRAW_BUFFER,
        "a colour-less framebuffer with COLOR_ATTACHMENT0 in its draw list"
    );
    fbo::gl_draw_buffers(&mut ctx, &[fbo::GL_NONE]);
    assert_eq!(
        fbo::gl_check_framebuffer_status(&mut ctx, fbo::GL_FRAMEBUFFER),
        fbo::GL_FRAMEBUFFER_COMPLETE
    );
}

#[test]
fn fbo_depth_readback_and_stencil_renderbuffer() {
    let mut ctx = test_ctx();
    let renderbuffers = fbo::gl_gen_renderbuffers(&mut ctx, 2);
    let color_rb = renderbuffers.first().copied().unwrap_or(0);
    let depth_stencil_rb = renderbuffers.get(1).copied().unwrap_or(0);
    assert_ne!(color_rb, 0);
    assert_ne!(depth_stencil_rb, color_rb);
    fbo::gl_bind_renderbuffer(&mut ctx, fbo::GL_RENDERBUFFER, color_rb);
    fbo::gl_renderbuffer_storage(&mut ctx, fbo::GL_RENDERBUFFER, GL_RGBA, 4, 4);
    fbo::gl_bind_renderbuffer(&mut ctx, fbo::GL_RENDERBUFFER, depth_stencil_rb);
    fbo::gl_renderbuffer_storage(
        &mut ctx,
        fbo::GL_RENDERBUFFER,
        fbo::GL_DEPTH24_STENCIL8,
        4,
        4,
    );
    let framebuffer = fbo::gl_gen_framebuffers(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_FRAMEBUFFER, framebuffer);
    fbo::gl_framebuffer_renderbuffer(
        &mut ctx,
        fbo::GL_FRAMEBUFFER,
        fbo::GL_COLOR_ATTACHMENT0,
        fbo::GL_RENDERBUFFER,
        color_rb,
    );
    fbo::gl_framebuffer_renderbuffer(
        &mut ctx,
        fbo::GL_FRAMEBUFFER,
        fbo::GL_DEPTH_STENCIL_ATTACHMENT,
        fbo::GL_RENDERBUFFER,
        depth_stencil_rb,
    );
    assert_eq!(
        fbo::gl_check_framebuffer_status(&mut ctx, fbo::GL_FRAMEBUFFER),
        fbo::GL_FRAMEBUFFER_COMPLETE
    );

    gl_clear_color(&mut ctx, 0.25, 0.5, 0.75, 1.0);
    gl_clear_depth(&mut ctx, 0.5);
    fbo::gl_clear_stencil(&mut ctx, 0);
    gl_clear(
        &mut ctx,
        GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | fbo::GL_STENCIL_BUFFER_BIT,
    );

    let color = gl_read_pixels(&ctx, 0, 0, 4, 4, GL_RGBA, GL_UNSIGNED_BYTE);
    assert_eq!(
        rgba_at(&color, 0),
        0xFF_40_80_BF,
        "renderbuffer colour clear"
    );
    let depth = gl_read_pixels(&ctx, 0, 0, 4, 4, fbo::GL_DEPTH_COMPONENT, fbo::GL_FLOAT);
    assert_eq!(depth.len(), 4 * 4 * 4);
    let first_depth = depth
        .get(..4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(f32::from_le_bytes)
        .unwrap_or(-1.0);
    assert_eq!(first_depth, 0.5, "depth renderbuffer readback");
}

#[test]
fn blit_copies_fbo_into_the_default_framebuffer() {
    let mut ctx = test_ctx();
    let texture = color_texture(&mut ctx, 8, 8);
    let framebuffer = fbo::gl_gen_framebuffers(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_FRAMEBUFFER, framebuffer);
    fbo::gl_framebuffer_texture_2d(
        &mut ctx,
        fbo::GL_FRAMEBUFFER,
        fbo::GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        texture,
        0,
    );
    gl_clear_color(&mut ctx, 1.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);

    // Read from the FBO, draw into the window framebuffer: an 8×8 → 32×32
    // nearest-neighbour stretch.
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_READ_FRAMEBUFFER, framebuffer);
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_DRAW_FRAMEBUFFER, 0);
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    fbo::gl_blit_framebuffer(
        &mut ctx,
        [0, 0, 8, 8],
        [0, 0, 32, 32],
        GL_COLOR_BUFFER_BIT,
        GL_NEAREST,
    );
    assert_eq!(pixel(&ctx, 0, 0), 0xFF_FF_00_00, "blit covers the corner");
    assert_eq!(
        pixel(&ctx, 31, 31),
        0xFF_FF_00_00,
        "blit covers every pixel"
    );
}

#[test]
fn fbo_texture_is_samplable_in_a_later_draw() {
    let mut ctx = test_ctx();
    let texture = color_texture(&mut ctx, 4, 4);
    let framebuffer = fbo::gl_gen_framebuffers(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_FRAMEBUFFER, framebuffer);
    fbo::gl_framebuffer_texture_2d(
        &mut ctx,
        fbo::GL_FRAMEBUFFER,
        fbo::GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        texture,
        0,
    );
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    gl_color(&mut ctx, 0.0, 1.0, 0.0, 1.0);
    draw_full_quad(&mut ctx);
    fbo::gl_bind_framebuffer(&mut ctx, fbo::GL_FRAMEBUFFER, 0);

    // Sample the rendered texture through the fixed-function path.
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    gl_enable(&mut ctx, GL_TEXTURE_2D);
    gl_bind_texture(&mut ctx, GL_TEXTURE_2D, texture);
    gl_color(&mut ctx, 1.0, 1.0, 1.0, 1.0);
    draw_full_quad(&mut ctx);
    assert_eq!(pixel(&ctx, 16, 16), 0xFF_00_FF_00, "FBO texture sampled");
}

// ── Stencil ─────────────────────────────────────────────────────────────

/// Enable the stencil test with a `GL_ALWAYS`/`GL_REPLACE` write pass, draw a
/// small triangle, then return with the state set for a `GL_EQUAL ref 1` mask.
fn paint_stencil_triangle(ctx: &mut GlCtx) {
    gl_enable(ctx, fbo::GL_STENCIL_TEST);
    fbo::gl_stencil_func(ctx, GL_ALWAYS, 1, 0xFF);
    fbo::gl_stencil_op(ctx, fbo::GL_KEEP, fbo::GL_KEEP, GL_REPLACE);
    gl_color(ctx, 1.0, 1.0, 1.0, 1.0);
    // Screen (8,8)..(24,8)..(8,24) — the top-left triangle of the target.
    gl_begin(ctx, GL_TRIANGLES);
    gl_vertex(ctx, -0.5, 0.5, 0.0, 1.0);
    gl_vertex(ctx, 0.5, 0.5, 0.0, 1.0);
    gl_vertex(ctx, -0.5, -0.5, 0.0, 1.0);
    gl_end(ctx);
}

#[test]
fn stencil_test_masks_a_later_draw() {
    let mut ctx = test_ctx();
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(
        &mut ctx,
        GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | fbo::GL_STENCIL_BUFFER_BIT,
    );
    paint_stencil_triangle(&mut ctx);
    // Mask: only fragments whose stencil byte is 1 may colour the target.
    fbo::gl_stencil_func(&mut ctx, GL_EQUAL, 1, 0xFF);
    fbo::gl_stencil_op(&mut ctx, fbo::GL_KEEP, fbo::GL_KEEP, fbo::GL_KEEP);
    gl_color(&mut ctx, 1.0, 0.0, 0.0, 1.0);
    draw_full_quad(&mut ctx);

    // Inside the stencil triangle: red.
    assert_eq!(
        pixel(&ctx, 10, 10),
        0xFF_FF_00_00,
        "inside the stencil mask"
    );
    // Outside it (bottom-right of the quad): untouched clear colour.
    assert_eq!(pixel(&ctx, 28, 28), 0xFF_00_00_00, "masked out");

    let stencil = gl_read_pixels(&ctx, 0, 0, 32, 32, fbo::GL_STENCIL_INDEX, GL_UNSIGNED_BYTE);
    assert_eq!(stencil.len(), 32 * 32);
    // GL row 0 is the buffer's bottom row, i.e. top-down row 31.
    assert_eq!(stencil.first().copied(), Some(0), "bottom-left is outside");
    // Top-down (10,10) is inside the stencil triangle and shows up at GL row
    // 31 - 10 = 21 of the readback.
    assert_eq!(
        stencil.get(21 * 32 + 10).copied(),
        Some(1),
        "top-left is inside the mask"
    );
    assert_eq!(
        stencil.get(21 * 32 + 28).copied(),
        Some(0),
        "the right of the triangle is unmasked"
    );
}

#[test]
fn stencil_write_mask_blocks_the_mark_and_the_later_draw() {
    let mut ctx = test_ctx();
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(
        &mut ctx,
        GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | fbo::GL_STENCIL_BUFFER_BIT,
    );
    gl_enable(&mut ctx, fbo::GL_STENCIL_TEST);
    fbo::gl_stencil_mask(&mut ctx, 0);
    paint_stencil_triangle(&mut ctx);
    fbo::gl_stencil_func(&mut ctx, GL_EQUAL, 1, 0xFF);
    fbo::gl_stencil_op(&mut ctx, fbo::GL_KEEP, fbo::GL_KEEP, fbo::GL_KEEP);
    gl_color(&mut ctx, 1.0, 0.0, 0.0, 1.0);
    draw_full_quad(&mut ctx);

    let stencil = gl_read_pixels(&ctx, 0, 0, 32, 32, fbo::GL_STENCIL_INDEX, GL_UNSIGNED_BYTE);
    assert!(
        stencil.iter().all(|value| *value == 0),
        "a zero write mask keeps the stencil buffer clear"
    );
    // The masked draw writes nothing: the paint pass left its white triangle
    // and the quad is masked out everywhere.
    assert_eq!(pixel(&ctx, 10, 10), 0xFF_FF_FF_FF, "paint pass colour only");
    assert_eq!(pixel(&ctx, 28, 28), 0xFF_00_00_00, "nothing passed EQUAL 1");
}

#[test]
fn stencil_fail_op_runs_before_the_depth_test() {
    let mut ctx = test_ctx();
    gl_enable(&mut ctx, GL_DEPTH_TEST);
    gl_clear(
        &mut ctx,
        GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | fbo::GL_STENCIL_BUFFER_BIT,
    );
    gl_enable(&mut ctx, fbo::GL_STENCIL_TEST);
    // Never pass the compare, INCR on stencil failure: every covered fragment
    // bumps the stencil buffer and writes nothing else.
    fbo::gl_stencil_func(&mut ctx, GL_NEVER, 0, 0xFF);
    fbo::gl_stencil_op(&mut ctx, fbo::GL_INCR, fbo::GL_KEEP, fbo::GL_KEEP);
    gl_color(&mut ctx, 1.0, 1.0, 1.0, 1.0);
    draw_full_quad(&mut ctx);
    let stencil = gl_read_pixels(&ctx, 0, 0, 32, 32, fbo::GL_STENCIL_INDEX, GL_UNSIGNED_BYTE);
    assert_eq!(stencil.first().copied(), Some(1), "sfail INCR applied");
    assert_eq!(
        pixel(&ctx, 16, 16),
        0,
        "colour untouched when stencil fails"
    );
    let depth = gl_read_pixels(&ctx, 0, 0, 32, 32, fbo::GL_DEPTH_COMPONENT, fbo::GL_FLOAT);
    let first_depth = depth
        .get(..4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(f32::from_le_bytes)
        .unwrap_or(-1.0);
    assert_eq!(first_depth, 1.0, "depth untouched when stencil fails");
}

// ── Vertex array objects ────────────────────────────────────────────────

#[test]
fn vertex_array_objects_swap_the_vertex_fetch_state() {
    let mut ctx = test_ctx();
    let guest = Mem::new(&f32_bytes(&[-0.5, 0.5, 0.5, 0.5, -0.5, -0.5]));
    let arrays = vao::gl_gen_vertex_arrays(&mut ctx, 2);
    let first = arrays.first().copied().unwrap_or(0);
    let second = arrays.get(1).copied().unwrap_or(0);
    assert_ne!(first, 0);
    assert_ne!(second, first);

    vao::gl_bind_vertex_array(&mut ctx, first);
    assert_eq!(ctx.bound_vertex_array, first);
    arrays::gl_vertex_pointer(&mut ctx, 2, arrays::GL_FLOAT, 0, 0);
    arrays::client_state(&mut ctx, arrays::GL_VERTEX_ARRAY, true);

    vao::gl_bind_vertex_array(&mut ctx, second);
    assert!(!ctx.vertex_array.enabled, "the second VAO starts empty");

    vao::gl_bind_vertex_array(&mut ctx, first);
    assert!(ctx.vertex_array.enabled, "the first VAO kept its array");

    gl_color(&mut ctx, 1.0, 1.0, 0.0, 1.0);
    arrays::gl_draw_arrays(&mut ctx, GL_TRIANGLES, 0, 3, &mut |va, buf| {
        guest.read(va, buf)
    });
    assert_eq!(pixel(&ctx, 13, 13), 0xFF_FF_FF_00, "VAO-fed triangle");

    // Deleting the bound VAO unbinds it.
    vao::gl_delete_vertex_arrays(&mut ctx, &[first]);
    assert_eq!(
        ctx.bound_vertex_array, 0,
        "deleting the bound VAO unbinds it"
    );
    assert_eq!(ctx.vertex_arrays.len(), 1, "only the deleted VAO is gone");
}

#[test]
fn vertex_array_object_captures_the_element_buffer() {
    let mut ctx = test_ctx();
    let vao = vao::gl_gen_vertex_arrays(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    vao::gl_bind_vertex_array(&mut ctx, vao);
    let buffers = arrays::gl_gen_buffers(&mut ctx, 1);
    let element = buffers.first().copied().unwrap_or(0);
    arrays::gl_bind_buffer(&mut ctx, arrays::GL_ELEMENT_ARRAY_BUFFER, element);
    // Switch away and back: the captured binding returns with the VAO.
    vao::gl_bind_vertex_array(&mut ctx, 0);
    assert_eq!(ctx.bound_element_buffer, 0);
    vao::gl_bind_vertex_array(&mut ctx, vao);
    assert_eq!(ctx.bound_element_buffer, element);
}

// ── Instancing ──────────────────────────────────────────────────────────

#[test]
fn instanced_draw_sets_gl_instance_id() {
    let mut ctx = test_ctx();
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    build_program(
        &mut ctx,
        "attribute vec4 gl_Vertex; varying float vInst;\
         void main() { vInst = gl_InstanceID == 0 ? 1.0 : 0.0; gl_Position = gl_Vertex; }",
        "varying float vInst;\
         void main() { gl_FragColor = vInst == 1.0 \
         ? vec4(1.0, 0.0, 0.0, 1.0) : vec4(0.0, 1.0, 0.0, 1.0); }",
    );
    let guest = Mem::new(&f32_bytes(&[-0.5, 0.5, 0.5, 0.5, -0.5, -0.5]));
    arrays::gl_vertex_pointer(&mut ctx, 2, arrays::GL_FLOAT, 0, 0);
    arrays::client_state(&mut ctx, arrays::GL_VERTEX_ARRAY, true);
    arrays::gl_draw_arrays_instanced(&mut ctx, GL_TRIANGLES, 0, 3, 1, &mut |va, buf| {
        guest.read(va, buf)
    });
    assert_eq!(pixel(&ctx, 13, 13), 0xFF_FF_00_00, "instance 0 paints red");
    arrays::gl_draw_arrays_instanced(&mut ctx, GL_TRIANGLES, 0, 3, 2, &mut |va, buf| {
        guest.read(va, buf)
    });
    assert_eq!(
        pixel(&ctx, 13, 13),
        0xFF_00_FF_00,
        "instance 1 is the last writer and paints green"
    );
}

#[test]
fn instanced_attribute_divisor_steps_per_instance() {
    let mut ctx = test_ctx();
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    // Positions are per-vertex, colours are per-instance (divisor 1).
    let guest = Mem::new(&f32_bytes(&[
        -0.5, 0.5, 0.5, 0.5, -0.5, -0.5, // three vertices
        1.0, 0.0, 0.0, 1.0, // instance 0 colour: red
        0.0, 1.0, 0.0, 1.0, // instance 1 colour: green
    ]));
    arrays::gl_vertex_pointer(&mut ctx, 2, arrays::GL_FLOAT, 0, 0);
    arrays::client_state(&mut ctx, arrays::GL_VERTEX_ARRAY, true);
    arrays::gl_color_pointer(&mut ctx, 4, arrays::GL_FLOAT, 0, 24);
    arrays::client_state(&mut ctx, arrays::GL_COLOR_ARRAY, true);
    vao::gl_vertex_attrib_divisor(&mut ctx, 2, 1);

    arrays::gl_draw_arrays_instanced(&mut ctx, GL_TRIANGLES, 0, 3, 2, &mut |va, buf| {
        guest.read(va, buf)
    });
    assert_eq!(
        pixel(&ctx, 13, 13),
        0xFF_00_FF_00,
        "the second instance reads the second per-instance colour"
    );

    // The divisor also applies to the position array: with divisor 1 every
    // vertex of an instance reads the SAME position — a degenerate triangle
    // that covers nothing.
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    vao::gl_vertex_attrib_divisor(&mut ctx, 0, 1);
    arrays::gl_draw_arrays_instanced(&mut ctx, GL_TRIANGLES, 0, 3, 2, &mut |va, buf| {
        guest.read(va, buf)
    });
    assert_eq!(
        pixel(&ctx, 13, 13),
        0xFF_00_00_00,
        "an instanced position array makes the triangle degenerate"
    );
}

// ── Uniform buffers ─────────────────────────────────────────────────────

#[test]
fn uniform_block_members_come_from_the_bound_buffer() {
    let mut ctx = test_ctx();
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    let program = build_program(
        &mut ctx,
        "#version 330 core\nin vec4 gl_Vertex; void main() { gl_Position = gl_Vertex; }",
        "#version 330 core\nuniform Tint { vec4 tint; float gain; };\
         layout(location = 0) out vec4 fragColor;\
         void main() { fragColor = tint * gain; }",
    );
    let block = vao::gl_get_uniform_block_index(&ctx, program, "Tint");
    assert_eq!(block, 0, "the block is the program's first");
    vao::gl_uniform_block_binding(&mut ctx, program, block, 3);

    // One guest image: the triangle at VA 0, the block bytes at VA 64
    // (std140: vec4 tint at 0, float gain at 16).
    let positions = f32_bytes(&[-0.5, 0.5, 0.5, 0.5, -0.5, -0.5]);
    let green = f32_bytes(&[0.0, 1.0, 0.0, 1.0, 1.0]);
    let mut mem = positions.clone();
    mem.resize(64, 0);
    mem.extend_from_slice(&green);
    let guest = Mem::new(&mem);
    let buffer = arrays::gl_gen_buffers(&mut ctx, 1)
        .first()
        .copied()
        .unwrap_or(0);
    arrays::gl_bind_buffer(&mut ctx, arrays::GL_UNIFORM_BUFFER, buffer);
    let upload = |ctx: &mut GlCtx, guest: &Mem, bytes: &[u8]| {
        let mut mem = vec![0_u8; 64];
        mem.extend_from_slice(bytes);
        let reader = Mem::new(&mem);
        let _ = guest;
        arrays::gl_buffer_data(
            ctx,
            arrays::GL_UNIFORM_BUFFER,
            u32::try_from(bytes.len()).unwrap_or(0),
            64,
            arrays::GL_STATIC_DRAW,
            &mut |va, buf| reader.read(va, buf),
        );
    };
    upload(&mut ctx, &guest, &green);
    vao::gl_bind_buffer_base(&mut ctx, vao::GL_UNIFORM_BUFFER, 3, buffer);

    arrays::gl_vertex_pointer(&mut ctx, 2, arrays::GL_FLOAT, 0, 0);
    arrays::client_state(&mut ctx, arrays::GL_VERTEX_ARRAY, true);
    arrays::gl_draw_arrays(&mut ctx, GL_TRIANGLES, 0, 3, &mut |va, buf| {
        guest.read(va, buf)
    });
    assert_eq!(
        pixel(&ctx, 13, 13),
        0xFF_00_FF_00,
        "the uniform block's tint came from the bound buffer"
    );

    // Re-uploading the buffer changes the NEXT draw (the sync runs per draw).
    let red = f32_bytes(&[1.0, 0.0, 0.0, 1.0, 1.0]);
    upload(&mut ctx, &guest, &red);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    arrays::gl_draw_arrays(&mut ctx, GL_TRIANGLES, 0, 3, &mut |va, buf| {
        guest.read(va, buf)
    });
    assert_eq!(pixel(&ctx, 13, 13), 0xFF_FF_00_00, "re-uploaded block");
}

#[test]
fn missing_uniform_block_reports_invalid_index() {
    let mut ctx = test_ctx();
    let program = build_program(
        &mut ctx,
        "attribute vec4 gl_Vertex; void main() { gl_Position = gl_Vertex; }",
        "void main() { gl_FragColor = vec4(1.0); }",
    );
    assert_eq!(
        vao::gl_get_uniform_block_index(&ctx, program, "Nope"),
        fbo::GL_INVALID_INDEX
    );
}

// ── GLSL 1.30–3.30 ──────────────────────────────────────────────────────

#[test]
fn glsl_version_directives_are_accepted() {
    let mut ctx = GlCtx::new();
    for (version, expected) in [(130_u32, 130_u32), (140, 140), (150, 150), (330, 330)] {
        let shader = glsl::gl_create_shader(&mut ctx, glsl::GL_FRAGMENT_SHADER);
        glsl::gl_shader_source(
            &mut ctx,
            shader,
            &format!("#version {version} core\nvoid main() {{ gl_FragColor = vec4(1.0); }}"),
        );
        glsl::gl_compile_shader(&mut ctx, shader);
        assert_eq!(
            glsl::gl_shader_compile_status(&ctx, shader),
            1,
            "#version {version} compiles: {}",
            glsl::gl_shader_info_log(&ctx, shader)
        );
        let parsed_version = ctx
            .shaders
            .iter()
            .find(|s| s.id == shader)
            .and_then(|s| s.parsed.as_ref())
            .map(|p| p.version);
        assert_eq!(parsed_version, Some(expected));
    }

    let shader = glsl::gl_create_shader(&mut ctx, glsl::GL_FRAGMENT_SHADER);
    glsl::gl_shader_source(
        &mut ctx,
        shader,
        "#version 460\nvoid main() { gl_FragColor = vec4(1.0); }",
    );
    glsl::gl_compile_shader(&mut ctx, shader);
    assert_eq!(
        glsl::gl_shader_compile_status(&ctx, shader),
        0,
        "an unsupported version fails the compile"
    );
}

#[test]
fn glsl_330_core_shader_draws_with_in_out_layout_and_texture() {
    let mut ctx = test_ctx();
    // A 4×4 texture whose texels are red; the 330 shader samples it.
    let texture = gl_gen_textures(&mut ctx, 1).first().copied().unwrap_or(0);
    gl_bind_texture(&mut ctx, GL_TEXTURE_2D, texture);
    let mut texels = Vec::new();
    for _ in 0..4 * 4 {
        texels.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]);
    }
    gl_tex_image_2d(
        &mut ctx,
        GL_TEXTURE_2D,
        0,
        GL_RGBA,
        4,
        4,
        0,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        Some(&texels),
    );
    build_program(
        &mut ctx,
        "#version 330 core\n\
         layout(location = 0) in vec4 gl_Vertex;\n\
         out vec2 vUv;\n\
         void main() {\n\
             vUv = gl_Vertex.xy * 0.5 + 0.5 + vec2(gl_VertexID, gl_InstanceID) * 0.0;\n\
             gl_Position = gl_Vertex;\n\
         }",
        "#version 330 core\n\
         in vec2 vUv;\n\
         uniform sampler2D tex;\n\
         layout(location = 0) out vec4 fragColor;\n\
         void main() { fragColor = texture(tex, vUv); }",
    );
    let program = ctx.program_active;
    let location = glsl::gl_get_uniform_location(&ctx, program, "tex");
    glsl::gl_uniform_set(&mut ctx, location, glsl::GlslVal::Sampler(0));

    // Bind the texture to unit 0 with GL_LINEAR off so the sample is exact.
    gl_bind_texture(&mut ctx, GL_TEXTURE_2D, texture);
    gl_tex_parameter_i(&mut ctx, GL_TEXTURE_2D, 0x2801, GL_NEAREST);
    gl_tex_parameter_i(&mut ctx, GL_TEXTURE_2D, 0x2800, GL_NEAREST);

    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    gl_color(&mut ctx, 0.0, 0.0, 1.0, 1.0);
    draw_full_quad(&mut ctx);
    assert_eq!(
        pixel(&ctx, 16, 16),
        0xFF_FF_00_00,
        "the 330 shader sampled the texture through texture()"
    );
}

#[test]
fn glsl_130_in_out_varyings_interpolate() {
    let mut ctx = test_ctx();
    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    build_program(
        &mut ctx,
        "#version 130\nin vec4 gl_Vertex;\nout vec4 vColor;\n\
         void main() { vColor = gl_Vertex + vec4(1.0); gl_Position = gl_Vertex; }",
        "#version 130\nin vec4 vColor;\n\
         out vec4 fragColor;\n\
         void main() { fragColor = vColor; }",
    );
    gl_begin(&mut ctx, GL_TRIANGLES);
    gl_vertex(&mut ctx, -0.5, 0.5, 0.0, 1.0);
    gl_vertex(&mut ctx, 0.5, 0.5, 0.0, 1.0);
    gl_vertex(&mut ctx, -0.5, -0.5, 0.0, 1.0);
    gl_end(&mut ctx);
    // The shader writes position+1: red/green channels are >= 0.5 everywhere
    // inside, and the fragment colour is the interpolated varying.
    let centroid = pixel(&ctx, 13, 13);
    assert_ne!(centroid & 0x00FF_FFFF, 0, "the varying reached the output");
    assert_eq!(centroid >> 24, 0xFF, "alpha stays 1");
}

// ── GLSL struct uniforms (the Qt 6 shader-baker pattern) ────────────────

/// The exact Qt 6 vertex shader shape that failed with
/// `expected ';', found Sym("{")`: a `struct` declaration plus a
/// `uniform <struct> <name>;` table. Custom attribute names are a separate
/// documented-missing feature, so this asserts the compile only.
#[test]
fn glsl_qt_struct_uniform_shader_compiles() {
    let mut ctx = GlCtx::new();
    let shader = glsl::gl_create_shader(&mut ctx, glsl::GL_VERTEX_SHADER);
    glsl::gl_shader_source(
        &mut ctx,
        shader,
        "#version 120\n\
         struct buf { mat4 matrix; float opacity; };\n\
         uniform buf ubuf;\n\
         attribute vec4 vertexCoord;\n\
         attribute vec4 vertexColor;\n\
         varying vec4 color;\n\
         void main() { color = vertexColor * ubuf.opacity; \
         gl_Position = ubuf.matrix * vertexCoord; }",
    );
    glsl::gl_compile_shader(&mut ctx, shader);
    assert_eq!(
        glsl::gl_shader_compile_status(&ctx, shader),
        1,
        "the Qt struct-uniform shader compiles: {}",
        glsl::gl_shader_info_log(&ctx, shader)
    );
}

#[test]
fn glsl_struct_uniform_locations_resolve_and_reach_the_shader() {
    let mut ctx = test_ctx();
    build_program(
        &mut ctx,
        "#version 120\n\
         struct buf { mat4 matrix; float opacity; };\n\
         uniform buf ubuf;\n\
         varying vec4 color;\n\
         void main() {\n\
             buf local;\n\
             local.opacity = ubuf.opacity;\n\
             gl_Position = ubuf.matrix * gl_Vertex;\n\
             color = vec4(1.0) * local.opacity;\n\
         }",
        "#version 120\nvarying vec4 color;\nvoid main() { gl_FragColor = color; }",
    );
    let program = ctx.program_active;
    let matrix_location = glsl::gl_get_uniform_location(&ctx, program, "ubuf.matrix");
    let opacity_location = glsl::gl_get_uniform_location(&ctx, program, "ubuf.opacity");
    assert_ne!(matrix_location, -1, "ubuf.matrix resolves");
    assert_ne!(opacity_location, -1, "ubuf.opacity resolves");
    assert_ne!(
        matrix_location, opacity_location,
        "the two members get distinct locations"
    );

    gl_clear_color(&mut ctx, 1.0, 1.0, 1.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    // Unset uniforms: the zero matrix collapses the quad onto a point, so
    // nothing is drawn and the clear colour survives.
    draw_full_quad(&mut ctx);
    assert_eq!(
        pixel(&ctx, 16, 16),
        0xFF_FF_FF_FF,
        "zero matrix draws nothing"
    );

    // glUniform through the struct-member locations reaches the shader: the
    // identity matrix restores coverage and opacity 0 paints black.
    glsl::gl_uniform_set(
        &mut ctx,
        matrix_location,
        glsl::GlslVal::Mat4([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ]),
    );
    glsl::gl_uniform_set(&mut ctx, opacity_location, glsl::GlslVal::F32(0.0));
    draw_full_quad(&mut ctx);
    assert_eq!(pixel(&ctx, 16, 16), 0x00_00_00_00, "opacity 0 paints black");

    glsl::gl_uniform_set(&mut ctx, opacity_location, glsl::GlslVal::F32(1.0));
    draw_full_quad(&mut ctx);
    assert_eq!(pixel(&ctx, 16, 16), 0xFF_FF_FF_FF, "opacity 1 paints white");
}

#[test]
fn glsl_instance_named_uniform_block_resolves_dotted_names() {
    let mut ctx = test_ctx();
    build_program(
        &mut ctx,
        "#version 120\nvarying vec4 color; attribute vec4 gl_Vertex; void main() { gl_Position = gl_Vertex; color = vec4(1.0); }",
        "#version 120\nuniform Tint { float gain; } inst;\n\
         varying vec4 color;\n\
         void main() { gl_FragColor = vec4(vec3(inst.gain), 1.0) * color; }",
    );
    let program = ctx.program_active;
    // Both the GLSL block-name form and the instance-name form resolve.
    let block_location = glsl::gl_get_uniform_location(&ctx, program, "Tint.gain");
    let instance_location = glsl::gl_get_uniform_location(&ctx, program, "inst.gain");
    assert_ne!(block_location, -1, "Tint.gain resolves");
    assert_ne!(instance_location, -1, "inst.gain resolves");
    assert_eq!(
        block_location, instance_location,
        "both spellings address the same uniform"
    );

    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    glsl::gl_uniform_set(&mut ctx, instance_location, glsl::GlslVal::F32(0.5));
    draw_full_quad(&mut ctx);
    let grey = pixel(&ctx, 16, 16);
    let red = (grey >> 16) & 0xFF;
    assert!(
        (123..=133).contains(&red),
        "gain 0.5 reaches the output as ~0.5 grey, got {grey:#010x}"
    );
}

#[test]
fn glsl_nested_struct_uniform_flattens_to_dotted_locations() {
    let mut ctx = test_ctx();
    build_program(
        &mut ctx,
        "#version 120\nvarying vec4 color;\n\
         void main() { color = vec4(1.0); gl_Position = gl_Vertex; }",
        "#version 120\n\
         varying vec4 color;\n\
         struct Inner { float scale; vec4 tint; };\n\
         struct Outer { Inner inner; float bias; };\n\
         uniform Outer u;\n\
         void main() { gl_FragColor = vec4(vec3(u.inner.scale + u.bias), 1.0) * color; }",
    );
    let program = ctx.program_active;
    let scale_location = glsl::gl_get_uniform_location(&ctx, program, "u.inner.scale");
    let bias_location = glsl::gl_get_uniform_location(&ctx, program, "u.bias");
    assert_ne!(scale_location, -1, "u.inner.scale resolves");
    assert_ne!(bias_location, -1, "u.bias resolves");

    gl_clear_color(&mut ctx, 0.0, 0.0, 0.0, 1.0);
    gl_clear(&mut ctx, GL_COLOR_BUFFER_BIT);
    glsl::gl_uniform_set(&mut ctx, scale_location, glsl::GlslVal::F32(0.5));
    glsl::gl_uniform_set(&mut ctx, bias_location, glsl::GlslVal::F32(0.25));
    draw_full_quad(&mut ctx);
    // 0.75 through the 8-bit backbuffer.
    let grey = pixel(&ctx, 16, 16);
    let red = (grey >> 16) & 0xFF;
    assert!(
        (186..=196).contains(&red),
        "0.5 + 0.25 reaches the output as ~0.75 grey, got {grey:#010x}"
    );
}
