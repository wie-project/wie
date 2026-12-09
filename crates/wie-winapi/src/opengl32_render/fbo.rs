// ── Framebuffer objects, renderbuffers, stencil state (GL 3.0) ──────────
//
// A framebuffer object names up to three attachments (colour, depth,
// stencil), each either a texture object or a renderbuffer. The renderer
// keeps ONE working set of target buffers on [`GlCtx`] — `width`, `height`,
// `backbuffer`, `depth`, `stencil`, the same fields the rasterizer has always
// written — and a user FBO BORROWS that slot while it is bound to the DRAW
// framebuffer:
//
//   bind(fbo)  flush the active target into its attachments, save the default
//              (window) target aside, install the FBO's working buffers.
//   bind(0)    flush into the attachments, restore the default target.
//
// Colour content therefore round-trips through the attachment: a texture
// bound as a colour attachment holds the rendered image (samplable in a later
// draw) and `glReadPixels` on a bound FBO reads exactly the pixels the
// attachments receive. Depth and stencil content lives on the FBO itself —
// texture objects here carry RGBA texels only — so a depth or stencil TEXTURE
// attachment is readable through `glReadPixels` but not samplable: the
// documented subset.
//
// Multisampled renderbuffers record their sample count and render
// single-sample (the software rasterizer has no MSAA); `glBlitFramebuffer`
// resolves layout, not samples.

use super::*;

// ── GL 3.0 constants ────────────────────────────────────────────────────

/// `GL_FRAMEBUFFER`.
pub(crate) const GL_FRAMEBUFFER: u32 = 0x8D40;
/// `GL_READ_FRAMEBUFFER`.
pub(crate) const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
/// `GL_DRAW_FRAMEBUFFER`.
pub(crate) const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
/// `GL_FRAMEBUFFER_BINDING` (the draw binding).
pub(crate) const GL_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
/// `GL_READ_FRAMEBUFFER_BINDING`.
pub(crate) const GL_READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
/// `GL_RENDERBUFFER`.
pub(crate) const GL_RENDERBUFFER: u32 = 0x8D41;
/// `GL_RENDERBUFFER_BINDING`.
pub(crate) const GL_RENDERBUFFER_BINDING: u32 = 0x8CA7;
/// `GL_COLOR_ATTACHMENT0`.
pub(crate) const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
/// `GL_DEPTH_ATTACHMENT`.
pub(crate) const GL_DEPTH_ATTACHMENT: u32 = 0x8D00;
/// `GL_STENCIL_ATTACHMENT`.
pub(crate) const GL_STENCIL_ATTACHMENT: u32 = 0x8D20;
/// `GL_DEPTH_STENCIL_ATTACHMENT`.
pub(crate) const GL_DEPTH_STENCIL_ATTACHMENT: u32 = 0x821A;
/// `GL_FRAMEBUFFER_COMPLETE`.
pub(crate) const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
/// `GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT`.
pub(crate) const GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT: u32 = 0x8CD6;
/// `GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT`.
pub(crate) const GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT: u32 = 0x8CD7;
/// `GL_FRAMEBUFFER_INCOMPLETE_DRAW_BUFFER`.
pub(crate) const GL_FRAMEBUFFER_INCOMPLETE_DRAW_BUFFER: u32 = 0x8CDB;
/// `GL_FRAMEBUFFER_UNSUPPORTED`.
pub(crate) const GL_FRAMEBUFFER_UNSUPPORTED: u32 = 0x8CDD;
/// `GL_NONE`.
pub(crate) const GL_NONE: u32 = 0;
/// `GL_DEPTH_COMPONENT`.
pub(crate) const GL_DEPTH_COMPONENT: u32 = 0x1902;
/// `GL_DEPTH_STENCIL`.
pub(crate) const GL_DEPTH_STENCIL: u32 = 0x84F9;
/// `GL_STENCIL_INDEX`.
pub(crate) const GL_STENCIL_INDEX: u32 = 0x1901;
/// `GL_DEPTH24_STENCIL8` / `GL_DEPTH_COMPONENT24` / `GL_STENCIL_INDEX8` —
/// accepted renderbuffer internal formats.
pub(crate) const GL_DEPTH24_STENCIL8: u32 = 0x88F0;
/// `GL_DEPTH_COMPONENT24`.
pub(crate) const GL_DEPTH_COMPONENT24: u32 = 0x81A6;
/// `GL_STENCIL_INDEX8`.
pub(crate) const GL_STENCIL_INDEX8: u32 = 0x8D48;
/// `GL_FLOAT` (depth readback type).
pub(crate) const GL_FLOAT: u32 = 0x1406;

// ── Stencil constants (gl.h) ────────────────────────────────────────────

/// `GL_STENCIL_TEST`.
pub(crate) const GL_STENCIL_TEST: u32 = 0x0B90;
/// `GL_STENCIL_BUFFER_BIT`.
pub(crate) const GL_STENCIL_BUFFER_BIT: u32 = 0x0000_0400;
/// `GL_KEEP`.
pub(crate) const GL_KEEP: u32 = 0x1E00;
/// `GL_INCR`.
pub(crate) const GL_INCR: u32 = 0x1E02;
/// `GL_DECR`.
pub(crate) const GL_DECR: u32 = 0x1E03;
/// `GL_INVERT`.
pub(crate) const GL_INVERT: u32 = 0x150A;
/// `GL_INCR_WRAP`.
pub(crate) const GL_INCR_WRAP: u32 = 0x8507;
/// `GL_DECR_WRAP`.
pub(crate) const GL_DECR_WRAP: u32 = 0x8508;
/// `GL_FRONT`.
pub(crate) const GL_FRONT: u32 = 0x0404;
/// `GL_BACK`.
pub(crate) const GL_BACK: u32 = 0x0405;

