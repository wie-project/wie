//! GL 3.x core-profile `gl*` handlers: framebuffer objects, renderbuffers,
//! stencil state, vertex array objects, instanced draws and uniform buffers.
//!
//! Every handler reads the Win64 register/stack arguments and delegates to
//! the pipeline (`render::fbo`, `render::vao`, `render::arrays`), exactly like
//! the GL 1.x handlers in `opengl32.rs` and `opengl32_gl2.rs`, so the whole
//! surface shares one state machine and one renderer.

use super::*;
use crate::win64_args::{ArgReg, arg, read_arg};

// ── Framebuffer objects ─────────────────────────────────────────────────

/// `void glGenFramebuffers(GLsizei n, GLuint *framebuffers)`.
pub(super) fn handle_gl_gen_framebuffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = low_u32(
        read_arg(engine, ArgReg::Rcx, "glGenFramebuffers")?,
        "glGenFramebuffers count",
    )?;
    let names_va = read_arg(engine, ArgReg::Rdx, "glGenFramebuffers")?;
    let names = with_current_gl(|c| render::fbo::gl_gen_framebuffers(c, count)).unwrap_or_default();
    write_name_list(engine, names_va, &names)?;
    ctx.finish(0)
}

/// `void glDeleteFramebuffers(GLsizei n, const GLuint *framebuffers)`.
pub(super) fn handle_gl_delete_framebuffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = low_u32(
        read_arg(engine, ArgReg::Rcx, "glDeleteFramebuffers")?,
        "glDeleteFramebuffers count",
    )?;
    let names_va = read_arg(engine, ArgReg::Rdx, "glDeleteFramebuffers")?;
    let names = read_name_list(engine, names_va, count);
    with_current_gl(|c| render::fbo::gl_delete_framebuffers(c, &names));
    ctx.finish(0)
}

/// `void glBindFramebuffer(GLenum target, GLuint framebuffer)`.
pub(super) fn handle_gl_bind_framebuffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glBindFramebuffer")?,
        "glBindFramebuffer target",
    )?;
    let framebuffer = low_u32(
        read_arg(engine, ArgReg::Rdx, "glBindFramebuffer")?,
        "glBindFramebuffer framebuffer",
    )?;
    with_current_gl(|c| render::fbo::gl_bind_framebuffer(c, target, framebuffer));
    ctx.finish(0)
}

/// `void glFramebufferTexture2D(GLenum target, GLenum attachment,
/// GLenum textarget, GLuint texture, GLint level)`.
pub(super) fn handle_gl_framebuffer_texture_2d(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glFramebufferTexture2D")?,
        "glFramebufferTexture2D target",
    )?;
    let attachment = low_u32(
        read_arg(engine, ArgReg::Rdx, "glFramebufferTexture2D")?,
        "glFramebufferTexture2D attachment",
    )?;
    let textarget = low_u32(
        read_arg(engine, ArgReg::R8, "glFramebufferTexture2D")?,
        "glFramebufferTexture2D textarget",
    )?;
    let texture = low_u32(
        read_arg(engine, ArgReg::R9, "glFramebufferTexture2D")?,
        "glFramebufferTexture2D texture",
    )?;
    let level = low_u32(
        arg(engine, 4).context("failed to read glFramebufferTexture2D level")?,
        "glFramebufferTexture2D level",
    )?;
    with_current_gl(|c| {
        render::fbo::gl_framebuffer_texture_2d(c, target, attachment, textarget, texture, level)
    });
    ctx.finish(0)
}

/// `void glFramebufferRenderbuffer(GLenum target, GLenum attachment,
/// GLenum renderbuffertarget, GLuint renderbuffer)`.
pub(super) fn handle_gl_framebuffer_renderbuffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glFramebufferRenderbuffer")?,
        "glFramebufferRenderbuffer target",
    )?;
    let attachment = low_u32(
        read_arg(engine, ArgReg::Rdx, "glFramebufferRenderbuffer")?,
        "glFramebufferRenderbuffer attachment",
    )?;
    let renderbuffer_target = low_u32(
        read_arg(engine, ArgReg::R8, "glFramebufferRenderbuffer")?,
        "glFramebufferRenderbuffer renderbuffertarget",
    )?;
    let renderbuffer = low_u32(
        read_arg(engine, ArgReg::R9, "glFramebufferRenderbuffer")?,
        "glFramebufferRenderbuffer renderbuffer",
    )?;
    with_current_gl(|c| {
        render::fbo::gl_framebuffer_renderbuffer(
            c,
            target,
            attachment,
            renderbuffer_target,
            renderbuffer,
        )
    });
    ctx.finish(0)
}

