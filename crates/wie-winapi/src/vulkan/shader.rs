//! SPIR-V modules and their translation to the Metal shading language.
//!
//! `vkCreateShaderModule` parses; the translation waits for the pipeline, because
//! it depends on what the pipeline says: its specialization constants, whether it
//! draws points, and how many buffer slots its vertices take. Metal's compiler
//! only ever sees naga's output, and [`crate::gpu::libraries`] keeps what it made.

use std::sync::Arc;

use anyhow::{Context, Result};
use naga::back::msl;
use naga::valid::{ModuleInfo, ValidationFlags, Validator};
use safe_metal::library::Function;

use super::{
    Fields, HandlerContext, VK_ERROR_INITIALIZATION_FAILED, VK_ERROR_UNKNOWN, WinApiHandlerResult,
    arg, bytes_at, finish_result, finish_with_id, spirv,
};

/// Metal's buffer slots, from the top: the push constants, then the lengths naga
/// needs to check an index into a runtime-sized array.
pub(crate) const PUSH_CONSTANT_SLOT: u32 = 30;
pub(crate) const SIZES_SLOT: u32 = 29;
/// The slots below are for vertex buffers, then for descriptors.
const BUFFER_SLOTS: u32 = SIZES_SLOT;
const TEXTURE_SLOTS: u32 = 31;
const SAMPLER_SLOTS: u32 = 16;

/// Which of Metal's argument tables a binding is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotKind {
    Buffer,
    Texture,
    Sampler,
}

/// One descriptor a stage reads, and the Metal slot it reads it from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slot {
    pub(crate) set: u32,
    pub(crate) binding: u32,
    pub(crate) kind: SlotKind,
    pub(crate) index: u32,
}

/// One `VkShaderModule`.
pub(crate) struct ShaderModule {
    module: naga::Module,
    info: ModuleInfo,
}

impl std::fmt::Debug for ShaderModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShaderModule")
            .field("entry_points", &self.module.entry_points.len())
            .finish_non_exhaustive()
    }
}

/// What a pipeline asks of one stage.
#[derive(Debug, Clone)]
pub(crate) struct StageRequest {
    pub(crate) stage: naga::ShaderStage,
    pub(crate) entry: String,
    /// The first buffer slot vertex buffers leave free.
    pub(crate) first_buffer: u32,
    /// Whether the pipeline draws points, whose size Metal then wants written.
    pub(crate) points: bool,
    pub(crate) constants: naga::back::PipelineConstants,
}

/// One translated stage.
#[derive(Debug)]
pub(crate) struct Stage {
    pub(crate) source: String,
    pub(crate) function: String,
    pub(crate) slots: Vec<Slot>,
    /// The set and binding of every buffer whose length goes in
    /// [`SIZES_SLOT`], in order. Empty when the stage needs none.
    pub(crate) sizes: Vec<(u32, u32)>,
    pub(crate) push_constants: bool,
    pub(crate) workgroup: [u32; 3],
}

impl ShaderModule {
    /// Parse the bytes of a SPIR-V module.
    pub(crate) fn parse(code: &[u8]) -> Result<Self, String> {
        let words: Vec<u32> = code
            .chunks_exact(4)
            .map(|word| u32::from_le_bytes(word.try_into().unwrap_or_default()))
            .collect();
        let words = spirv::prepare(words);
        let options = naga::front::spv::Options {
            strict_capabilities: false,
            ..naga::front::spv::Options::default()
        };
        let module = naga::front::spv::Frontend::new(words.into_iter(), &options)
            .parse()
            .map_err(|error| format!("SPIR-V parse: {error}"))?;
        Self::new(module)
    }

    /// Take a module some front end made.
    pub(crate) fn new(module: naga::Module) -> Result<Self, String> {
        // Vulkan and OpenGL leave a derivative in non-uniform control flow
        // undefined; they do not forbid it.
        let flags = ValidationFlags::all() - ValidationFlags::CONTROL_FLOW_UNIFORMITY;
        let info = Validator::new(flags, msl::supported_capabilities())
            .validate(&module)
            .map_err(|error| format!("shader validation: {error:?}"))?;
        Ok(Self { module, info })
    }