// ── Objects ─────────────────────────────────────────────────────────────

/// One framebuffer attachment — a texture level or a renderbuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attachment {
    /// A texture object bound at `level` (only level 0 stores storage here).
    Texture { id: u32, level: u32 },
    /// A renderbuffer object.
    Renderbuffer(u32),
}

/// A `glGenFramebuffers` object.
#[derive(Debug)]
pub(crate) struct FramebufferObject {
    /// GL framebuffer name (never 0).
    pub id: u32,
    /// `GL_COLOR_ATTACHMENT0`.
    pub color: Option<Attachment>,
    /// `GL_DEPTH_ATTACHMENT`.
    pub depth: Option<Attachment>,
    /// `GL_STENCIL_ATTACHMENT`.
    pub stencil: Option<Attachment>,
    /// `glDrawBuffers` state (`GL_NONE` = colour writes discarded).
    pub draw_buffers: Vec<u32>,
    /// Render-target width, established from the attachments.
    pub width: u32,
    /// Render-target height.
    pub height: u32,
    /// Depth content of the depth attachment (flushed on unbind).
    pub depth_pixels: Vec<f32>,
    /// Stencil content of the stencil attachment (flushed on unbind).
    pub stencil_pixels: Vec<u8>,
}

impl FramebufferObject {
    /// A fresh, attachment-less framebuffer (incomplete until attached).
    #[must_use]
    fn new(id: u32) -> Self {
        Self {
            id,
            color: None,
            depth: None,
            stencil: None,
            draw_buffers: vec![GL_COLOR_ATTACHMENT0],
            width: 0,
            height: 0,
            depth_pixels: Vec::new(),
            stencil_pixels: Vec::new(),
        }
    }

    /// True when at least one attachment is set.
    #[must_use]
    fn has_attachment(&self) -> bool {
        self.color.is_some() || self.depth.is_some() || self.stencil.is_some()
    }
}

/// Which attachment slot an `attachment` enum selects.
#[derive(Debug, Clone, Copy)]
enum AttachmentSlot {
    Color,
    Depth,
    Stencil,
    DepthStencil,
}

impl AttachmentSlot {
    /// Map a GL attachment enum to its slot (`None` = unsupported enum).
    fn parse(attachment: u32) -> Option<Self> {
        match attachment {
            GL_COLOR_ATTACHMENT0 => Some(Self::Color),
            GL_DEPTH_ATTACHMENT => Some(Self::Depth),
            GL_STENCIL_ATTACHMENT => Some(Self::Stencil),
            GL_DEPTH_STENCIL_ATTACHMENT => Some(Self::DepthStencil),
            _ => None,
        }
    }

    /// Store `slot` in the framebuffer's field(s) for this attachment.
    fn set(self, fbo: &mut FramebufferObject, slot: Option<Attachment>) {
        match self {
            Self::Color => fbo.color = slot,
            Self::Depth => fbo.depth = slot,
            Self::Stencil => fbo.stencil = slot,
            Self::DepthStencil => {
                fbo.depth = slot;
                fbo.stencil = slot;
            }
        }
    }
}

/// A `glGenRenderbuffers` object.
#[derive(Debug)]
pub(crate) struct RenderbufferObject {
    /// GL renderbuffer name (never 0).
    pub id: u32,
    /// Storage width (0 = no storage yet).
    pub width: u32,
    /// Storage height.
    pub height: u32,
    /// `glRenderbufferStorageMultisample` sample count (1 = single-sample).
    pub samples: u32,
    /// Declared internal format (`GL_RGBA`, `GL_DEPTH24_STENCIL8`, ...).
    pub format: u32,
    /// Colour texels (`0xAARRGGBB`, top row first); empty for depth formats.
    pub color: Vec<u32>,
}

/// The default (window) framebuffer, parked while a user FBO is bound.
#[derive(Debug)]
pub(crate) struct TargetBuffers {
    pub width: u32,
    pub height: u32,
    pub color: Vec<u32>,
    pub depth: Vec<f32>,
    pub stencil: Vec<u8>,
}

/// A detached copy of one framebuffer's contents.
#[derive(Debug)]
pub(crate) struct TargetSnapshot {
    pub width: u32,
    pub height: u32,
    pub color: Vec<u32>,
    pub depth: Vec<f32>,
    pub stencil: Vec<u8>,
}

/// Which stencil result triggered the per-fragment stencil operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StencilStage {
    /// The stencil comparison failed.
    Fail,
    /// The stencil comparison passed, the depth test failed.
    DepthFail,
    /// Both passed.
    Pass,
}

/// Per-face stencil state (`glStencilFunc*` / `glStencilOp*` / mask).
#[derive(Debug, Clone, Copy)]
pub(crate) struct StencilFace {
    /// Comparison function (`GL_ALWAYS` default).
    pub func: u32,
    /// Reference value the buffer is compared against.
    pub reference: i32,
    /// Comparison mask.
    pub value_mask: u32,
    /// Write mask.
    pub write_mask: u32,
    /// Op on stencil failure.
    pub sfail: u32,
    /// Op on depth-buffer failure.
    pub dpfail: u32,
    /// Op on success.
    pub dppass: u32,
}

