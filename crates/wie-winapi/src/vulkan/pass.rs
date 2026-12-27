//! Render passes and framebuffers, both reduced to what one Metal pass needs.

use anyhow::Result;
use safe_metal::texture::PixelFormat;

use super::{
    Fields, HandlerContext, VulkanState, WinApiHandlerResult, arg, finish_with_id, format,
    offset_of, u32_at, u64_at,
};

/// `VK_ATTACHMENT_UNUSED`.
const UNUSED: u32 = u32::MAX;

/// `VkAttachmentLoadOp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadOp {
    Load,
    Clear,
    DontCare,
}

impl LoadOp {
    pub(crate) fn from_vk(value: u32) -> Self {
        match value {
            // `VK_ATTACHMENT_LOAD_OP_NONE_KHR` promises not to touch the contents.
            0 | 1_000_400_000 => Self::Load,
            1 => Self::Clear,
            _ => Self::DontCare,
        }
    }
}

/// One attachment of a render pass.
#[derive(Debug, Clone, Copy)]
struct AttachmentInfo {
    format: Option<PixelFormat>,
    load: LoadOp,
    stencil_load: LoadOp,
}

/// Which attachments one subpass uses.
#[derive(Debug, Clone, Default)]
struct Subpass {
    colors: Vec<u32>,
    resolves: Vec<u32>,
    depth: u32,
}

/// One `VkRenderPass`.
#[derive(Debug)]
pub(crate) struct RenderPass {
    attachments: Vec<AttachmentInfo>,
    subpasses: Vec<Subpass>,
}

/// The attachment formats a pipeline draws into.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TargetFormats {
    pub(crate) colors: Vec<Option<PixelFormat>>,
    pub(crate) depth_stencil: Option<PixelFormat>,
}

/// One `VkFramebuffer`.
#[derive(Debug)]
pub(crate) struct Framebuffer {
    pub(crate) views: Vec<u64>,
}

/// One image view a pass draws into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Target {
    pub(crate) view: u64,
    /// The view a multisampled target is resolved into at the end, or 0.
    pub(crate) resolve: u64,
    pub(crate) load: LoadOp,
    pub(crate) stencil_load: LoadOp,
    /// The bytes of its `VkClearValue`.
    pub(crate) clear: [u8; 16],
}

/// `VkRect2D`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Rect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// One pass as it is encoded: a subpass, or a `vkCmdBeginRendering` scope.
#[derive(Debug, Clone, Default)]
pub(crate) struct PassBegin {
    pub(crate) colors: Vec<Option<Target>>,
    pub(crate) depth_stencil: Option<Target>,
    pub(crate) area: Rect,
}

impl RenderPass {
    pub(crate) fn formats(&self, subpass: u32) -> TargetFormats {
        let format = |index: &u32| {
            let index = usize::try_from(*index).ok()?;
            self.attachments.get(index)?.format
        };
        let subpass = usize::try_from(subpass).unwrap_or(0);
        self.subpasses
            .get(subpass)
            .map(|subpass| TargetFormats {
                colors: subpass.colors.iter().map(format).collect(),
                depth_stencil: format(&subpass.depth),
            })
            .unwrap_or_default()
    }

    /// What each subpass draws into, in order. An attachment is loaded or
    /// cleared by the first subpass that uses it and kept by the others.
    pub(crate) fn passes(
        &self,
        framebuffer: &Framebuffer,
        area: Rect,
        clears: &[[u8; 16]],
    ) -> Vec<PassBegin> {
        let mut seen = vec![false; self.attachments.len()];
        let mut target = |attachment: u32, resolve: u32| {
            let index = usize::try_from(attachment).ok()?;
            let info = self.attachments.get(index)?;
            let first = !std::mem::replace(seen.get_mut(index)?, true);
            let later = |load| if first { load } else { LoadOp::Load };
            let resolve = usize::try_from(resolve).unwrap_or(usize::MAX);
            Some(Target {
                view: framebuffer.views.get(index).copied()?,
                resolve: framebuffer.views.get(resolve).copied().unwrap_or(0),
                load: later(info.load),
                stencil_load: later(info.stencil_load),
                clear: clears.get(index).copied().unwrap_or_default(),
            })
        };
        let mut passes = Vec::with_capacity(self.subpasses.len());
        for subpass in &self.subpasses {
            let mut colors = Vec::with_capacity(subpass.colors.len());
            for (index, attachment) in subpass.colors.iter().enumerate() {
                let resolve = subpass.resolves.get(index).copied().unwrap_or(UNUSED);
                colors.push(target(*attachment, resolve));
            }
            passes.push(PassBegin {
                colors,
                depth_stencil: target(subpass.depth, UNUSED),
                area,
            });
        }
        passes
    }
}

