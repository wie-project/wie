//! Descriptor set layouts, pools and sets, and pipeline layouts.

use std::sync::Arc;

use anyhow::Result;

use super::memory::WHOLE_SIZE;
use super::spirv::{DEPTH_HALF, SAMPLER_HALF};
use super::{
    Fields, HandlerContext, VK_ERROR_INITIALIZATION_FAILED, WinApiHandlerResult, arg,
    finish_result, finish_success, finish_with_id, offset_of, u32_arg, u64_at, write_u64,
};

/// `VkDescriptorType`, as far as sets treat the types differently.
fn is_dynamic(descriptor_type: u32) -> bool {
    // `UNIFORM_BUFFER_DYNAMIC` and `STORAGE_BUFFER_DYNAMIC`.
    matches!(descriptor_type, 8 | 9)
}

/// One binding of a layout.
#[derive(Debug, Clone)]
struct LayoutBinding {
    binding: u32,
    descriptor_type: u32,
    count: u32,
    /// Its first descriptor in a set, and its first dynamic offset.
    first: u32,
    first_dynamic: u32,
    immutable_samplers: Vec<u64>,
}

/// One `VkDescriptorSetLayout`.
#[derive(Debug, Default)]
pub(crate) struct SetLayout {
    /// Sorted by binding.
    bindings: Vec<LayoutBinding>,
    descriptors: u32,
    pub(crate) dynamic_offsets: u32,
}

impl SetLayout {
    fn new(mut bindings: Vec<LayoutBinding>) -> Self {
        // Dynamic offsets are given in binding order.
        bindings.sort_by_key(|binding| binding.binding);
        let (mut descriptors, mut dynamic_offsets) = (0_u32, 0_u32);
        for binding in &mut bindings {
            binding.first = descriptors;
            binding.first_dynamic = dynamic_offsets;
            descriptors = descriptors.saturating_add(binding.count);
            if is_dynamic(binding.descriptor_type) {
                dynamic_offsets = dynamic_offsets.saturating_add(binding.count);
            }
        }
        Self {
            bindings,
            descriptors,
            dynamic_offsets,
        }
    }

    fn find(&self, binding: u32) -> Option<&LayoutBinding> {
        let index = self
            .bindings
            .binary_search_by_key(&binding, |entry| entry.binding)
            .ok()?;
        self.bindings.get(index)
    }
}

/// What one descriptor names. The ids are looked up when a command uses them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Descriptor {
    #[default]
    Empty,
    Buffer {
        buffer: u64,
        offset: u64,
        /// `VK_WHOLE_SIZE` for the rest of the buffer.
        range: u64,
    },
    Image {
        view: u64,
        sampler: u64,
    },
}

/// One `VkDescriptorSet`.
#[derive(Debug)]
pub(crate) struct DescriptorSet {
    pub(crate) layout: Arc<SetLayout>,
    descriptors: Vec<Descriptor>,
}

impl DescriptorSet {
    fn new(layout: Arc<SetLayout>) -> Self {
        let count = usize::try_from(layout.descriptors).unwrap_or(0);
        let mut descriptors = vec![Descriptor::Empty; count];
        for binding in &layout.bindings {
            for (index, sampler) in (binding.first..).zip(&binding.immutable_samplers) {
                let index = usize::try_from(index).unwrap_or(usize::MAX);
                if let Some(slot) = descriptors.get_mut(index) {
                    *slot = Descriptor::Image {
                        view: 0,
                        sampler: *sampler,
                    };
                }
            }
        }
        Self {
            layout,
            descriptors,
        }
    }

    /// The descriptor a shader reads at `element` of `binding`, and which of the
    /// set's dynamic offsets applies to it.
    pub(crate) fn read(&self, binding: u32, element: u32) -> Option<(Descriptor, Option<u32>)> {
        // One half of a combined image sampler, or of an image.
        let binding = binding & !(SAMPLER_HALF | DEPTH_HALF);
        let entry = self.layout.find(binding)?;
        if element >= entry.count {
            return None;
        }
        let index = usize::try_from(entry.first.checked_add(element)?).ok()?;
        let dynamic =
            is_dynamic(entry.descriptor_type).then(|| entry.first_dynamic.saturating_add(element));
        Some((*self.descriptors.get(index)?, dynamic))
    }

    /// Where element `element` of `binding` is. An element past the binding's
    /// last is the next binding's, as `vkUpdateDescriptorSets` allows.
    fn position(&self, binding: u32, element: u32) -> Option<usize> {
        let first = self.layout.find(binding)?.first;
        usize::try_from(first.checked_add(element)?).ok()
    }