/// `GLenum glCheckFramebufferStatus(GLenum target)`.
pub(super) fn handle_gl_check_framebuffer_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glCheckFramebufferStatus")?,
        "glCheckFramebufferStatus target",
    )?;
    let status =
        with_current_gl(|c| render::fbo::gl_check_framebuffer_status(c, target)).unwrap_or(0);
    ctx.finish(u64::from(status))
}

/// `void glBlitFramebuffer(GLint srcX0, GLint srcY0, GLint srcX1, GLint srcY1,
/// GLint dstX0, GLint dstY0, GLint dstX1, GLint dstY1, GLbitfield mask,
/// GLenum filter)`.
pub(super) fn handle_gl_blit_framebuffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mut src = [0_i32; 2];
    src[0] = low_i32(read_arg(engine, ArgReg::Rcx, "glBlitFramebuffer")?);
    src[1] = low_i32(read_arg(engine, ArgReg::Rdx, "glBlitFramebuffer")?);
    let src_hi = [
        low_i32(read_arg(engine, ArgReg::R8, "glBlitFramebuffer")?),
        low_i32(read_arg(engine, ArgReg::R9, "glBlitFramebuffer")?),
    ];
    let mut dst = [0_i32; 4];
    for (i, slot) in dst.iter_mut().enumerate() {
        let index = i.saturating_add(4);
        *slot = low_i32(
            arg(engine, index)
                .with_context(|| format!("failed to read glBlitFramebuffer argument {index}"))?,
        );
    }
    let mask = low_u32(
        arg(engine, 8).context("failed to read glBlitFramebuffer mask")?,
        "glBlitFramebuffer mask",
    )?;
    let filter = low_u32(
        arg(engine, 9).context("failed to read glBlitFramebuffer filter")?,
        "glBlitFramebuffer filter",
    )?;
    let src_rect = [src[0], src[1], src_hi[0], src_hi[1]];
    with_current_gl(|c| render::fbo::gl_blit_framebuffer(c, src_rect, dst, mask, filter));
    ctx.finish(0)
}

/// `void glDrawBuffers(GLsizei n, const GLenum *bufs)`.
pub(super) fn handle_gl_draw_buffers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = low_u32(
        read_arg(engine, ArgReg::Rcx, "glDrawBuffers")?,
        "glDrawBuffers count",
    )?;
    let bufs_va = read_arg(engine, ArgReg::Rdx, "glDrawBuffers")?;
    let buffers = read_name_list(engine, bufs_va, count);
    with_current_gl(|c| render::fbo::gl_draw_buffers(c, &buffers));
    ctx.finish(0)
}

// ── Renderbuffers ───────────────────────────────────────────────────────

/// `void glGenRenderbuffers(GLsizei n, GLuint *renderbuffers)`.
pub(super) fn handle_gl_gen_renderbuffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = low_u32(
        read_arg(engine, ArgReg::Rcx, "glGenRenderbuffers")?,
        "glGenRenderbuffers count",
    )?;
    let names_va = read_arg(engine, ArgReg::Rdx, "glGenRenderbuffers")?;
    let names =
        with_current_gl(|c| render::fbo::gl_gen_renderbuffers(c, count)).unwrap_or_default();
    write_name_list(engine, names_va, &names)?;
    ctx.finish(0)
}

/// `void glDeleteRenderbuffers(GLsizei n, const GLuint *renderbuffers)`.
pub(super) fn handle_gl_delete_renderbuffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = low_u32(
        read_arg(engine, ArgReg::Rcx, "glDeleteRenderbuffers")?,
        "glDeleteRenderbuffers count",
    )?;
    let names_va = read_arg(engine, ArgReg::Rdx, "glDeleteRenderbuffers")?;
    let names = read_name_list(engine, names_va, count);
    with_current_gl(|c| render::fbo::gl_delete_renderbuffers(c, &names));
    ctx.finish(0)
}