/// Where the fields of `VkRenderPassCreateInfo` and of its second version are.
struct Version {
    attachment_size: u64,
    /// The format, the two load operations.
    attachment_fields: [usize; 3],
    subpass_size: u64,
    /// The colour count, then the colour, resolve and depth reference lists.
    subpass_fields: [usize; 4],
    reference_size: u64,
    /// Where a reference has its attachment number.
    reference_field: u64,
}

const VERSION_1: Version = Version {
    attachment_size: 36,
    attachment_fields: [4, 12, 20],
    subpass_size: 72,
    subpass_fields: [24, 32, 40, 48],
    reference_size: 8,
    reference_field: 0,
};

const VERSION_2: Version = Version {
    attachment_size: 56,
    attachment_fields: [20, 28, 36],
    subpass_size: 88,
    subpass_fields: [40, 48, 56, 64],
    reference_size: 32,
    reference_field: 16,
};

fn create_render_pass(
    ctx: &mut HandlerContext<'_>,
    version: &Version,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<48>::read(ctx.engine, info)?;
    let mut attachments = Vec::new();
    for index in 0..u64::from(info.u32(20)) {
        let base = offset_of(info.u64(24), index * version.attachment_size);
        // Both versions fit; the first is shorter than what is read, but the
        // bytes after its last element are the guest's too.
        let entry = Fields::<36>::read(ctx.engine, base)?;
        let stencil = u32_at(
            ctx.engine,
            base,
            u64::try_from(version.attachment_fields[2]).unwrap_or(0),
        )?;
        attachments.push(AttachmentInfo {
            format: format::lookup(entry.u32(version.attachment_fields[0]))
                .map(|format| format.pixel),
            load: LoadOp::from_vk(entry.u32(version.attachment_fields[1])),
            stencil_load: LoadOp::from_vk(stencil),
        });
    }
    let mut subpasses = Vec::new();
    for index in 0..u64::from(info.u32(32)) {
        let base = offset_of(info.u64(40), index * version.subpass_size);
        let entry = Fields::<72>::read(ctx.engine, base)?;
        let [count, colors, resolves, depth] = version.subpass_fields;
        let count = u64::from(entry.u32(count));
        let mut references = |list: u64, count: u64| -> Result<Vec<u32>> {
            let mut found = Vec::new();
            if list != 0 {
                for index in 0..count {
                    let offset = index * version.reference_size + version.reference_field;
                    found.push(u32_at(ctx.engine, list, offset)?);
                }
            }
            Ok(found)
        };
        subpasses.push(Subpass {
            colors: references(entry.u64(colors), count)?,
            resolves: references(entry.u64(resolves), count)?,
            depth: references(entry.u64(depth), 1)?
                .first()
                .copied()
                .unwrap_or(UNUSED),
        });
    }
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.render_passes.insert(
        id,
        RenderPass {
            attachments,
            subpasses,
        },
    );
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkCreateRenderPass`.
pub(crate) fn handle_vk_create_render_pass(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    create_render_pass(ctx, &VERSION_1)
}

/// Handles `vulkan-1.dll!vkCreateRenderPass2`.
pub(crate) fn handle_vk_create_render_pass2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    create_render_pass(ctx, &VERSION_2)
}

/// Handles `vulkan-1.dll!vkCreateFramebuffer`.
pub(crate) fn handle_vk_create_framebuffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<64>::read(ctx.engine, info)?;
    let mut views = Vec::new();
    for index in 0..u64::from(info.u32(32)) {
        views.push(u64_at(ctx.engine, info.u64(40), index * 8)?);
    }
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.framebuffers.insert(id, Framebuffer { views });
    finish_with_id(ctx, out, id)
}

/// Read a `VkRenderPassBeginInfo` into the passes it stands for.
pub(crate) fn read_begin(ctx: &mut HandlerContext<'_>, info: u64) -> Result<Vec<PassBegin>> {
    let info = Fields::<64>::read(ctx.engine, info)?;
    let mut clears = Vec::new();
    for index in 0..u64::from(info.u32(48)) {
        let value = Fields::<16>::read(ctx.engine, offset_of(info.u64(56), index * 16))?;
        clears.push(value.bytes());
    }
    let state: &VulkanState = ctx.state.vulkan();
    let (Some(pass), Some(framebuffer)) = (
        state.render_passes.get(&info.u64(16)),
        state.framebuffers.get(&info.u64(24)),
    ) else {
        return Ok(Vec::new());
    };
    Ok(pass.passes(framebuffer, info.rect(32), &clears))
}

/// Read a `VkRenderingInfo`.
pub(crate) fn read_rendering(ctx: &mut HandlerContext<'_>, info: u64) -> Result<PassBegin> {
    let info = Fields::<72>::read(ctx.engine, info)?;
    let mut target = |address: u64| -> Result<Option<Target>> {
        if address == 0 {
            return Ok(None);
        }
        let entry = Fields::<72>::read(ctx.engine, address)?;
        if entry.u64(16) == 0 {
            return Ok(None);
        }
        let mut clear = [0_u8; 16];
        for (index, chunk) in clear.chunks_exact_mut(4).enumerate() {
            chunk.copy_from_slice(&entry.u32(52 + index * 4).to_le_bytes());
        }
        let load = LoadOp::from_vk(entry.u32(44));
        Ok(Some(Target {
            view: entry.u64(16),
            resolve: if entry.u32(28) == 0 { 0 } else { entry.u64(32) },
            load,
            stencil_load: load,
            clear,
        }))
    };
    let mut colors = Vec::new();
    for index in 0..u64::from(info.u32(44)) {
        colors.push(target(offset_of(info.u64(48), index * 72))?);
    }
    let depth = target(info.u64(56))?;
    let stencil = target(info.u64(64))?;
    Ok(PassBegin {
        colors,
        depth_stencil: match (depth, stencil) {
            (Some(depth), Some(stencil)) => {
                let mut both = depth;
                both.stencil_load = stencil.stencil_load;
                if let (Some(into), Some(from)) =
                    (both.clear.get_mut(4..8), stencil.clear.get(4..8))
                {
                    into.copy_from_slice(from);
                }
                Some(both)
            }
            (depth, stencil) => depth.or(stencil),
        },
        area: info.rect(20),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The second subpass keeps what the first one drew.
    #[test]
    fn an_attachment_is_cleared_by_its_first_subpass_only() {
        let pass = RenderPass {
            attachments: vec![AttachmentInfo {
                format: Some(PixelFormat::Rgba8Unorm),
                load: LoadOp::Clear,
                stencil_load: LoadOp::DontCare,
            }],
            subpasses: vec![
                Subpass {
                    colors: vec![0],
                    resolves: Vec::new(),
                    depth: UNUSED,
                },
                Subpass {
                    colors: vec![UNUSED, 0],
                    resolves: Vec::new(),
                    depth: UNUSED,
                },
            ],
        };
        let framebuffer = Framebuffer { views: vec![9] };
        let passes = pass.passes(&framebuffer, Rect::default(), &[[1; 16]]);
        let loads: Vec<_> = passes
            .iter()
            .map(|pass| {
                let colors = pass.colors.iter();
                colors.map(|color| color.map(|color| color.load)).collect()
            })
            .collect::<Vec<Vec<_>>>();
        assert_eq!(
            loads,
            [vec![Some(LoadOp::Clear)], vec![None, Some(LoadOp::Load)]]
        );
        assert_eq!(
            pass.formats(1).colors,
            [None, Some(PixelFormat::Rgba8Unorm)]
        );
    }
}
