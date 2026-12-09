//! The Metal binding plan.
//!
//! Naga numbers each argument space from zero per entry point, which would put a
//! constant buffer at `[[buffer(0)]]` — the slot Metal uses for vertex buffer 0.
//! So every resource is assigned an explicit Metal slot first, then given a
//! `(group, binding)` pair in plan order, which is what makes two compilations of
//! the same bytecode bind identically.

use naga::ResourceBinding;
use naga::back::msl;

use super::super::ir::{ShaderModule, TextureShape, UavKind};
use super::super::{
    AtomicBindingEntry, BindingEntry, CBV_BUFFER_BASE, ResourceBindingMap, SAMPLER_BASE,
    SRV_TEXTURE_BASE, ShaderError,
};

// ── Binding plan ─────────────────────────────────────────────────────────────

/// The Metal buffer slot the buffer-size table is bound to.
///
/// Metal allows 31 buffer arguments per function (0–30) and the plan hands
/// resources out from [`CBV_BUFFER_BASE`] upward, so the last index is reserved
/// for the lengths Naga's backend needs for runtime-sized arrays. A shader with
/// no such array never mentions it.
pub(super) const SIZES_BUFFER_SLOT: u32 = 30;

/// The resource declarations, ordered, with the Metal slot each one takes.
pub(super) struct BindingPlan {
    /// `(register, space, registers, slot)`.
    pub(super) constant_buffers: Vec<(u32, u32, u32, u32)>,
    /// `(register, space, shape, arrayed, slot)`.
    pub(super) textures: Vec<(u32, u32, TextureShape, bool, u32)>,
    /// `(register, space, stride, slot)`, stride in bytes.
    pub(super) uav_buffers: Vec<(u32, u32, u32, u32)>,
    /// `(register, space, signed, slot)`: the atomic views of buffer UAVs.
    pub(super) uav_atomics: Vec<(u32, u32, bool, u32)>,
    /// `(register, space, shape, slot)`.
    pub(super) uav_textures: Vec<(u32, u32, TextureShape, u32)>,
    /// `(register, space, slot)`.
    pub(super) samplers: Vec<(u32, u32, u32)>,
    /// The map handed back to the caller.
    pub(super) map: ResourceBindingMap,
}