/// `void glBindRenderbuffer(GLenum target, GLuint renderbuffer)`.
pub(super) fn handle_gl_bind_renderbuffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glBindRenderbuffer")?,
        "glBindRenderbuffer target",
    )?;
    let renderbuffer = low_u32(
        read_arg(engine, ArgReg::Rdx, "glBindRenderbuffer")?,
        "glBindRenderbuffer renderbuffer",
    )?;
    with_current_gl(|c| render::fbo::gl_bind_renderbuffer(c, target, renderbuffer));
    ctx.finish(0)
}

/// `void glRenderbufferStorage(GLenum target, GLenum internalformat,
/// GLsizei width, GLsizei height)`.
pub(super) fn handle_gl_renderbuffer_storage(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glRenderbufferStorage")?,
        "glRenderbufferStorage target",
    )?;
    let format = low_u32(
        read_arg(engine, ArgReg::Rdx, "glRenderbufferStorage")?,
        "glRenderbufferStorage internalformat",
    )?;
    let width = low_u32(
        read_arg(engine, ArgReg::R8, "glRenderbufferStorage")?,
        "glRenderbufferStorage width",
    )?;
    let height = low_u32(
        read_arg(engine, ArgReg::R9, "glRenderbufferStorage")?,
        "glRenderbufferStorage height",
    )?;
    with_current_gl(|c| render::fbo::gl_renderbuffer_storage(c, target, format, width, height));
    ctx.finish(0)
}

/// `void glRenderbufferStorageMultisample(GLenum target, GLsizei samples,
/// GLenum internalformat, GLsizei width, GLsizei height)`.
pub(super) fn handle_gl_renderbuffer_storage_multisample(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glRenderbufferStorageMultisample")?,
        "glRenderbufferStorageMultisample target",
    )?;
    let samples = low_u32(
        read_arg(engine, ArgReg::Rdx, "glRenderbufferStorageMultisample")?,
        "glRenderbufferStorageMultisample samples",
    )?;
    let format = low_u32(
        read_arg(engine, ArgReg::R8, "glRenderbufferStorageMultisample")?,
        "glRenderbufferStorageMultisample internalformat",
    )?;
    let width = low_u32(
        read_arg(engine, ArgReg::R9, "glRenderbufferStorageMultisample")?,
        "glRenderbufferStorageMultisample width",
    )?;
    let height = low_u32(
        arg(engine, 4).context("failed to read glRenderbufferStorageMultisample height")?,
        "glRenderbufferStorageMultisample height",
    )?;
    with_current_gl(|c| {
        render::fbo::gl_renderbuffer_storage_multisample(c, target, samples, format, width, height)
    });
    ctx.finish(0)
}

// ── Stencil state ───────────────────────────────────────────────────────

/// `void glStencilFunc(GLenum func, GLint ref, GLuint mask)`.
pub(super) fn handle_gl_stencil_func(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let func = low_u32(
        read_arg(engine, ArgReg::Rcx, "glStencilFunc")?,
        "glStencilFunc func",
    )?;
    let reference = low_i32(read_arg(engine, ArgReg::Rdx, "glStencilFunc")?);
    let mask = low_u32(
        read_arg(engine, ArgReg::R8, "glStencilFunc")?,
        "glStencilFunc mask",
    )?;
    with_current_gl(|c| render::fbo::gl_stencil_func(c, func, reference, mask));
    ctx.finish(0)
}

/// `void glStencilFuncSeparate(GLenum face, GLenum func, GLint ref,
/// GLuint mask)`.
pub(super) fn handle_gl_stencil_func_separate(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let face = low_u32(
        read_arg(engine, ArgReg::Rcx, "glStencilFuncSeparate")?,
        "glStencilFuncSeparate face",
    )?;
    let func = low_u32(
        read_arg(engine, ArgReg::Rdx, "glStencilFuncSeparate")?,
        "glStencilFuncSeparate func",
    )?;
    let reference = low_i32(read_arg(engine, ArgReg::R8, "glStencilFuncSeparate")?);
    let mask = low_u32(
        read_arg(engine, ArgReg::R9, "glStencilFuncSeparate")?,
        "glStencilFuncSeparate mask",
    )?;
    with_current_gl(|c| render::fbo::gl_stencil_func_separate(c, face, func, reference, mask));
    ctx.finish(0)
}

