//! Dynamic buffers: contents that stay in the guest until a command needs them.
//!
//! A guest maps a large dynamic buffer with `WRITE_DISCARD`, writes the few
//! vertices of one draw, unmaps it and draws. Copying the buffer at every
//! `Unmap` moves megabytes to draw kilobytes, so the block `Map` handed out is
//! kept: a command copies out the bytes it reads and no more, and the next
//! `Map` hands out the same block.

use std::ops::Range;

use anyhow::Result;

use super::formats::index_size;
use super::state::{Bindings, Command, D3d11State, DrawArgs, ResourceKind, ResourceRecord};
use crate::HandlerContext;

/// `D3D11_USAGE_DYNAMIC`.
const USAGE_DYNAMIC: u32 = 2;
/// `D3D11_PRIMITIVE_TOPOLOGY_LINESTRIP` and `_TRIANGLESTRIP`: an index of all
/// ones restarts the strip instead of naming a vertex.
const STRIPS: [u32; 2] = [3, 5];

/// The block a dynamic buffer's maps hand out, kept from one map to the next.
#[derive(Debug, Clone, Default)]
pub(crate) struct DynamicBlock {
    /// Guest VA, or 0 before the first map.
    pub(crate) guest: u64,
    /// The block holds contents the mirror lacks, outside [`Self::copied`].
    pub(crate) newer: bool,
    /// The part of the mirror that is current while [`Self::newer`] holds.
    pub(crate) copied: Range<usize>,
}

/// The parts of `want` on either side of `have`, once `have` is extended to
/// cover it; `want` itself when nothing is there yet.
pub(super) fn missing(have: &Range<usize>, want: &Range<usize>) -> [Range<usize>; 2] {
    if have.is_empty() {
        return [want.clone(), 0..0];
    }
    [
        want.start.min(have.start)..have.start,
        have.end..want.end.max(have.end),
    ]
}

/// `have` extended to cover `want`.
pub(super) fn covering(have: &Range<usize>, want: &Range<usize>) -> Range<usize> {
    if have.is_empty() {
        return want.clone();
    }
    have.start.min(want.start)..have.end.max(want.end)
}

impl ResourceRecord {
    /// Whether a map of this resource can keep its block: a dynamic buffer,
    /// which the GPU never writes.
    pub(super) fn keeps_block(&self) -> bool {
        self.kind == ResourceKind::Buffer && self.usage == USAGE_DYNAMIC && !self.gpu_newer
    }

    /// The bytes of the mirror that are current.
    pub(super) fn current(&self) -> Range<usize> {
        if self.block.newer {
            self.block.copied.clone()
        } else {
            0..self.bytes.len()
        }
    }

    /// The guest wrote the block, after a discard or beside what is in use.
    pub(super) fn block_written(&mut self, discard: bool) {
        self.block.newer = true;
        self.block.copied = 0..0;
        self.version = self.version.wrapping_add(1);
        if discard {
            self.generation = self.version;
        }
    }
}

/// Copy `want` (or everything) of a dynamic buffer from its block to the mirror.
pub(super) fn copy_out(
    ctx: &mut HandlerContext<'_>,
    resource: u64,
    want: Option<Range<usize>>,
) -> Result<()> {
    let Some(record) = ctx.state.d3d11().resource_mut(resource) else {
        return Ok(());
    };
    if !record.block.newer {
        return Ok(());
    }
    let len = record.total_bytes();
    let whole = want.is_none();
    let want = want.map_or(0..len, |want| want.start.min(len)..want.end.min(len));
    record.ensure_mirror();
    for part in missing(&record.block.copied, &want) {
        let address = u64::try_from(part.start).unwrap_or(0) + record.block.guest;
        if let Some(target) = record.bytes.get_mut(part)
            && !target.is_empty()
        {
            crate::guest_memory::read_bytes(&mut *ctx.engine, address, target)?;
        }
    }
    record.block.copied = covering(&record.block.copied, &want);
    if whole {
        record.block.newer = false;
    }
    Ok(())
}

/// Bring what `commands` read of dynamic buffers into their mirrors.
pub(super) fn copy_out_for(ctx: &mut HandlerContext<'_>, commands: &[Command]) -> Result<()> {
    for command in commands {
        let (bindings, args) = match command {
            Command::Draw { bindings, args } => (bindings, Some(*args)),
            Command::DrawIndirect {
                bindings, buffer, ..
            }
            | Command::DispatchIndirect {
                bindings, buffer, ..
            } => {
                copy_out(ctx, *buffer, None)?;
                (bindings, None)
            }
            Command::Dispatch { bindings, .. } => (bindings, None),
            _ => continue,
        };
        // A pre-pass reads vertices one by one, through the mirror.
        let args = args.filter(|_| {
            bindings.geometry.shader.is_none()
                && bindings.hull.shader.is_none()
                && bindings.domain.shader.is_none()
        });
        copy_out_streams(ctx, bindings, args)?;
        for resource in other_buffers(bindings, ctx.state.d3d11()) {
            copy_out(ctx, resource, None)?;
        }
    }
    Ok(())
}