impl Default for StencilFace {
    fn default() -> Self {
        Self {
            func: GL_ALWAYS,
            reference: 0,
            value_mask: 0xFFFF_FFFF,
            write_mask: 0xFFFF_FFFF,
            sfail: GL_KEEP,
            dpfail: GL_KEEP,
            dppass: GL_KEEP,
        }
    }
}

/// `GL_INVALID_INDEX` — the "no such uniform block" answer.
pub(crate) const GL_INVALID_INDEX: u32 = 0xFFFF_FFFF;

// ── Framebuffer objects ─────────────────────────────────────────────────

/// `glGenFramebuffers(n, framebuffers)` — allocate `n` names + objects.
pub(crate) fn gl_gen_framebuffers(ctx: &mut GlCtx, count: u32) -> Vec<u32> {
    let mut names = Vec::new();
    for _ in 0..count {
        let mut name = ctx.next_framebuffer_id;
        while name == 0 || ctx.framebuffers.iter().any(|f| f.id == name) {
            name = name.wrapping_add(1);
        }
        ctx.next_framebuffer_id = name.wrapping_add(1);
        ctx.framebuffers.push(FramebufferObject::new(name));
        names.push(name);
    }
    names
}

/// `glDeleteFramebuffers(n, framebuffers)` — unbind first, then remove.
pub(crate) fn gl_delete_framebuffers(ctx: &mut GlCtx, names: &[u32]) {
    for name in names {
        if ctx.bound_draw_fbo == *name {
            bind_draw_framebuffer(ctx, 0);
        }
        if ctx.bound_read_fbo == *name {
            ctx.bound_read_fbo = 0;
        }
        ctx.framebuffers.retain(|f| f.id != *name);
    }
}

/// `glBindFramebuffer(target, framebuffer)`.
pub(crate) fn gl_bind_framebuffer(ctx: &mut GlCtx, target: u32, name: u32) {
    match target {
        GL_FRAMEBUFFER => {
            bind_draw_framebuffer(ctx, name);
            if ctx.bound_draw_fbo == name {
                ctx.bound_read_fbo = name;
            }
        }
        GL_DRAW_FRAMEBUFFER => bind_draw_framebuffer(ctx, name),
        GL_READ_FRAMEBUFFER => {
            if name != 0 && !ctx.framebuffers.iter().any(|f| f.id == name) {
                ctx.set_error(GL_INVALID_OPERATION);
                return;
            }
            ctx.bound_read_fbo = name;
        }
        _ => ctx.set_error(GL_INVALID_ENUM),
    }
}

/// Move the DRAW target to `name`, flushing/restoring the working buffers.
fn bind_draw_framebuffer(ctx: &mut GlCtx, name: u32) {
    if name != 0 && !ctx.framebuffers.iter().any(|f| f.id == name) {
        ctx.set_error(GL_INVALID_OPERATION);
        return;
    }
    if ctx.bound_draw_fbo == name {
        return;
    }
    flush_draw_target(ctx);
    if name == 0 {
        if let Some(saved) = ctx.default_target.take() {
            ctx.width = saved.width;
            ctx.height = saved.height;
            ctx.backbuffer = saved.color;
            ctx.depth = saved.depth;
            ctx.stencil = saved.stencil;
        }
        // The default framebuffer always writes colour.
        ctx.color_writes = true;
    } else {
        if ctx.default_target.is_none() {
            ctx.default_target = Some(TargetBuffers {
                width: ctx.width,
                height: ctx.height,
                color: std::mem::take(&mut ctx.backbuffer),
                depth: std::mem::take(&mut ctx.depth),
                stencil: std::mem::take(&mut ctx.stencil),
            });
        }
        let (width, height, color, depth, stencil) = load_framebuffer_target(ctx, name);
        ctx.width = width;
        ctx.height = height;
        ctx.backbuffer = color;
        ctx.depth = depth;
        ctx.stencil = stencil;
        ctx.color_writes = draw_buffer_has_color(ctx, name);
    }
    ctx.bound_draw_fbo = name;
}

/// Whether the framebuffer's draw-buffer list names `GL_COLOR_ATTACHMENT0`.
#[must_use]
fn draw_buffer_has_color(ctx: &GlCtx, name: u32) -> bool {
    ctx.framebuffers
        .iter()
        .find(|f| f.id == name)
        .is_none_or(|f| {
            f.draw_buffers
                .first()
                .copied()
                .unwrap_or(GL_COLOR_ATTACHMENT0)
                != GL_NONE
        })
}

/// Flush the active working buffers into the bound FBO's attachments.
///
/// The working buffers are left EMPTY: every caller installs the next draw
/// target (the default framebuffer or another FBO) right after, so there is
/// nothing to restore and no buffer copy to pay for.
pub(crate) fn flush_draw_target(ctx: &mut GlCtx) {
    let name = ctx.bound_draw_fbo;
    if name == 0 {
        return;
    }
    let width = ctx.width;
    let height = ctx.height;
    // Take the buffers so the attachment writes can borrow the object tables.
    let color = std::mem::take(&mut ctx.backbuffer);
    let depth = std::mem::take(&mut ctx.depth);
    let stencil = std::mem::take(&mut ctx.stencil);
    let attachments = ctx
        .framebuffers
        .iter()
        .find(|f| f.id == name)
        .map_or((None, None, None), |f| (f.color, f.depth, f.stencil));
    write_color_attachment(
        attachments.0,
        &color,
        width,
        height,
        &mut ctx.textures,
        &mut ctx.renderbuffers,
    );
    if let Some(fbo) = ctx.framebuffers.iter_mut().find(|f| f.id == name) {
        fbo.width = width;
        fbo.height = height;
        if attachments.1.is_some() {
            fbo.depth_pixels = depth;
        }
        if attachments.2.is_some() {
            fbo.stencil_pixels = stencil;
        }
    }
}