    /// The value of a specialization constant, from the bytes of its
    /// `VkSpecializationMapEntry`.
    pub(crate) fn constant(&self, id: u32, bytes: &[u8]) -> Option<f64> {
        let id = u16::try_from(id).ok()?;
        let mut overrides = self.module.overrides.iter();
        let (_, constant) = overrides.find(|(_, constant)| constant.id == Some(id))?;
        let naga::TypeInner::Scalar(scalar) = self.module.types[constant.ty].inner else {
            return None;
        };
        let word = <[u8; 4]>::try_from(bytes.get(..4)?).ok()?;
        Some(match scalar.kind {
            naga::ScalarKind::Float => f32::from_le_bytes(word).into(),
            naga::ScalarKind::Sint => i32::from_le_bytes(word).into(),
            _ => u32::from_le_bytes(word).into(),
        })
    }

    /// Translate one entry point.
    pub(crate) fn translate(&self, request: &StageRequest) -> Result<Stage, String> {
        let wanted = (request.stage, request.entry.as_str());
        let (module, info) = naga::back::pipeline_constants::process_overrides(
            &self.module,
            &self.info,
            Some(wanted),
            &request.constants,
        )
        .map_err(|error| format!("specialization constants: {error}"))?;
        let (index, entry) = module
            .entry_points
            .iter()
            .enumerate()
            .find(|(_, entry)| (entry.stage, entry.name.as_str()) == wanted)
            .ok_or_else(|| format!("no {:?} entry point {}", request.stage, request.entry))?;
        let used = info.get_entry_point(index);
        let is_used = |handle: naga::Handle<naga::GlobalVariable>| !used[handle].is_empty();

        let slots = assign_slots(&module, is_used, request.first_buffer)?;
        let push_constants = module.global_variables.iter().any(|(handle, global)| {
            global.space == naga::AddressSpace::Immediate && is_used(handle)
        });
        let sizes = module
            .global_variables
            .iter()
            .filter(|(_, global)| {
                module.types[global.ty]
                    .inner
                    .needs_host_buffer_byte_size(&module.types)
            })
            .map(|(_, global)| {
                let binding = global.binding.unwrap_or(naga::ResourceBinding {
                    group: u32::MAX,
                    binding: 0,
                });
                (binding.group, binding.binding)
            })
            .collect();

        let resources = msl::EntryPointResources {
            resources: bind_targets(&slots)?,
            immediates_buffer: Some(slot_number(PUSH_CONSTANT_SLOT)?),
            sizes_buffer: Some(slot_number(SIZES_SLOT)?),
        };
        // An index outside its array reads zero, as `robustBufferAccess` says.
        let checked = naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite;
        let options = msl::Options {
            lang_version: (3, 0),
            per_entry_point_map: [(entry.name.clone(), resources)].into_iter().collect(),
            fake_missing_bindings: false,
            bounds_check_policies: naga::proc::BoundsCheckPolicies {
                index: checked,
                buffer: checked,
                image_load: checked,
                binding_array: checked,
            },
            zero_initialize_workgroup_memory: false,
            ..msl::Options::default()
        };
        let pipeline = msl::PipelineOptions {
            entry_point: Some((request.stage, request.entry.clone())),
            allow_and_force_point_size: request.points,
            ..msl::PipelineOptions::default()
        };
        let (source, names) = msl::write_string(&module, &info, &options, &pipeline)
            .map_err(|error| format!("Metal output: {error}"))?;
        let function = names
            .entry_point_names
            .into_iter()
            .next()
            .ok_or("Metal output has no entry point")?
            .map_err(|error| format!("entry point {}: {error}", request.entry))?;
        Ok(Stage {
            source,
            function,
            slots,
            sizes,
            push_constants,
            workgroup: entry.workgroup_size,
        })
    }
}