    fn write(&mut self, binding: u32, element: u32, mut value: Descriptor) {
        let immutable = self
            .layout
            .find(binding)
            .is_some_and(|entry| !entry.immutable_samplers.is_empty());
        let Some(slot) = self
            .position(binding, element)
            .and_then(|index| self.descriptors.get_mut(index))
        else {
            return;
        };
        if immutable
            && let Descriptor::Image { sampler: kept, .. } = *slot
            && let Descriptor::Image { sampler, .. } = &mut value
        {
            *sampler = kept;
        }
        *slot = value;
    }
}

/// One `VkDescriptorPool`: the sets made from it. It has no limit of its own,
/// which a guest cannot tell from a pool that was large enough.
#[derive(Debug, Default)]
pub(crate) struct DescriptorPool {
    sets: Vec<u64>,
}

/// Handles `vulkan-1.dll!vkCreateDescriptorSetLayout`.
pub(crate) fn handle_vk_create_descriptor_set_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const SAMPLER: u32 = 0;
    const COMBINED_IMAGE_SAMPLER: u32 = 1;
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<32>::read(ctx.engine, info)?;
    let (count, list) = (info.u32(20), info.u64(24));
    let mut bindings = Vec::new();
    for index in 0..u64::from(count) {
        let entry = Fields::<24>::read(ctx.engine, offset_of(list, index * 24))?;
        let (descriptor_type, count, samplers) = (entry.u32(4), entry.u32(8), entry.u64(16));
        let mut immutable_samplers = Vec::new();
        if samplers != 0 && matches!(descriptor_type, SAMPLER | COMBINED_IMAGE_SAMPLER) {
            for element in 0..u64::from(count) {
                immutable_samplers.push(u64_at(ctx.engine, samplers, element * 8)?);
            }
        }
        bindings.push(LayoutBinding {
            binding: entry.u32(0),
            descriptor_type,
            count,
            first: 0,
            first_dynamic: 0,
            immutable_samplers,
        });
    }
    let state = ctx.state.vulkan();
    let id = state.next_id();
    let layout = Arc::new(SetLayout::new(bindings));
    state.set_layouts.insert(id, layout);
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkCreateDescriptorPool`.
pub(crate) fn handle_vk_create_descriptor_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 3)?;
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.descriptor_pools.insert(id, DescriptorPool::default());
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkDestroyDescriptorPool`.
pub(crate) fn handle_vk_destroy_descriptor_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let pool = arg(ctx.engine, 1)?;
    let state = ctx.state.vulkan();
    if let Some(pool) = state.descriptor_pools.remove(&pool) {
        for set in pool.sets {
            state.descriptor_sets.remove(&set);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkResetDescriptorPool`.
pub(crate) fn handle_vk_reset_descriptor_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let pool = arg(ctx.engine, 1)?;
    let state = ctx.state.vulkan();
    if let Some(pool) = state.descriptor_pools.get_mut(&pool) {
        for set in pool.sets.drain(..) {
            state.descriptor_sets.remove(&set);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkAllocateDescriptorSets`.
pub(crate) fn handle_vk_allocate_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let info = Fields::<40>::read(ctx.engine, info)?;
    let (pool, count, layouts) = (info.u64(16), info.u32(24), info.u64(32));
    for index in 0..u64::from(count) {
        let layout = u64_at(ctx.engine, layouts, index * 8)?;
        let state = ctx.state.vulkan();
        let id = state.next_id();
        let (Some(layout), Some(pool)) = (
            state.set_layouts.get(&layout),
            state.descriptor_pools.get_mut(&pool),
        ) else {
            return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
        };
        let set = DescriptorSet::new(Arc::clone(layout));
        pool.sets.push(id);
        state.descriptor_sets.insert(id, set);
        write_u64(ctx.engine, offset_of(out, index * 8), id)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkFreeDescriptorSets`.
pub(crate) fn handle_vk_free_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (pool, count, list) = (arg(ctx.engine, 1)?, u32_arg(ctx, 2)?, arg(ctx.engine, 3)?);
    for index in 0..u64::from(count) {
        let set = u64_at(ctx.engine, list, index * 8)?;
        let state = ctx.state.vulkan();
        state.descriptor_sets.remove(&set);
        if let Some(pool) = state.descriptor_pools.get_mut(&pool) {
            pool.sets.retain(|kept| *kept != set);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkUpdateDescriptorSets`.
pub(crate) fn handle_vk_update_descriptor_sets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (writes, write_list) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    let (copies, copy_list) = (u32_arg(ctx, 3)?, arg(ctx.engine, 4)?);
    for index in 0..u64::from(writes) {
        let write = Fields::<64>::read(ctx.engine, offset_of(write_list, index * 64))?;
        let (set, binding, element) = (write.u64(16), write.u32(24), write.u32(28));
        let (count, descriptor_type) = (write.u32(32), write.u32(36));
        for item in 0..count {
            let value = read_descriptor(ctx, &write, descriptor_type, u64::from(item))?;
            if let Some(set) = ctx.state.vulkan().descriptor_sets.get_mut(&set) {
                set.write(binding, element.saturating_add(item), value);
            }
        }
    }
    for index in 0..u64::from(copies) {
        let copy = Fields::<56>::read(ctx.engine, offset_of(copy_list, index * 56))?;
        let sets = &mut ctx.state.vulkan().descriptor_sets;
        for item in 0..copy.u32(48) {
            let value = sets.get(&copy.u64(16)).and_then(|set| {
                let index = set.position(copy.u32(24), copy.u32(28).saturating_add(item))?;
                set.descriptors.get(index).copied()
            });
            if let (Some(value), Some(set)) = (value, sets.get_mut(&copy.u64(32))) {
                set.write(copy.u32(40), copy.u32(44).saturating_add(item), value);
            }
        }
    }
    finish_success(ctx)
}

/// Element `item` of the array a `VkWriteDescriptorSet` points to.
fn read_descriptor(
    ctx: &mut HandlerContext<'_>,
    write: &Fields<64>,
    descriptor_type: u32,
    item: u64,
) -> Result<Descriptor> {
    Ok(match descriptor_type {
        // Uniform and storage buffers, dynamic or not.
        6..=9 => {
            let info = Fields::<24>::read(ctx.engine, offset_of(write.u64(48), item * 24))?;
            Descriptor::Buffer {
                buffer: info.u64(0),
                offset: info.u64(8),
                range: info.u64(16),
            }
        }
        // Samplers and images, together or apart.
        0..=3 | 10 => {
            let info = Fields::<24>::read(ctx.engine, offset_of(write.u64(40), item * 24))?;
            Descriptor::Image {
                sampler: info.u64(0),
                view: info.u64(8),
            }
        }
        _ => Descriptor::Empty,
    })
}

impl Descriptor {
    /// How many bytes of its buffer a buffer descriptor covers.
    pub(crate) fn length(range: u64, buffer_size: u64, offset: u64) -> u64 {
        let left = buffer_size.saturating_sub(offset);
        if range == WHOLE_SIZE {
            left
        } else {
            range.min(left)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(binding: u32, descriptor_type: u32, count: u32) -> LayoutBinding {
        LayoutBinding {
            binding,
            descriptor_type,
            count,
            first: 0,
            first_dynamic: 0,
            immutable_samplers: Vec::new(),
        }
    }

    /// Dynamic offsets go to the dynamic bindings in binding order, whatever
    /// order the layout listed them in.
    #[test]
    fn dynamic_offsets_follow_the_binding_numbers() {
        let layout = Arc::new(SetLayout::new(vec![
            binding(5, 8, 1),
            binding(0, 1, 1),
            binding(3, 9, 1),
        ]));
        assert_eq!(layout.dynamic_offsets, 2);
        let set = DescriptorSet::new(layout);
        assert_eq!(set.read(3, 0), Some((Descriptor::Empty, Some(0))));
        assert_eq!(set.read(5, 0), Some((Descriptor::Empty, Some(1))));
        assert_eq!(set.read(0, 0), Some((Descriptor::Empty, None)));
        assert_eq!(set.read(1, 0), None);
    }

    /// A shader reads both halves of a combined image sampler from the one
    /// descriptor the guest wrote, and an immutable sampler outlives the write.
    #[test]
    fn a_combined_image_sampler_is_one_descriptor() {
        let mut fixed = binding(2, 1, 1);
        fixed.immutable_samplers.push(77);
        let mut set = DescriptorSet::new(Arc::new(SetLayout::new(vec![binding(1, 1, 1), fixed])));
        let value = Descriptor::Image {
            view: 10,
            sampler: 20,
        };
        set.write(1, 0, value);
        assert_eq!(set.read(1, 0), Some((value, None)));
        assert_eq!(set.read(1 + SAMPLER_HALF, 0), Some((value, None)));
        set.write(2, 0, value);
        let kept = Descriptor::Image {
            view: 10,
            sampler: 77,
        };
        assert_eq!(set.read(2, 0), Some((kept, None)));
    }
}