/// Assign every resource its Metal slot.
///
/// The order is `(space, register)` within each category, and the categories
/// fill the buffer and texture namespaces in the order the module docs describe.
/// Sorting is what makes the answer independent of declaration order, so two
/// compilations of the same bytecode always bind alike.
pub(super) fn plan_bindings(module: &ShaderModule) -> BindingPlan {
    let mut map = ResourceBindingMap::default();

    let mut constant_buffers: Vec<(u32, u32, u32)> = module
        .constant_buffers
        .iter()
        .map(|buffer| {
            let registers = if buffer.registers != 0 {
                buffer.registers
            } else {
                module
                    .highest_register_read(buffer.register, buffer.space)
                    .map_or(1, |highest| highest.saturating_add(1))
            };
            (buffer.register, buffer.space, registers)
        })
        .collect();
    constant_buffers.sort_by_key(|(register, space, _)| (*space, *register));
    for (index, (register, space, _)) in constant_buffers.iter().enumerate() {
        map.constant_buffers.push(BindingEntry {
            register: *register,
            space: *space,
            metal_index: CBV_BUFFER_BASE.saturating_add(index as u32),
        });
    }
    let cbv_slots = constant_buffers.len() as u32;

    let mut uav_buffers: Vec<(u32, u32, u32)> = module
        .uavs
        .iter()
        .filter_map(|uav| match uav.kind {
            UavKind::Raw { stride } | UavKind::Structured { stride } => {
                Some((uav.register, uav.space, stride))
            }
            UavKind::Texture(_) => None,
        })
        .collect();
    uav_buffers.sort_by_key(|(register, space, _)| (*space, *register));
    for (index, (register, space, _)) in uav_buffers.iter().enumerate() {
        map.uav_buffers.push(BindingEntry {
            register: *register,
            space: *space,
            metal_index: CBV_BUFFER_BASE
                .saturating_add(cbv_slots)
                .saturating_add(index as u32),
        });
    }

    let uav_slots = uav_buffers.len() as u32;

    // The atomic views of those same buffers follow them, so a buffer keeps one
    // slot for its plain reads and one per atomic interpretation.
    let mut uav_atomics: Vec<(u32, u32, bool)> = module
        .atomic_uavs
        .iter()
        .flat_map(|atomic| {
            let mut views = Vec::new();
            if atomic.signed {
                views.push((atomic.register, atomic.space, true));
            }
            if atomic.unsigned {
                views.push((atomic.register, atomic.space, false));
            }
            views
        })
        .collect();
    uav_atomics.sort_by_key(|(register, space, signed)| (*space, *register, *signed));
    for (index, (register, space, signed)) in uav_atomics.iter().enumerate() {
        map.uav_atomics.push(AtomicBindingEntry {
            register: *register,
            space: *space,
            signed: *signed,
            metal_index: CBV_BUFFER_BASE
                .saturating_add(cbv_slots)
                .saturating_add(uav_slots)
                .saturating_add(index as u32),
        });
    }

    let mut textures: Vec<(u32, u32, TextureShape, bool)> = module
        .textures
        .iter()
        .map(|texture| {
            (
                texture.register,
                texture.space,
                texture.shape,
                texture.arrayed,
            )
        })
        .collect();
    textures.sort_by_key(|(register, space, ..)| (*space, *register));
    for (index, (register, space, ..)) in textures.iter().enumerate() {
        map.textures.push(BindingEntry {
            register: *register,
            space: *space,
            metal_index: SRV_TEXTURE_BASE.saturating_add(index as u32),
        });
    }
    let texture_slots = textures.len() as u32;

    let mut uav_textures: Vec<(u32, u32, TextureShape)> = module
        .uavs
        .iter()
        .filter_map(|uav| match uav.kind {
            UavKind::Texture(shape) => Some((uav.register, uav.space, shape)),
            _ => None,
        })
        .collect();
    uav_textures.sort_by_key(|(register, space, _)| (*space, *register));
    for (index, (register, space, _)) in uav_textures.iter().enumerate() {
        map.uav_textures.push(BindingEntry {
            register: *register,
            space: *space,
            metal_index: SRV_TEXTURE_BASE
                .saturating_add(texture_slots)
                .saturating_add(index as u32),
        });
    }

    let mut samplers: Vec<(u32, u32)> = module
        .samplers
        .iter()
        .map(|sampler| (sampler.register, sampler.space))
        .collect();
    samplers.sort_by_key(|(register, space)| (*space, *register));
    for (index, (register, space)) in samplers.iter().enumerate() {
        map.samplers.push(BindingEntry {
            register: *register,
            space: *space,
            metal_index: SAMPLER_BASE.saturating_add(index as u32),
        });
    }

    BindingPlan {
        constant_buffers: constant_buffers
            .iter()
            .enumerate()
            .map(|(index, (register, space, registers))| {
                (
                    *register,
                    *space,
                    *registers,
                    CBV_BUFFER_BASE.saturating_add(index as u32),
                )
            })
            .collect(),
        uav_atomics: uav_atomics
            .iter()
            .enumerate()
            .map(|(index, (register, space, signed))| {
                (
                    *register,
                    *space,
                    *signed,
                    CBV_BUFFER_BASE
                        .saturating_add(cbv_slots)
                        .saturating_add(uav_slots)
                        .saturating_add(index as u32),
                )
            })
            .collect(),
        textures: textures
            .iter()
            .enumerate()
            .map(|(index, (register, space, shape, arrayed))| {
                (
                    *register,
                    *space,
                    *shape,
                    *arrayed,
                    SRV_TEXTURE_BASE.saturating_add(index as u32),
                )
            })
            .collect(),
        uav_buffers: uav_buffers
            .iter()
            .enumerate()
            .map(|(index, (register, space, stride))| {
                (
                    *register,
                    *space,
                    *stride,
                    CBV_BUFFER_BASE
                        .saturating_add(cbv_slots)
                        .saturating_add(index as u32),
                )
            })
            .collect(),
        uav_textures: uav_textures
            .iter()
            .enumerate()
            .map(|(index, (register, space, shape))| {
                (
                    *register,
                    *space,
                    *shape,
                    SRV_TEXTURE_BASE
                        .saturating_add(texture_slots)
                        .saturating_add(index as u32),
                )
            })
            .collect(),
        samplers: samplers
            .iter()
            .enumerate()
            .map(|(index, (register, space))| {
                (*register, *space, SAMPLER_BASE.saturating_add(index as u32))
            })
            .collect(),
        map,
    }
}