impl Stage {
    /// The compiled function.
    pub(crate) fn compile(&self) -> Result<Function, String> {
        let library = crate::gpu::libraries::library(&self.source).map_err(|error| {
            tracing::debug!(target: "wiegui", source = %self.source, "Metal refused a shader");
            format!("Metal compile: {error}")
        })?;
        library
            .function(&self.function)
            .map_err(|error| format!("Metal function {}: {error}", self.function))
    }
}

/// Give every descriptor the entry point uses the next free slot of its table.
fn assign_slots(
    module: &naga::Module,
    is_used: impl Fn(naga::Handle<naga::GlobalVariable>) -> bool,
    first_buffer: u32,
) -> Result<Vec<Slot>, String> {
    let mut slots = Vec::new();
    let (mut buffers, mut textures, mut samplers) = (first_buffer, 0, 0);
    for (handle, global) in module.global_variables.iter() {
        let Some(binding) = global.binding.filter(|_| is_used(handle)) else {
            continue;
        };
        let (kind, next, limit) = match module.types[global.ty].inner {
            naga::TypeInner::Image { .. } => (SlotKind::Texture, &mut textures, TEXTURE_SLOTS),
            naga::TypeInner::Sampler { .. } => (SlotKind::Sampler, &mut samplers, SAMPLER_SLOTS),
            // shortcut: Metal takes these through an argument buffer; write one
            // when a program that indexes its descriptors comes up.
            naga::TypeInner::BindingArray { .. } => {
                return Err("arrays of descriptors are not implemented".to_owned());
            }
            _ => (SlotKind::Buffer, &mut buffers, BUFFER_SLOTS),
        };
        if *next >= limit {
            return Err(format!("more than {limit} {kind:?} slots"));
        }
        slots.push(Slot {
            set: binding.group,
            binding: binding.binding,
            kind,
            index: *next,
        });
        *next = next.saturating_add(1);
    }
    Ok(slots)
}

fn slot_number(index: u32) -> Result<msl::Slot, String> {
    msl::Slot::try_from(index).map_err(|_| format!("Metal slot {index} is out of range"))
}

fn bind_targets(slots: &[Slot]) -> Result<msl::BindingMap, String> {
    let mut map = msl::BindingMap::default();
    for slot in slots {
        let number = slot_number(slot.index)?;
        let mut target = msl::BindTarget::default();
        match slot.kind {
            SlotKind::Buffer => {
                target.buffer = Some(number);
                target.mutable = true;
            }
            SlotKind::Texture => {
                target.texture = Some(number);
                target.mutable = true;
            }
            SlotKind::Sampler => target.sampler = Some(msl::BindSamplerTarget::Resource(number)),
        }
        let binding = naga::ResourceBinding {
            group: slot.set,
            binding: slot.binding,
        };
        map.insert(binding, target);
    }
    Ok(map)
}