/// `void glStencilOp(GLenum sfail, GLenum dpfail, GLenum dppass)`.
pub(super) fn handle_gl_stencil_op(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sfail = low_u32(
        read_arg(engine, ArgReg::Rcx, "glStencilOp")?,
        "glStencilOp sfail",
    )?;
    let dpfail = low_u32(
        read_arg(engine, ArgReg::Rdx, "glStencilOp")?,
        "glStencilOp dpfail",
    )?;
    let dppass = low_u32(
        read_arg(engine, ArgReg::R8, "glStencilOp")?,
        "glStencilOp dppass",
    )?;
    with_current_gl(|c| render::fbo::gl_stencil_op(c, sfail, dpfail, dppass));
    ctx.finish(0)
}

/// `void glStencilOpSeparate(GLenum face, GLenum sfail, GLenum dpfail,
/// GLenum dppass)`.
pub(super) fn handle_gl_stencil_op_separate(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let face = low_u32(
        read_arg(engine, ArgReg::Rcx, "glStencilOpSeparate")?,
        "glStencilOpSeparate face",
    )?;
    let sfail = low_u32(
        read_arg(engine, ArgReg::Rdx, "glStencilOpSeparate")?,
        "glStencilOpSeparate sfail",
    )?;
    let dpfail = low_u32(
        read_arg(engine, ArgReg::R8, "glStencilOpSeparate")?,
        "glStencilOpSeparate dpfail",
    )?;
    let dppass = low_u32(
        read_arg(engine, ArgReg::R9, "glStencilOpSeparate")?,
        "glStencilOpSeparate dppass",
    )?;
    with_current_gl(|c| render::fbo::gl_stencil_op_separate(c, face, sfail, dpfail, dppass));
    ctx.finish(0)
}

/// `void glStencilMask(GLuint mask)`.
pub(super) fn handle_gl_stencil_mask(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mask = low_u32(
        read_arg(engine, ArgReg::Rcx, "glStencilMask")?,
        "glStencilMask mask",
    )?;
    with_current_gl(|c| render::fbo::gl_stencil_mask(c, mask));
    ctx.finish(0)
}

/// `void glStencilMaskSeparate(GLenum face, GLuint mask)`.
pub(super) fn handle_gl_stencil_mask_separate(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let face = low_u32(
        read_arg(engine, ArgReg::Rcx, "glStencilMaskSeparate")?,
        "glStencilMaskSeparate face",
    )?;
    let mask = low_u32(
        read_arg(engine, ArgReg::Rdx, "glStencilMaskSeparate")?,
        "glStencilMaskSeparate mask",
    )?;
    with_current_gl(|c| render::fbo::gl_stencil_mask_separate(c, face, mask));
    ctx.finish(0)
}

/// `void glClearStencil(GLint s)`.
pub(super) fn handle_gl_clear_stencil(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let value = low_i32(read_arg(engine, ArgReg::Rcx, "glClearStencil")?);
    with_current_gl(|c| render::fbo::gl_clear_stencil(c, value));
    ctx.finish(0)
}

// ── Vertex array objects + instancing ───────────────────────────────────

/// `void glGenVertexArrays(GLsizei n, GLuint *arrays)`.
pub(super) fn handle_gl_gen_vertex_arrays(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = low_u32(
        read_arg(engine, ArgReg::Rcx, "glGenVertexArrays")?,
        "glGenVertexArrays count",
    )?;
    let names_va = read_arg(engine, ArgReg::Rdx, "glGenVertexArrays")?;
    let names =
        with_current_gl(|c| render::vao::gl_gen_vertex_arrays(c, count)).unwrap_or_default();
    write_name_list(engine, names_va, &names)?;
    ctx.finish(0)
}