/// Copy the working colour buffer into a colour attachment.
fn write_color_attachment(
    attachment: Option<Attachment>,
    pixels: &[u32],
    width: u32,
    height: u32,
    textures: &mut [TextureObject],
    renderbuffers: &mut [RenderbufferObject],
) {
    match attachment {
        Some(Attachment::Texture { id, .. }) => {
            if let Some(texture) = textures.iter_mut().find(|t| t.id == id) {
                texture.width = width;
                texture.height = height;
                texture.pixels.clear();
                texture.pixels.extend_from_slice(pixels);
            }
        }
        Some(Attachment::Renderbuffer(id)) => {
            if let Some(renderbuffer) = renderbuffers.iter_mut().find(|r| r.id == id) {
                renderbuffer.width = width;
                renderbuffer.height = height;
                renderbuffer.color.clear();
                renderbuffer.color.extend_from_slice(pixels);
            }
        }
        None => {}
    }
}

/// Install a framebuffer's working buffers (colour from the attachment, depth
/// and stencil from the FBO's own copies).
#[must_use]
fn load_framebuffer_target(ctx: &GlCtx, name: u32) -> (u32, u32, Vec<u32>, Vec<f32>, Vec<u8>) {
    let Some(fbo) = ctx.framebuffers.iter().find(|f| f.id == name) else {
        return (0, 0, Vec::new(), Vec::new(), Vec::new());
    };
    let width = fbo.width;
    let height = fbo.height;
    let pixel_count = usize::try_from(width.saturating_mul(height)).unwrap_or(0);
    let mut color = vec![0_u32; pixel_count];
    if let Some(attachment) = fbo.color
        && let Some(src) = attachment_color(attachment, &ctx.textures, &ctx.renderbuffers)
        && src.len() == pixel_count
    {
        color = src.to_vec();
    }
    // A fresh depth attachment starts at the far plane so geometry that has
    // not written depth is not clipped away (GL leaves it undefined).
    let mut depth = vec![1.0_f32; pixel_count];
    if fbo.depth_pixels.len() == pixel_count {
        depth = fbo.depth_pixels.clone();
    }
    let mut stencil = vec![0_u8; pixel_count];
    if fbo.stencil_pixels.len() == pixel_count {
        stencil = fbo.stencil_pixels.clone();
    }
    (width, height, color, depth, stencil)
}

/// The colour texels behind an attachment.
#[must_use]
fn attachment_color<'a>(
    attachment: Attachment,
    textures: &'a [TextureObject],
    renderbuffers: &'a [RenderbufferObject],
) -> Option<&'a [u32]> {
    match attachment {
        Attachment::Texture { id, .. } => textures
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.pixels.as_slice()),
        Attachment::Renderbuffer(id) => renderbuffers
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.color.as_slice()),
    }
}