/// Handles `vulkan-1.dll!vkCreateShaderModule`.
pub(crate) fn handle_vk_create_shader_module(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// No module comes near; it keeps a bad size from taking the host's memory.
    const LARGEST: u64 = 64 << 20;
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<40>::read(ctx.engine, info)?;
    let (size, code) = (info.u64(24), info.u64(32));
    if code == 0 || size == 0 || size > LARGEST || !size.is_multiple_of(4) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let size = usize::try_from(size).context("shader size")?;
    let code = bytes_at(ctx.engine, code, 0, size)?;
    // Programs make their shaders on several threads: let the others go on.
    ctx.unlocked(
        move |_| ShaderModule::parse(&code),
        move |ctx, parsed| match parsed {
            Ok(module) => {
                let state = ctx.state.vulkan();
                let id = state.next_id();
                state.shader_modules.insert(id, Arc::new(module));
                finish_with_id(ctx, out, id)
            }
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, size, "vkCreateShaderModule");
                finish_result(ctx, VK_ERROR_UNKNOWN)
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::spirv::{SAMPLER_HALF, fixtures};
    use super::*;

    fn stage(code: &[u8], stage: naga::ShaderStage, constant: Option<(u32, f32)>) -> Stage {
        let module = ShaderModule::parse(code).expect("a module");
        let mut constants = naga::back::PipelineConstants::default();
        if let Some((id, value)) = constant {
            let value = module.constant(id, &value.to_le_bytes()).expect("its id");
            constants.insert(id.to_string(), value);
        }
        module
            .translate(&StageRequest {
                stage,
                entry: "main".to_owned(),
                first_buffer: 0,
                points: false,
                constants,
            })
            .expect("a stage")
    }

    /// What the guest's shader does, the GPU does: SPIR-V to a real dispatch,
    /// with the specialization constant the pipeline gives.
    #[test]
    fn a_kernel_runs_on_the_gpu() {
        let Some(gpu) = crate::gpu::shared_gpu() else {
            return;
        };
        let device = gpu.device();
        let shared = safe_metal::buffer::StorageMode::Shared;
        let compute = naga::ShaderStage::Compute;
        for (constant, added) in [(None, 1.0_f32), (Some((7, 2.5)), 2.5)] {
            let stage = stage(&fixtures::add_kernel(), compute, constant);
            assert_eq!(stage.workgroup, [64, 1, 1]);
            assert_eq!(stage.sizes, [(0, 0)], "a runtime array needs its length");
            let function = stage.compile().expect("Metal takes it");
            let pipeline = safe_metal::compute::ComputePipeline::new(device, &function);
            let pipeline = pipeline.expect("a pipeline");
            // 64 invocations on 4 elements: the others are out of bounds.
            let values = [1.0_f32, 2.0, 3.0, 4.0];
            let buffer = safe_metal::buffer::Buffer::with_data(device, &values, shared);
            let buffer = buffer.expect("a buffer");
            let commands = gpu.queue().command_buffer().expect("commands");
            {
                let mut encoder = commands.compute_encoder().expect("an encoder");
                encoder.set_pipeline(&pipeline);
                encoder.set_buffer(0, &buffer, 0).expect("slot 0");
                encoder
                    .set_bytes(SIZES_SLOT, &16_u32.to_le_bytes())
                    .expect("the lengths");
                encoder
                    .dispatch_threadgroups((1, 1, 1), (64, 1, 1))
                    .expect("dispatch");
            }
            let committed = commands.commit();
            let _status = committed.wait_until_completed();
            assert!(committed.error().is_none(), "{:?}", committed.error());
            let mut back = [0.0_f32; 4];
            buffer.read(0, &mut back).expect("in range");
            assert_eq!(back, values.map(|value| value + added));
        }
    }

    /// One combined image sampler is one image and one sampler for Metal, and a
    /// blend index without a second output is no reason to refuse the module.
    #[test]
    fn a_combined_image_sampler_becomes_two_bindings() {
        let stage = stage(&fixtures::sampled(), naga::ShaderStage::Fragment, None);
        let slot = |binding, kind| Slot {
            set: 0,
            binding,
            kind,
            index: 0,
        };
        assert_eq!(stage.slots.len(), 2);
        assert!(stage.slots.contains(&slot(3, SlotKind::Texture)));
        assert!(
            stage
                .slots
                .contains(&slot(3 + SAMPLER_HALF, SlotKind::Sampler))
        );
        if crate::gpu::shared_gpu().is_some() {
            stage.compile().expect("Metal takes it");
        }
    }

    #[test]
    fn a_broken_module_is_an_error() {
        let whole = fixtures::triangle();
        assert!(ShaderModule::parse(&[]).is_err());
        assert!(ShaderModule::parse(&[0xFF; 64]).is_err());
        assert!(ShaderModule::parse(&whole[..whole.len() / 2]).is_err());
    }
}