/// `void glDeleteVertexArrays(GLsizei n, const GLuint *arrays)`.
pub(super) fn handle_gl_delete_vertex_arrays(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = low_u32(
        read_arg(engine, ArgReg::Rcx, "glDeleteVertexArrays")?,
        "glDeleteVertexArrays count",
    )?;
    let names_va = read_arg(engine, ArgReg::Rdx, "glDeleteVertexArrays")?;
    let names = read_name_list(engine, names_va, count);
    with_current_gl(|c| render::vao::gl_delete_vertex_arrays(c, &names));
    ctx.finish(0)
}

/// `void glBindVertexArray(GLuint array)`.
pub(super) fn handle_gl_bind_vertex_array(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let array = low_u32(
        read_arg(engine, ArgReg::Rcx, "glBindVertexArray")?,
        "glBindVertexArray array",
    )?;
    with_current_gl(|c| render::vao::gl_bind_vertex_array(c, array));
    ctx.finish(0)
}

/// `void glVertexAttribDivisor(GLuint index, GLuint divisor)`.
pub(super) fn handle_gl_vertex_attrib_divisor(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let index = low_u32(
        read_arg(engine, ArgReg::Rcx, "glVertexAttribDivisor")?,
        "glVertexAttribDivisor index",
    )?;
    let divisor = low_u32(
        read_arg(engine, ArgReg::Rdx, "glVertexAttribDivisor")?,
        "glVertexAttribDivisor divisor",
    )?;
    with_current_gl(|c| render::vao::gl_vertex_attrib_divisor(c, index, divisor));
    ctx.finish(0)
}

/// `void glDrawArraysInstanced(GLenum mode, GLint first, GLsizei count,
/// GLsizei instancecount)`.
pub(super) fn handle_gl_draw_arrays_instanced(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mode = low_u32(
        read_arg(engine, ArgReg::Rcx, "glDrawArraysInstanced")?,
        "glDrawArraysInstanced mode",
    )?;
    let first = low_u32(
        read_arg(engine, ArgReg::Rdx, "glDrawArraysInstanced")?,
        "glDrawArraysInstanced first",
    )?;
    let count = low_u32(
        read_arg(engine, ArgReg::R8, "glDrawArraysInstanced")?,
        "glDrawArraysInstanced count",
    )?;
    let instance_count = low_u32(
        read_arg(engine, ArgReg::R9, "glDrawArraysInstanced")?,
        "glDrawArraysInstanced instancecount",
    )?;
    with_current_gl(|c| {
        render::arrays::gl_draw_arrays_instanced(
            c,
            mode,
            first,
            count,
            instance_count,
            &mut |va, buf| engine.mem_read(va, buf).is_ok(),
        )
    });
    ctx.finish(0)
}

/// `void glDrawElementsInstanced(GLenum mode, GLsizei count, GLenum type,
/// const void *indices, GLsizei instancecount)`.
pub(super) fn handle_gl_draw_elements_instanced(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mode = low_u32(
        read_arg(engine, ArgReg::Rcx, "glDrawElementsInstanced")?,
        "glDrawElementsInstanced mode",
    )?;
    let count = low_u32(
        read_arg(engine, ArgReg::Rdx, "glDrawElementsInstanced")?,
        "glDrawElementsInstanced count",
    )?;
    let index_type = low_u32(
        read_arg(engine, ArgReg::R8, "glDrawElementsInstanced")?,
        "glDrawElementsInstanced type",
    )?;
    let indices_va = read_arg(engine, ArgReg::R9, "glDrawElementsInstanced")?;
    let instance_count = low_u32(
        arg(engine, 4).context("failed to read glDrawElementsInstanced instancecount")?,
        "glDrawElementsInstanced instancecount",
    )?;
    with_current_gl(|c| {
        render::arrays::gl_draw_elements_instanced(
            c,
            mode,
            count,
            index_type,
            indices_va,
            instance_count,
            &mut |va, buf| engine.mem_read(va, buf).is_ok(),
        )
    });
    ctx.finish(0)
}

// ── Uniform buffers ─────────────────────────────────────────────────────