/// `glFramebufferTexture2D(target, attachment, textarget, texture, level)`.
pub(crate) fn gl_framebuffer_texture_2d(
    ctx: &mut GlCtx,
    target: u32,
    attachment: u32,
    textarget: u32,
    texture: u32,
    level: u32,
) {
    if !matches!(
        target,
        GL_FRAMEBUFFER | GL_DRAW_FRAMEBUFFER | GL_READ_FRAMEBUFFER
    ) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    if textarget != GL_TEXTURE_2D {
        // Cube / 1D / rectangle attachments are outside the subset.
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    let name = ctx.bound_draw_fbo;
    if name == 0 {
        // The default framebuffer has no attachments.
        ctx.set_error(GL_INVALID_OPERATION);
        return;
    }
    if texture != 0 && !ctx.textures.iter().any(|t| t.id == texture) {
        // Attaching an undefined name creates the (storage-less) object, the
        // lenient shape apps expect when they attach before glTexImage2D.
        ctx.textures.push(TextureObject {
            id: texture,
            width: 0,
            height: 0,
            pixels: Vec::new(),
            min_filter: GL_NEAREST,
            mag_filter: GL_NEAREST,
            wrap_s: GL_REPEAT,
            wrap_t: GL_REPEAT,
        });
        ctx.rebuild_texture_index();
    }
    let Some(slot_kind) = AttachmentSlot::parse(attachment) else {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    };
    let slot = if texture == 0 {
        None
    } else {
        Some(Attachment::Texture { id: texture, level })
    };
    if let Some(fbo) = ctx.framebuffers.iter_mut().find(|f| f.id == name) {
        slot_kind.set(fbo, slot);
    }
    refresh_framebuffer_size(ctx, name);
}

/// `glFramebufferRenderbuffer(target, attachment, rbtarget, renderbuffer)`.
pub(crate) fn gl_framebuffer_renderbuffer(
    ctx: &mut GlCtx,
    target: u32,
    attachment: u32,
    rbtarget: u32,
    renderbuffer: u32,
) {
    if !matches!(
        target,
        GL_FRAMEBUFFER | GL_DRAW_FRAMEBUFFER | GL_READ_FRAMEBUFFER
    ) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    if rbtarget != GL_RENDERBUFFER {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    let name = ctx.bound_draw_fbo;
    if name == 0 {
        ctx.set_error(GL_INVALID_OPERATION);
        return;
    }
    let Some(slot_kind) = AttachmentSlot::parse(attachment) else {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    };
    let slot = (renderbuffer != 0).then_some(Attachment::Renderbuffer(renderbuffer));
    if let Some(fbo) = ctx.framebuffers.iter_mut().find(|f| f.id == name) {
        slot_kind.set(fbo, slot);
    }
    refresh_framebuffer_size(ctx, name);
}

/// Re-derive the framebuffer's render-target size from its attachments.
fn refresh_framebuffer_size(ctx: &mut GlCtx, name: u32) {
    let Some(fbo) = ctx.framebuffers.iter().find(|f| f.id == name) else {
        return;
    };
    let textures = &ctx.textures;
    let renderbuffers = &ctx.renderbuffers;
    let size_of = |attachment: Attachment| -> (u32, u32) {
        match attachment {
            Attachment::Texture { id, .. } => textures
                .iter()
                .find(|t| t.id == id)
                .map_or((0, 0), |t| (t.width, t.height)),
            Attachment::Renderbuffer(id) => renderbuffers
                .iter()
                .find(|r| r.id == id)
                .map_or((0, 0), |r| (r.width, r.height)),
        }
    };
    // The colour attachment owns the size; depth/stencil decide when there is
    // no colour attachment.
    let (width, height) = [fbo.color, fbo.depth, fbo.stencil]
        .into_iter()
        .flatten()
        .map(size_of)
        .find(|(w, h)| *w != 0 && *h != 0)
        .unwrap_or((0, 0));
    if let Some(fbo) = ctx.framebuffers.iter_mut().find(|f| f.id == name)
        && (fbo.width != width || fbo.height != height)
    {
        fbo.width = width;
        fbo.height = height;
        fbo.depth_pixels.clear();
        fbo.stencil_pixels.clear();
    }
    // Attaching to the framebuffer that is CURRENTLY being drawn into resizes
    // the live target: install fresh working buffers, or every later draw
    // would target the old (empty) size.
    if ctx.bound_draw_fbo == name && (ctx.width != width || ctx.height != height) {
        let (width, height, color, depth, stencil) = load_framebuffer_target(ctx, name);
        ctx.width = width;
        ctx.height = height;
        ctx.backbuffer = color;
        ctx.depth = depth;
        ctx.stencil = stencil;
    }
}

/// `glCheckFramebufferStatus(target)`.
pub(crate) fn gl_check_framebuffer_status(ctx: &mut GlCtx, target: u32) -> u32 {
    let name = match target {
        GL_FRAMEBUFFER | GL_DRAW_FRAMEBUFFER => ctx.bound_draw_fbo,
        GL_READ_FRAMEBUFFER => ctx.bound_read_fbo,
        _ => {
            ctx.set_error(GL_INVALID_ENUM);
            return 0;
        }
    };
    if name == 0 {
        // The default framebuffer is always complete.
        return GL_FRAMEBUFFER_COMPLETE;
    }
    let Some(fbo) = ctx.framebuffers.iter().find(|f| f.id == name) else {
        return GL_FRAMEBUFFER_COMPLETE;
    };
    if !fbo.has_attachment() {
        return GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT;
    }
    if fbo.width == 0 || fbo.height == 0 {
        return GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
    }
    // Draw buffers that name a missing colour attachment are incomplete.
    for draw_buffer in &fbo.draw_buffers {
        if *draw_buffer == GL_COLOR_ATTACHMENT0 && fbo.color.is_none() {
            return GL_FRAMEBUFFER_INCOMPLETE_DRAW_BUFFER;
        }
        if !matches!(*draw_buffer, GL_NONE | GL_COLOR_ATTACHMENT0) {
            return GL_FRAMEBUFFER_UNSUPPORTED;
        }
    }
    let textures = &ctx.textures;
    let renderbuffers = &ctx.renderbuffers;
    let size_of = |attachment: Attachment| -> (u32, u32) {
        match attachment {
            Attachment::Texture { id, .. } => textures
                .iter()
                .find(|t| t.id == id)
                .map_or((0, 0), |t| (t.width, t.height)),
            Attachment::Renderbuffer(id) => renderbuffers
                .iter()
                .find(|r| r.id == id)
                .map_or((0, 0), |r| (r.width, r.height)),
        }
    };
    for attachment in [fbo.color, fbo.depth, fbo.stencil].into_iter().flatten() {
        let (width, height) = size_of(attachment);
        if width == 0 || height == 0 || width != fbo.width || height != fbo.height {
            return GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
        }
    }
    GL_FRAMEBUFFER_COMPLETE
}

/// `glDrawBuffers(n, bufs)` — record the colour outputs on the bound FBO.
pub(crate) fn gl_draw_buffers(ctx: &mut GlCtx, buffers: &[u32]) {
    let name = ctx.bound_draw_fbo;
    if name == 0 {
        // The default framebuffer has a single back buffer; GL_BACK is legal.
        return;
    }
    if let Some(fbo) = ctx.framebuffers.iter_mut().find(|f| f.id == name) {
        fbo.draw_buffers.clear();
        fbo.draw_buffers.extend_from_slice(buffers);
    }
    ctx.color_writes = draw_buffer_has_color(ctx, name);
}

// ── Renderbuffers ───────────────────────────────────────────────────────

/// `glGenRenderbuffers(n, renderbuffers)`.
pub(crate) fn gl_gen_renderbuffers(ctx: &mut GlCtx, count: u32) -> Vec<u32> {
    let mut names = Vec::new();
    for _ in 0..count {
        let mut name = ctx.next_renderbuffer_id;
        while name == 0 || ctx.renderbuffers.iter().any(|r| r.id == name) {
            name = name.wrapping_add(1);
        }
        ctx.next_renderbuffer_id = name.wrapping_add(1);
        ctx.renderbuffers.push(RenderbufferObject {
            id: name,
            width: 0,
            height: 0,
            samples: 1,
            format: 0,
            color: Vec::new(),
        });
        names.push(name);
    }
    names
}

/// `glDeleteRenderbuffers(n, renderbuffers)`.
pub(crate) fn gl_delete_renderbuffers(ctx: &mut GlCtx, names: &[u32]) {
    for name in names {
        if ctx.bound_renderbuffer == *name {
            ctx.bound_renderbuffer = 0;
        }
        ctx.renderbuffers.retain(|r| r.id != *name);
    }
}

/// `glBindRenderbuffer(target, renderbuffer)`.
pub(crate) fn gl_bind_renderbuffer(ctx: &mut GlCtx, target: u32, name: u32) {
    if target != GL_RENDERBUFFER {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    if name != 0 && !ctx.renderbuffers.iter().any(|r| r.id == name) {
        // Binding a name with no object creates it (GL's name-only rule).
        ctx.renderbuffers.push(RenderbufferObject {
            id: name,
            width: 0,
            height: 0,
            samples: 1,
            format: 0,
            color: Vec::new(),
        });
    }
    ctx.bound_renderbuffer = name;
}

/// `glRenderbufferStorage(target, internalformat, width, height)`.
pub(crate) fn gl_renderbuffer_storage(
    ctx: &mut GlCtx,
    target: u32,
    format: u32,
    width: u32,
    height: u32,
) {
    gl_renderbuffer_storage_multisample(ctx, target, 1, format, width, height);
}

/// `glRenderbufferStorageMultisample(target, samples, internalformat, w, h)`.
pub(crate) fn gl_renderbuffer_storage_multisample(
    ctx: &mut GlCtx,
    target: u32,
    samples: u32,
    format: u32,
    width: u32,
    height: u32,
) {
    if target != GL_RENDERBUFFER {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    if !matches!(
        format,
        GL_RGBA
            | GL_RGB
            | GL_DEPTH_COMPONENT
            | GL_DEPTH24_STENCIL8
            | GL_DEPTH_COMPONENT24
            | GL_STENCIL_INDEX
            | GL_STENCIL_INDEX8
            | GL_DEPTH_STENCIL
    ) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    if samples == 0 || samples > MAX_SAMPLES {
        ctx.set_error(GL_INVALID_VALUE);
        return;
    }
    let name = ctx.bound_renderbuffer;
    let pixel_count = usize::try_from(width.saturating_mul(height)).unwrap_or(0);
    let Some(renderbuffer) = ctx.renderbuffers.iter_mut().find(|r| r.id == name) else {
        return;
    };
    renderbuffer.width = width;
    renderbuffer.height = height;
    renderbuffer.samples = samples;
    renderbuffer.format = format;
    renderbuffer.color = if matches!(format, GL_RGBA | GL_RGB) {
        vec![0; pixel_count]
    } else {
        Vec::new()
    };
}

// ── Blit ────────────────────────────────────────────────────────────────

/// `glBlitFramebuffer(srcX0, srcY0, srcX1, srcY1, dstX0, dstY0, dstX1, dstY1,
/// mask, filter)` — copy a rectangle from the READ framebuffer into the DRAW
/// framebuffer. `GL_LINEAR` filters colour (depth/stencil always snap).
pub(crate) fn gl_blit_framebuffer(
    ctx: &mut GlCtx,
    src: [i32; 4],
    dst: [i32; 4],
    mask: u32,
    filter: u32,
) {
    if !matches!(filter, GL_NEAREST | GL_LINEAR) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    let source = snapshot_read_target(ctx);
    if source.width == 0 || source.height == 0 || ctx.width == 0 || ctx.height == 0 {
        return;
    }
    // GL window coords count y from the bottom; the buffers are top-down, so
    // flip each rectangle once here.
    let src_h_gl = i32::try_from(source.height).unwrap_or(0);
    let dst_h_gl = i32::try_from(ctx.height).unwrap_or(0);
    let src_top = src_h_gl.saturating_sub(src[3]);
    let src_bottom = src_h_gl.saturating_sub(src[1]);
    let dst_top = dst_h_gl.saturating_sub(dst[3]);
    let dst_bottom = dst_h_gl.saturating_sub(dst[1]);
    let src_w = src[2].saturating_sub(src[0]);
    let src_h = src_bottom.saturating_sub(src_top);
    let dst_w = dst[2].saturating_sub(dst[0]);
    let dst_h = dst_bottom.saturating_sub(dst_top);
    if src_w <= 0 || src_h <= 0 || dst_w <= 0 || dst_h <= 0 {
        return;
    }
    let scaled = src_w != dst_w || src_h != dst_h;
    let target_w = i32::try_from(ctx.width).unwrap_or(0);
    let target_h = i32::try_from(ctx.height).unwrap_or(0);
    for row in 0..dst_h {
        let py = dst_top.saturating_add(row);
        if py < 0 || py >= target_h {
            continue;
        }
        let sy = src_top.saturating_add(row.saturating_mul(src_h) / dst_h);
        for col in 0..dst_w {
            let px = dst[0].saturating_add(col);
            if px < 0 || px >= target_w {
                continue;
            }
            let sx = src[0].saturating_add(col.saturating_mul(src_w) / dst_w);
            let Some(index) = pixel_index(ctx.width, px, py) else {
                continue;
            };
            let Some(src_index) = pixel_index(source.width, sx, sy) else {
                continue;
            };
            if mask & GL_COLOR_BUFFER_BIT != 0
                && ctx.color_writes
                && let Some(slot) = ctx.backbuffer.get_mut(index)
            {
                let texel = if filter == GL_LINEAR && scaled {
                    blend_2x2(&source, sx, sy)
                } else {
                    source.color.get(src_index).copied().unwrap_or(0)
                };
                *slot = texel;
            }
            if mask & GL_DEPTH_BUFFER_BIT != 0
                && let (Some(slot), Some(value)) =
                    (ctx.depth.get_mut(index), source.depth.get(src_index))
            {
                *slot = *value;
            }
            if mask & GL_STENCIL_BUFFER_BIT != 0
                && let (Some(slot), Some(value)) =
                    (ctx.stencil.get_mut(index), source.stencil.get(src_index))
            {
                *slot = *value;
            }
        }
    }
}

/// Linear-filter average of the 2×2 texels around `(sx, sy)`.
#[must_use]
fn blend_2x2(source: &TargetSnapshot, sx: i32, sy: i32) -> u32 {
    let mut r = 0_u32;
    let mut g = 0_u32;
    let mut b = 0_u32;
    let mut a = 0_u32;
    let mut samples = 0_u32;
    for dy in 0..2 {
        for dx in 0..2 {
            let Some(index) =
                pixel_index(source.width, sx.saturating_add(dx), sy.saturating_add(dy))
            else {
                continue;
            };
            let Some(texel) = source.color.get(index).copied() else {
                continue;
            };
            r = r.saturating_add((texel >> 16) & 0xFF);
            g = g.saturating_add((texel >> 8) & 0xFF);
            b = b.saturating_add(texel & 0xFF);
            a = a.saturating_add((texel >> 24) & 0xFF);
            samples = samples.saturating_add(1);
        }
    }
    if samples == 0 {
        return 0;
    }
    let mean = |sum: u32| sum / samples;
    (mean(a) << 24) | (mean(r) << 16) | (mean(g) << 8) | mean(b)
}

/// Row-major index of `(x, y)` in a `width`-wide buffer, or `None` off-buffer.
#[must_use]
fn pixel_index(width: u32, x: i32, y: i32) -> Option<usize> {
    if x < 0 || y < 0 {
        return None;
    }
    Some(
        usize::try_from(y)
            .ok()?
            .saturating_mul(usize::try_from(width).ok()?)
            .saturating_add(usize::try_from(x).ok()?),
    )
}

/// Snapshot the READ framebuffer's contents.
#[must_use]
pub(crate) fn snapshot_read_target(ctx: &GlCtx) -> TargetSnapshot {
    if ctx.bound_read_fbo == ctx.bound_draw_fbo {
        return TargetSnapshot {
            width: ctx.width,
            height: ctx.height,
            color: ctx.backbuffer.clone(),
            depth: ctx.depth.clone(),
            stencil: ctx.stencil.clone(),
        };
    }
    let (width, height, color, depth, stencil) = load_framebuffer_target(ctx, ctx.bound_read_fbo);
    TargetSnapshot {
        width,
        height,
        color,
        depth,
        stencil,
    }
}

// ── Stencil state + per-fragment stencil ────────────────────────────────

/// The stencil comparison for the fragment's face at `index`.
#[must_use]
pub(crate) fn stencil_pass(ctx: &GlCtx, front: bool, index: usize) -> bool {
    let face = if front {
        ctx.stencil_front
    } else {
        ctx.stencil_back
    };
    let Some(stored) = ctx.stencil.get(index).copied() else {
        return true;
    };
    stencil_compare(face.func, face.reference, stored, face.value_mask)
}

/// `(reference & mask) cmp (stored & mask)`.
#[must_use]
fn stencil_compare(func: u32, reference: i32, stored: u8, mask: u32) -> bool {
    let mask = mask & 0xFF;
    let reference = u32::from(stored_ref_byte(reference)) & mask;
    let stored = u32::from(stored) & mask;
    match func {
        GL_NEVER => false,
        GL_LESS => reference < stored,
        GL_EQUAL => reference == stored,
        GL_LEQUAL => reference <= stored,
        GL_GREATER => reference > stored,
        GL_GEQUAL => reference >= stored,
        GL_NOTEQUAL => reference != stored,
        // GL_ALWAYS and unknown funcs always pass.
        _ => true,
    }
}

/// The low stencil byte of a reference value.
#[must_use]
fn stored_ref_byte(reference: i32) -> u8 {
    u8::try_from(reference & 0xFF).unwrap_or(0)
}

/// Apply the face's operation for `stage` to the stencil buffer at `index`.
pub(crate) fn stencil_apply(ctx: &mut GlCtx, front: bool, index: usize, stage: StencilStage) {
    let face = if front {
        ctx.stencil_front
    } else {
        ctx.stencil_back
    };
    let op = match stage {
        StencilStage::Fail => face.sfail,
        StencilStage::DepthFail => face.dpfail,
        StencilStage::Pass => face.dppass,
    };
    let Some(current) = ctx.stencil.get(index).copied() else {
        return;
    };
    let next = match op {
        GL_KEEP => current,
        GL_ZERO => 0,
        GL_REPLACE => stored_ref_byte(face.reference),
        GL_INCR => current.saturating_add(1),
        GL_DECR => current.saturating_sub(1),
        GL_INVERT => !current,
        GL_INCR_WRAP => current.wrapping_add(1),
        GL_DECR_WRAP => current.wrapping_sub(1),
        _ => current,
    };
    let write_mask = stored_ref_byte(face.write_mask.cast_signed());
    let merged = (next & write_mask) | (current & !write_mask);
    if let Some(slot) = ctx.stencil.get_mut(index) {
        *slot = merged;
    }
}

/// Which faces a `*Separate` setter touches.
enum Faces {
    Front,
    Back,
    Both,
}

impl Faces {
    fn parse(face: u32) -> Option<Self> {
        match face {
            GL_FRONT => Some(Self::Front),
            GL_BACK => Some(Self::Back),
            GL_FRONT_AND_BACK => Some(Self::Both),
            _ => None,
        }
    }

    /// Apply `f` to the selected faces.
    fn each(self, ctx: &mut GlCtx, f: impl Fn(&mut StencilFace)) {
        match self {
            Self::Front => f(&mut ctx.stencil_front),
            Self::Back => f(&mut ctx.stencil_back),
            Self::Both => {
                f(&mut ctx.stencil_front);
                f(&mut ctx.stencil_back);
            }
        }
    }
}

/// `glStencilFunc(func, ref, mask)`.
pub(crate) fn gl_stencil_func(ctx: &mut GlCtx, func: u32, reference: i32, mask: u32) {
    if !is_stencil_func(func) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    Faces::Both.each(ctx, |face| {
        face.func = func;
        face.reference = reference;
        face.value_mask = mask;
    });
}

/// `glStencilFuncSeparate(face, func, ref, mask)`.
pub(crate) fn gl_stencil_func_separate(
    ctx: &mut GlCtx,
    face: u32,
    func: u32,
    reference: i32,
    mask: u32,
) {
    let Some(faces) = Faces::parse(face) else {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    };
    if !is_stencil_func(func) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    faces.each(ctx, |state| {
        state.func = func;
        state.reference = reference;
        state.value_mask = mask;
    });
}

/// `glStencilOp(sfail, dpfail, dppass)`.
pub(crate) fn gl_stencil_op(ctx: &mut GlCtx, sfail: u32, dpfail: u32, dppass: u32) {
    if !is_stencil_op(sfail) || !is_stencil_op(dpfail) || !is_stencil_op(dppass) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    Faces::Both.each(ctx, |face| {
        face.sfail = sfail;
        face.dpfail = dpfail;
        face.dppass = dppass;
    });
}

/// `glStencilOpSeparate(face, sfail, dpfail, dppass)`.
pub(crate) fn gl_stencil_op_separate(
    ctx: &mut GlCtx,
    face: u32,
    sfail: u32,
    dpfail: u32,
    dppass: u32,
) {
    let Some(faces) = Faces::parse(face) else {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    };
    if !is_stencil_op(sfail) || !is_stencil_op(dpfail) || !is_stencil_op(dppass) {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    faces.each(ctx, |state| {
        state.sfail = sfail;
        state.dpfail = dpfail;
        state.dppass = dppass;
    });
}

/// `glStencilMask(mask)`.
pub(crate) fn gl_stencil_mask(ctx: &mut GlCtx, mask: u32) {
    Faces::Both.each(ctx, |face| face.write_mask = mask);
}

/// `glStencilMaskSeparate(face, mask)`.
pub(crate) fn gl_stencil_mask_separate(ctx: &mut GlCtx, face: u32, mask: u32) {
    let Some(faces) = Faces::parse(face) else {
        ctx.set_error(GL_INVALID_ENUM);
        return;
    };
    faces.each(ctx, |state| state.write_mask = mask);
}

/// `glClearStencil(s)`.
pub(crate) fn gl_clear_stencil(ctx: &mut GlCtx, value: i32) {
    ctx.clear_stencil = stored_ref_byte(value);
}

/// A `GL_NEVER`..`GL_ALWAYS` comparison function.
#[must_use]
fn is_stencil_func(func: u32) -> bool {
    matches!(
        func,
        GL_NEVER
            | GL_LESS
            | GL_EQUAL
            | GL_LEQUAL
            | GL_GREATER
            | GL_NOTEQUAL
            | GL_GEQUAL
            | GL_ALWAYS
    )
}

/// One of the eight `glStencilOp` operations.
#[must_use]
fn is_stencil_op(op: u32) -> bool {
    matches!(
        op,
        GL_KEEP
            | GL_ZERO
            | GL_REPLACE
            | GL_INCR
            | GL_DECR
            | GL_INVERT
            | GL_INCR_WRAP
            | GL_DECR_WRAP
    )
}