/// Convert a Metal slot index into Naga's `Slot`.
pub(super) fn slot(index: u32) -> Result<msl::Slot, ShaderError> {
    msl::Slot::try_from(index).map_err(|_| ShaderError::Lowering {
        what: format!("Metal argument slot {index} does not fit"),
    })
}

/// The per-entry-point resource map: every `(group, binding)` pair the module
/// declares, with the Metal slot the plan assigned.
///
/// The numbering reproduces [`declare_resources`]' order exactly, which is why
/// both walk the same plan rather than the module's declarations.
pub(super) fn entry_point_map(
    plan: &BindingPlan,
    entry_point: &str,
) -> Result<msl::EntryPointResourceMap, ShaderError> {
    let mut bindings = msl::BindingMap::default();
    let mut binding_number = 0u32;
    let mut insert = |target: msl::BindTarget| {
        bindings.insert(
            ResourceBinding {
                group: 0,
                binding: binding_number,
            },
            target,
        );
        binding_number = binding_number.saturating_add(1);
    };
    for (_, _, _, metal) in &plan.constant_buffers {
        insert(msl::BindTarget {
            buffer: Some(slot(*metal)?),
            ..msl::BindTarget::default()
        });
    }
    for (_, _, _, metal) in &plan.uav_buffers {
        insert(msl::BindTarget {
            buffer: Some(slot(*metal)?),
            ..msl::BindTarget::default()
        });
    }
    for (_, _, _, metal) in &plan.uav_atomics {
        insert(msl::BindTarget {
            buffer: Some(slot(*metal)?),
            ..msl::BindTarget::default()
        });
    }
    for (_, _, _, _, metal) in &plan.textures {
        insert(msl::BindTarget {
            texture: Some(slot(*metal)?),
            ..msl::BindTarget::default()
        });
    }
    for (_, _, _, metal) in &plan.uav_textures {
        insert(msl::BindTarget {
            texture: Some(slot(*metal)?),
            ..msl::BindTarget::default()
        });
    }
    for (_, _, metal) in &plan.samplers {
        insert(msl::BindTarget {
            sampler: Some(msl::BindSamplerTarget::Resource(slot(*metal)?)),
            ..msl::BindTarget::default()
        });
    }
    let resources = msl::EntryPointResources {
        resources: bindings,
        // A UAV the guest sized at runtime becomes a runtime-sized array, and
        // Naga passes its length in a `_mslBufferSizes` argument. The slot is
        // reserved rather than allocated so a shader that uses no runtime array
        // simply does not name it.
        sizes_buffer: Some(slot(SIZES_BUFFER_SLOT)?),
        ..msl::EntryPointResources::default()
    };
    let mut map = msl::EntryPointResourceMap::default();
    // Naga keys the map on the entry point's *name*, and this module has one.
    map.insert(entry_point.to_string(), resources);
    Ok(map)
}