/// `void glBindBufferBase(GLenum target, GLuint index, GLuint buffer)`.
pub(super) fn handle_gl_bind_buffer_base(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glBindBufferBase")?,
        "glBindBufferBase target",
    )?;
    let index = low_u32(
        read_arg(engine, ArgReg::Rdx, "glBindBufferBase")?,
        "glBindBufferBase index",
    )?;
    let buffer = low_u32(
        read_arg(engine, ArgReg::R8, "glBindBufferBase")?,
        "glBindBufferBase buffer",
    )?;
    with_current_gl(|c| render::vao::gl_bind_buffer_base(c, target, index, buffer));
    ctx.finish(0)
}

/// `void glBindBufferRange(GLenum target, GLuint index, GLuint buffer,
/// GLintptr offset, GLsizeiptr size)`.
pub(super) fn handle_gl_bind_buffer_range(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let target = low_u32(
        read_arg(engine, ArgReg::Rcx, "glBindBufferRange")?,
        "glBindBufferRange target",
    )?;
    let index = low_u32(
        read_arg(engine, ArgReg::Rdx, "glBindBufferRange")?,
        "glBindBufferRange index",
    )?;
    let buffer = low_u32(
        read_arg(engine, ArgReg::R8, "glBindBufferRange")?,
        "glBindBufferRange buffer",
    )?;
    let offset = arg(engine, 4).context("failed to read glBindBufferRange offset")?;
    let size = arg(engine, 5).context("failed to read glBindBufferRange size")?;
    with_current_gl(|c| render::vao::gl_bind_buffer_range(c, target, index, buffer, offset, size));
    ctx.finish(0)
}

/// `GLuint glGetUniformBlockIndex(GLuint program, const GLchar *name)`.
pub(super) fn handle_gl_get_uniform_block_index(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let program = low_u32(
        read_arg(engine, ArgReg::Rcx, "glGetUniformBlockIndex")?,
        "glGetUniformBlockIndex program",
    )?;
    let name_va = read_arg(engine, ArgReg::Rdx, "glGetUniformBlockIndex")?;
    let name = crate::guest_string::read_ansi_lossy(engine, name_va, 256).unwrap_or_default();
    let index = with_current_gl(|c| render::vao::gl_get_uniform_block_index(c, program, &name))
        .unwrap_or(0);
    ctx.finish(u64::from(index))
}

/// `void glUniformBlockBinding(GLuint program, GLuint blockIndex,
/// GLuint blockBinding)`.
pub(super) fn handle_gl_uniform_block_binding(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let program = low_u32(
        read_arg(engine, ArgReg::Rcx, "glUniformBlockBinding")?,
        "glUniformBlockBinding program",
    )?;
    let block_index = low_u32(
        read_arg(engine, ArgReg::Rdx, "glUniformBlockBinding")?,
        "glUniformBlockBinding blockIndex",
    )?;
    let binding = low_u32(
        read_arg(engine, ArgReg::R8, "glUniformBlockBinding")?,
        "glUniformBlockBinding blockBinding",
    )?;
    with_current_gl(|c| render::vao::gl_uniform_block_binding(c, program, block_index, binding));
    ctx.finish(0)
}

// ── Shared helpers ──────────────────────────────────────────────────────

/// Write a `GLuint` name list into guest memory (a NULL pointer is ignored).
fn write_name_list(engine: &mut dyn wie_cpu::CpuEngine, va: u64, names: &[u32]) -> Result<()> {
    if va == 0 {
        return Ok(());
    }
    for (i, name) in names.iter().enumerate() {
        let offset = u64::try_from(i.saturating_mul(4)).unwrap_or(0);
        crate::guest_memory::write_u32(engine, va.wrapping_add(offset), *name)?;
    }
    Ok(())
}

/// Read a `GLuint` name list from guest memory (an unreadable span reads as
/// zeros, which the object store treats as "no such name").
fn read_name_list(engine: &mut dyn wie_cpu::CpuEngine, va: u64, count: u32) -> Vec<u32> {
    if va == 0 {
        return Vec::new();
    }
    let mut bytes = vec![0_u8; usize::try_from(count.saturating_mul(4)).unwrap_or(0)];
    if engine.mem_read(va, &mut bytes).is_err() {
        return Vec::new();
    }
    bytes
        .chunks(4)
        .map(|chunk| {
            let raw: [u8; 4] = chunk.try_into().unwrap_or([0; 4]);
            u32::from_le_bytes(raw)
        })
        .collect()
}