/// The dynamic buffers `bindings` name besides the vertex and index streams.
fn other_buffers(bindings: &Bindings, state: &D3d11State) -> Vec<u64> {
    let stages = [&bindings.geometry, &bindings.hull, &bindings.domain];
    let constants = bindings
        .constant_buffers
        .iter()
        .chain(stages.map(|stage| &stage.constant_buffers))
        .flatten()
        .copied();
    let views = bindings
        .shader_resources
        .iter()
        .chain(stages.map(|stage| &stage.shader_resources))
        .flatten()
        .filter_map(|view| state.view(*view).map(|view| view.resource));
    constants
        .chain(views)
        .filter(|resource| is_newer(*resource, state))
        .collect()
}

/// Whether `resource` is a dynamic buffer whose mirror is behind its block.
fn is_newer(resource: u64, state: &D3d11State) -> bool {
    state
        .resource(resource)
        .is_some_and(|record| record.block.newer)
}

/// Copy out the indices and vertices a draw reads; everything without `args`.
fn copy_out_streams(
    ctx: &mut HandlerContext<'_>,
    bindings: &Bindings,
    args: Option<DrawArgs>,
) -> Result<()> {
    if let Some((resource, format, offset)) = bindings.index_buffer {
        let used = args.map(|args| {
            if args.indexed {
                index_bytes(args, format, offset)
            } else {
                0..0
            }
        });
        copy_out(ctx, resource, used)?;
    }
    let state = ctx.state.d3d11();
    if !bindings
        .vertex_buffers
        .iter()
        .any(|(resource, _, _)| is_newer(*resource, state))
    {
        return Ok(());
    }
    let vertices = args.and_then(|args| vertices_of(args, bindings, state));
    let elements = bindings
        .input_layout
        .and_then(|layout| state.input_layout(layout))
        .unwrap_or(&[])
        .to_vec();
    for (slot, (resource, stride, offset)) in (0_u32..).zip(&bindings.vertex_buffers) {
        let per_vertex = !elements
            .iter()
            .any(|element| element.slot == slot && element.per_instance);
        let used = vertices
            .as_ref()
            .filter(|_| per_vertex && *stride != 0)
            .map(|vertices| {
                let at = |vertex: usize| {
                    vertex
                        .saturating_mul(size(*stride))
                        .saturating_add(size(*offset))
                };
                at(vertices.start)..at(vertices.end)
            });
        copy_out(ctx, *resource, used)?;
    }
    Ok(())
}

/// The bytes of the index buffer an indexed draw reads.
fn index_bytes(args: DrawArgs, format: u32, offset: u32) -> Range<usize> {
    let width = usize::try_from(index_size(format)).unwrap_or(4);
    let start = size(args.start_index)
        .saturating_mul(width)
        .saturating_add(size(offset));
    start..start.saturating_add(size(args.index_count).saturating_mul(width))
}

/// The vertices a draw fetches, or `None` when they cannot be told.
fn vertices_of(args: DrawArgs, bindings: &Bindings, state: &D3d11State) -> Option<Range<usize>> {
    if !args.indexed {
        let start = size(args.vertex_start);
        return Some(start..start.saturating_add(size(args.vertex_count)));
    }
    let (resource, format, offset) = bindings.index_buffer?;
    let record = state.resource(resource)?;
    let indices = record.bytes.get(index_bytes(args, format, offset))?;
    let restart = STRIPS.contains(&bindings.topology);
    let (lowest, highest) = if index_size(format) == 2 {
        let (pairs, _) = indices.as_chunks::<2>();
        bounds(
            pairs
                .iter()
                .map(|bytes| u16::from_le_bytes(*bytes))
                .filter(|index| !restart || *index != u16::MAX)
                .map(u32::from),
        )
    } else {
        let (words, _) = indices.as_chunks::<4>();
        bounds(
            words
                .iter()
                .map(|bytes| u32::from_le_bytes(*bytes))
                .filter(|index| !restart || *index != u32::MAX),
        )
    }?;
    // `BaseVertexLocation` is signed.
    let base = i64::from(args.vertex_start.cast_signed());
    let start = usize::try_from(base + i64::from(lowest)).ok()?;
    let end = usize::try_from(base + i64::from(highest) + 1).ok()?;
    Some(start..end)
}

/// The lowest and highest of `indices`.
fn bounds(indices: impl Iterator<Item = u32>) -> Option<(u32, u32)> {
    indices.fold(None, |found, index| {
        let (lowest, highest) = found.unwrap_or((index, index));
        Some((lowest.min(index), highest.max(index)))
    })
}

/// A guest's 32-bit count as a host size.
fn size(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::{covering, missing};

    #[test]
    fn a_range_grows_by_the_parts_it_lacks() {
        assert_eq!(missing(&(0..0), &(8..16)), [8..16, 0..0]);
        assert_eq!(missing(&(8..16), &(4..20)), [4..8, 16..20]);
        assert!(
            missing(&(8..16), &(10..12))
                .iter()
                .all(|part| part.is_empty())
        );
        assert_eq!(covering(&(8..16), &(20..24)), 8..24);
        assert_eq!(covering(&(0..0), &(20..24)), 20..24);
    }
}
