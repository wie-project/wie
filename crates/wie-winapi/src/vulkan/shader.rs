//! `vkCreateShaderModule` — SPIR-V in, Metal shading language out.
//!
//! # Why `naga` and not a hand-written translator
//!
//! SPIR-V is a binary IR with its own type system, its own decorations, and its
//! own memory model. `naga` already has a hardened front end for it (`spv-in`)
//! and a Metal back end (`msl-out`) that the workspace already builds for the
//! D3D9 renderer, so the translation path here is the same pure-Rust one that
//! keeps `cargo tree --workspace -i cc` empty and every Metal call inside
//! `safe-metal`. Writing a second translator would be a second place for the
//! bounds-check and binding rules to drift.
//!
//! # Bindings: `(set, binding)` → a Metal slot, once per module
//!
//! Vulkan addresses a resource by *descriptor set* plus *binding*; Metal has one
//! flat argument namespace per stage. The mapping is therefore computed here,
//! once, from the module's own global variables: every resource binding is
//! collected, sorted by `(set, binding)` so the answer is stable, and then given
//! consecutive slots within its category (buffers, then textures, then
//! samplers). Two resources in different sets can never collide, which is the
//! failure a "slot = binding" shortcut has the moment a program uses two sets.
//!
//! Push constants get [`PUSH_CONSTANT_SLOT`], above every resource slot, and are
//! bound with `setBytes` — Metal's own answer for per-dispatch constants.
//!
//! # Bounds checks
//!
//! Every access kind asks naga for `ReadZeroSkipWrite`. A storage-buffer read
//! past the end of its array is a GPU fault the CPU never sees; the checked
//! lowering makes it read zero instead, which is what `robustBufferAccess` —
//! the one feature [`super::write_physical_device_features`] reports — promises
//! a Vulkan program.

#[cfg(target_os = "macos")]
use std::sync::Arc;

use naga::back::msl;
use naga::valid::{ValidationFlags, Validator};

use anyhow::{Context, Result};

use super::{
    HandlerContext, VK_ERROR_INITIALIZATION_FAILED, VK_ERROR_OUT_OF_HOST_MEMORY, VK_ERROR_UNKNOWN,
    WinApiHandlerResult, arg, bytes_at, finish_result, finish_success, u32_at, u64_at, write_u64,
};

/// The Metal buffer slot push constants are bound to.
///
/// Above every resource slot: [`MAX_RESOURCE_SLOT`] is the last slot a
/// descriptor can take, and Metal's compute encoder accepts slots up to 30.
pub(crate) const PUSH_CONSTANT_SLOT: u32 = 30;

/// The Metal buffer slot naga binds the runtime-array sizes table to.
///
/// naga's Metal backend emits a `[[buffer(…)]]` argument holding one `u32` per
/// storage buffer with a runtime array, because `arrayLength` is not a Metal
/// operation. The slot is reserved above every descriptor slot and bound with
/// zeros by [`super::command`], so a shader that never asks for a length is
/// unaffected and one that does reads `0` rather than an unbound argument.
pub(crate) const SIZES_BUFFER_SLOT: u32 = 29;

/// The highest slot a descriptor binding may take, below
/// [`SIZES_BUFFER_SLOT`] and [`PUSH_CONSTANT_SLOT`].
const MAX_RESOURCE_SLOT: u32 = 28;

/// How many Metal buffer slots a *graphics* module reserves for vertex fetches.
///
/// A Vulkan vertex buffer is fetched by the fixed-function input assembler,
/// which Metal addresses through the same `buffer(n)` namespace a descriptor
/// buffer uses. A module that declares a `Vertex` or `Fragment` entry point
/// therefore starts its descriptor buffer slots here, and vertex binding `b`
/// takes slot `b`: without the reservation, a vertex shader that reads a
/// uniform block at `(set 0, binding 0)` would bind both at slot 0 and the
/// draw would read vertex data where the matrix was.
///
/// Metal guarantees 31 buffer slots per stage, which leaves slots
/// `8..=28` for descriptors and the two reserved slots([`SIZES_BUFFER_SLOT`],
/// [`PUSH_CONSTANT_SLOT`]) above them.
pub(crate) const VERTEX_BUFFER_SLOTS: u32 = 8;

/// How a resource binding is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum BindingKind {
    /// A uniform or storage buffer: `setBuffer`.
    Buffer,
    /// A sampled or storage image: `setTexture`.
    Texture,
    /// A sampler state: `setSamplerState`.
    Sampler,
}

impl BindingKind {
    /// The word a diagnostic uses.
    const fn name(self) -> &'static str {
        match self {
            Self::Buffer => "buffer",
            Self::Texture => "texture",
            Self::Sampler => "sampler",
        }
    }
}

/// One `(set, binding)` and the Metal slot it landed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BindingSlot {
    /// The Vulkan descriptor set.
    pub(crate) set: u32,
    /// The binding within that set.
    pub(crate) binding: u32,
    /// What kind of resource it is.
    pub(crate) kind: BindingKind,
    /// The Metal argument index the shader spells.
    pub(crate) slot: u32,
}

/// One SPIR-V entry point and the name it came out as.
#[derive(Debug, Clone)]
pub(crate) struct EntryPoint {
    /// The name the SPIR-V module gives it.
    pub(crate) spv_name: String,
    /// The name in the Metal shading language source.
    pub(crate) msl_name: String,
    /// `Compute`, `Vertex` or `Fragment`.
    pub(crate) stage: &'static str,
    /// The workgroup size `vkCmdDispatch`'s threadgroup count multiplies by.
    ///
    /// SPIR-V carries this in the entry point's `LocalSize` execution mode, and
    /// Vulkan's `vkCmdDispatch(x, y, z)` launches `x * local_size` threads — not
    /// `x` threads, which is Metal's `dispatchThreadgroups` contract too.
    pub(crate) workgroup_size: [u32; 3],
}

/// A translated module: the source Metal compiles, and what a guest can name.
#[derive(Debug, Clone)]
pub(crate) struct Translated {
    /// The Metal shading language source.
    pub(crate) source: String,
    /// Every entry point, in the module's own order.
    pub(crate) entry_points: Vec<EntryPoint>,
    /// The `(set, binding)` → slot map this module was translated with.
    pub(crate) bindings: Vec<BindingSlot>,
    /// Whether the module declares a push-constant block.
    pub(crate) has_push_constants: bool,
}

/// A `VkShaderModule`: the guest's SPIR-V, translated and (when there is a GPU)
/// already compiled.
#[derive(Debug)]
pub(crate) struct ShaderModule {
    /// `VkShaderModuleCreateInfo::codeSize`, for `vkGetShaderInfoAMD`-shaped
    /// questions and for the debug log.
    pub(crate) code_size: usize,
    /// The module's entry points.
    pub(crate) entry_points: Vec<EntryPoint>,
    /// The descriptor mapping a pipeline must bind with.
    pub(crate) bindings: Vec<BindingSlot>,
    /// Whether the module reads a push-constant block.
    pub(crate) has_push_constants: bool,
    /// The compiled library, when the host has a Metal device.
    #[cfg(target_os = "macos")]
    pub(crate) library: Option<Arc<safe_metal::library::Library>>,
}

impl ShaderModule {
    /// An entry point by either its SPIR-V name or its Metal name.
    pub(crate) fn entry_point(&self, name: &str) -> Option<&EntryPoint> {
        self.entry_points
            .iter()
            .find(|entry| entry.spv_name == name || entry.msl_name == name)
    }

    /// The only entry point, for the very common single-kernel module.
    pub(crate) fn sole_entry_point(&self) -> Option<&EntryPoint> {
        match self.entry_points.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }
}

/// Translate one SPIR-V module to the Metal shading language.
///
/// # Errors
///
/// The words did not parse as SPIR-V, the module did not validate under Metal's
/// capability set, or naga refused to write it (a resource with no binding in
/// the map, or a construct the Metal backend cannot express). The string names
/// the stage that failed, because a caller turns it into one `VK_ERROR_UNKNOWN`
/// and a `tracing::warn!`, so it has to be readable.
pub(crate) fn translate_spirv(words: &[u8]) -> Result<Translated, String> {
    // The default front-end options keep Metal's coordinate convention
    // (`adjust_coordinate_space`) and refuse a capability the backend does not
    // have, which is the pair that makes a translation failure loud here rather
    // than a Metal compile error later.
    let module = naga::front::spv::parse_u8_slice(words, &naga::front::spv::Options::default())
        .map_err(|error| format!("SPIR-V parse: {error}"))?;
    let info = Validator::new(ValidationFlags::all(), msl::supported_capabilities())
        .validate(&module)
        .map_err(|error| format!("SPIR-V validation: {error:?}"))?;

    let bindings = collect_bindings(&module)?;
    let has_push_constants = module
        .global_variables
        .iter()
        .any(|(_, global)| matches!(global.space, naga::AddressSpace::Immediate));
    let map = entry_point_map(&module, &bindings, has_push_constants)?;

    let options = msl::Options {
        // MSL 3.0 is what `safe_metal::library::CompileOptions` compiles for, so
        // the writer and the compiler agree on the language.
        lang_version: (3, 0),
        per_entry_point_map: map,
        // Not `fake_missing_bindings`: the map is exhaustive by construction, so
        // a missing binding is a bug here and must be an error rather than
        // source that fails inside Metal's compiler.
        fake_missing_bindings: false,
        bounds_check_policies: naga::proc::BoundsCheckPolicies {
            index: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            buffer: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            image_load: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            binding_array: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
        },
        // A workgroup array a shader never writes is read as garbage otherwise,
        // and Vulkan says it starts zeroed.
        zero_initialize_workgroup_memory: true,
        ..msl::Options::default()
    };
    let (source, translation) =
        msl::write_string(&module, &info, &options, &msl::PipelineOptions::default())
            .map_err(|error| format!("Metal shading language output: {error:?}"))?;

    let mut entry_points = Vec::with_capacity(module.entry_points.len());
    for (index, entry) in module.entry_points.iter().enumerate() {
        let msl_name = translation
            .entry_point_names
            .get(index)
            .cloned()
            .unwrap_or_else(|| Ok(entry.name.clone()))
            .map_err(|error| format!("entry point {}: {error:?}", entry.name))?;
        entry_points.push(EntryPoint {
            spv_name: entry.name.clone(),
            msl_name,
            workgroup_size: entry.workgroup_size,
            stage: match entry.stage {
                naga::ShaderStage::Vertex => "Vertex",
                naga::ShaderStage::Fragment => "Fragment",
                naga::ShaderStage::Compute => "Compute",
                naga::ShaderStage::Task => "Task",
                naga::ShaderStage::Mesh => "Mesh",
                // A ray-tracing stage; a compute pipeline never names one, and
                // the wildcard keeps a future naga variant from being a build
                // break here.
                _ => "Other",
            },
        });
    }

    Ok(Translated {
        source,
        entry_points,
        bindings,
        has_push_constants,
    })
}

/// Every resource binding the module declares, with the slot it was given.
///
/// Sorted by `(set, binding)` before the slots are handed out, so a module's
/// mapping depends only on what it declares and not on the order `naga`'s arena
/// happens to iterate.
fn collect_bindings(module: &naga::Module) -> Result<Vec<BindingSlot>, String> {
    let mut declared: Vec<(u32, u32, BindingKind)> = Vec::new();
    for (_, global) in module.global_variables.iter() {
        // Push constants have no `ResourceBinding`; they are the immediate
        // block, bound at `PUSH_CONSTANT_SLOT`.
        let Some(resource) = global.binding else {
            continue;
        };
        if matches!(global.space, naga::AddressSpace::Immediate) {
            continue;
        }
        declared.push((
            resource.group,
            resource.binding,
            binding_kind(module, global.ty),
        ));
    }
    declared.sort_unstable();

    // A module with a rasterisation stage is drawn with, so its buffer slots
    // start above the vertex-fetch slots; a compute-only module keeps slot 0 for
    // its first descriptor.
    let graphics = module.entry_points.iter().any(|entry| {
        matches!(
            entry.stage,
            naga::ShaderStage::Vertex | naga::ShaderStage::Fragment
        )
    });
    let buffer_base = if graphics { VERTEX_BUFFER_SLOTS } else { 0 };
    let mut counters = (buffer_base, 0_u32, 0_u32);
    let mut bindings = Vec::with_capacity(declared.len());
    for (set, binding, kind) in declared {
        let counter = match kind {
            BindingKind::Buffer => &mut counters.0,
            BindingKind::Texture => &mut counters.1,
            BindingKind::Sampler => &mut counters.2,
        };
        let slot = *counter;
        if slot > MAX_RESOURCE_SLOT {
            return Err(format!(
                "too many {} bindings for Metal's argument slots",
                kind.name()
            ));
        }
        *counter = slot.saturating_add(1);
        bindings.push(BindingSlot {
            set,
            binding,
            kind,
            slot,
        });
    }
    Ok(bindings)
}

/// What kind of resource a global variable's type is.
///
/// An array of textures is a `BindingArray` in the IR, so the base type decides:
/// a `texture2D t[4]` is still a texture slot, not a buffer.
fn binding_kind(module: &naga::Module, ty: naga::Handle<naga::Type>) -> BindingKind {
    let mut handle = ty;
    // One level of indirection is enough: a binding array's base is never
    // itself an array.
    if let naga::TypeInner::BindingArray { base, .. } = module.types[handle].inner {
        handle = base;
    }
    match module.types[handle].inner {
        naga::TypeInner::Image { .. } => BindingKind::Texture,
        naga::TypeInner::Sampler { .. } => BindingKind::Sampler,
        _ => BindingKind::Buffer,
    }
}

/// One Metal argument slot, refusing an index Metal's `u8` slot cannot name.
fn arg_slot(index: u32) -> Result<msl::Slot, String> {
    msl::Slot::try_from(index).map_err(|_| format!("Metal argument slot {index} does not fit"))
}

/// The `(set, binding)` → slot map every entry point of `module` gets.
fn entry_point_map(
    module: &naga::Module,
    bindings: &[BindingSlot],
    has_push_constants: bool,
) -> Result<msl::EntryPointResourceMap, String> {
    let mut resources = msl::BindingMap::default();
    for binding in bindings {
        let target = match binding.kind {
            BindingKind::Buffer => msl::BindTarget {
                buffer: Some(arg_slot(binding.slot)?),
                ..msl::BindTarget::default()
            },
            BindingKind::Texture => msl::BindTarget {
                texture: Some(arg_slot(binding.slot)?),
                ..msl::BindTarget::default()
            },
            BindingKind::Sampler => msl::BindTarget {
                sampler: Some(msl::BindSamplerTarget::Resource(arg_slot(binding.slot)?)),
                ..msl::BindTarget::default()
            },
        };
        resources.insert(
            naga::ResourceBinding {
                group: binding.set,
                binding: binding.binding,
            },
            target,
        );
    }
    let immediate = msl::EntryPointResources {
        resources,
        immediates_buffer: if has_push_constants {
            Some(arg_slot(PUSH_CONSTANT_SLOT)?)
        } else {
            None
        },
        sizes_buffer: Some(arg_slot(SIZES_BUFFER_SLOT)?),
    };
    // Every entry point reads the same resources with the same indices; the map
    // is per entry point only because naga's API is.
    let mut map = msl::EntryPointResourceMap::default();
    for entry in &module.entry_points {
        map.insert(entry.name.clone(), immediate.clone());
    }
    Ok(map)
}

/// Translate `code` and, when there is a Metal device, compile the result.
///
/// One function for both consumers: the `vkCreateShaderModule` handler and the
/// tests, so a test exercises the same path a guest does rather than a parallel
/// one that could drift.
///
/// # Errors
///
/// The translation failed, or Metal rejected the source. The message names which
/// of the two, because the first is a translator bug and the second a driver
/// diagnostic.
pub(crate) fn build_shader_module(
    code: &[u8],
    #[cfg(target_os = "macos")] device: Option<&safe_metal::device::Device>,
) -> Result<ShaderModule, String> {
    let translated = translate_spirv(code)?;
    #[cfg(target_os = "macos")]
    let library = match device {
        Some(device) => Some(Arc::new(
            safe_metal::library::Library::from_source(
                device,
                &translated.source,
                &safe_metal::library::CompileOptions::new(),
            )
            .map_err(|error| format!("Metal compile: {error}"))?,
        )),
        None => None,
    };
    Ok(ShaderModule {
        code_size: code.len(),
        entry_points: translated.entry_points,
        bindings: translated.bindings,
        has_push_constants: translated.has_push_constants,
        #[cfg(target_os = "macos")]
        library,
    })
}

// ── Handlers ───────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateShaderModule`.
pub(crate) fn handle_vk_create_shader_module(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let module_out = arg(ctx.engine, 3)?;
    if create_info == 0 || module_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkShaderModuleCreateInfo`: sType(0) pNext(8) flags(16) codeSize(24)
    // pCode(32). `sType` is `VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO` (16).
    if u32_at(ctx.engine, create_info, 0)? != 16 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let code_size = u64_at(ctx.engine, create_info, 24)?;
    let code_va = u64_at(ctx.engine, create_info, 32)?;
    if code_va == 0 || code_size == 0 || !code_size.is_multiple_of(4) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `u32::MAX` words is already 16 GiB of SPIR-V; the cap keeps one malformed
    // `codeSize` from asking the host for it.
    if code_size > u64::from(u32::MAX) {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    let size = usize::try_from(code_size).context("shader module codeSize exceeds usize")?;
    let code = bytes_at(ctx.engine, code_va, 0, size)?;

    // The Arc keeps the device alive without holding a borrow of the state the
    // insert below needs.
    #[cfg(target_os = "macos")]
    let gpu = ctx.state.vulkan().gpu_of(device);
    let module = build_shader_module(
        &code,
        #[cfg(target_os = "macos")]
        gpu.as_ref().map(|gpu| gpu.device()),
    );
    let module = match module {
        Ok(module) => module,
        Err(error) => {
            tracing::warn!(
                target: "wiegui",
                %error,
                code_size,
                "vkCreateShaderModule rejected a module"
            );
            return finish_result(ctx, VK_ERROR_UNKNOWN);
        }
    };
    tracing::debug!(
        target: "wiegui",
        code_size = module.code_size,
        entry_points = module.entry_points.len(),
        bindings = module.bindings.len(),
        "vkCreateShaderModule"
    );
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().shader_modules.insert(handle, module);
    write_u64(ctx.engine, module_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyShaderModule`.
pub(crate) fn handle_vk_destroy_shader_module(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let module = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().shader_modules.remove(&module);
    finish_success(ctx)
}

// ── Compilation for pipelines ──────────────────────────────────────────────

/// Compile `module`'s `entry` into a compute pipeline on `device`.
///
/// Lives here rather than in [`super::pipeline`] because it is the second half
/// of the translation contract: the entry point name comes from the translation
/// and the Metal function has to exist in the library this module compiled.
///
/// # Errors
///
/// No library (the host has no GPU), no function of that name, or Metal refused
/// the pipeline.
#[cfg(target_os = "macos")]
pub(crate) fn compile_kernel(
    module: &ShaderModule,
    entry: &EntryPoint,
    device: &safe_metal::device::Device,
) -> Result<safe_metal::compute::ComputePipeline, String> {
    let function = stage_function(module, entry, safe_metal::library::FunctionKind::Kernel)?;
    safe_metal::compute::ComputePipeline::new(device, &function)
        .map_err(|error| format!("Metal compute pipeline: {error}"))
}

/// Look one entry point up in the library its module compiled to.
///
/// `stage` is the kind the pipeline is about to use the function as, so a
/// module whose translation produced the wrong function type is refused here
/// rather than by Metal aborting inside `RenderPipelineState::new`.
///
/// # Errors
///
/// No library (the host has no GPU), no function of that name, or a function
/// whose Metal kind is not `stage`.
#[cfg(target_os = "macos")]
pub(crate) fn stage_function(
    module: &ShaderModule,
    entry: &EntryPoint,
    stage: safe_metal::library::FunctionKind,
) -> Result<safe_metal::library::Function, String> {
    let Some(library) = module.library.as_ref() else {
        return Err("no Metal library: this host has no GPU".to_owned());
    };
    let function = library
        .function(&entry.msl_name)
        .map_err(|error| format!("Metal function {}: {error}", entry.msl_name))?;
    if function.kind() != stage {
        return Err(format!(
            "Metal function {} is {:?}, not {:?}",
            entry.msl_name,
            function.kind(),
            stage
        ));
    }
    Ok(function)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// A real SPIR-V compute shader: `values[gl_GlobalInvocationID.x] += 1.0`
    /// over a `set = 0, binding = 0` storage buffer of `float`.
    ///
    /// Hand-assembled words rather than a checked-in blob, so the shader the
    /// test runs is readable here and cannot be swapped for a different one by
    /// accident. `OpEntryPoint`, the `Block` decoration on the buffer struct and
    /// the `Offset`/`DescriptorSet`/`Binding` decorations are the parts a
    /// translator depends on.
    fn add_one_spirv() -> Vec<u8> {
        // Header: magic, SPIR-V 1.4, generator 0, id bound, schema 0. 1.4 is the
        // version whose `OpEntryPoint` interface list names *every* global the
        // entry point uses; without that list a front end has no reason to
        // populate the built-in input, and every invocation reads zero.
        let mut words: Vec<u32> = vec![0x0723_0203, 0x0001_0400, 0, 22, 0];
        let emit = |words: &mut Vec<u32>, opcode: u32, operands: &[u32]| {
            let count = u32::try_from(operands.len()).expect("a short instruction") + 1;
            words.push((count << 16) | opcode);
            words.extend_from_slice(operands);
        };
        // Capability Shader; memory model Logical/GLSL450.
        emit(&mut words, 17, &[1]);
        emit(&mut words, 14, &[0, 1]);
        // OpEntryPoint GLCompute %4 "main" %14 %15 — the name is NUL-terminated,
        // so "main" costs two words, and the two globals the entry point uses
        // follow it.
        emit(&mut words, 15, &[5, 4, 0x6E69_616D, 0, 14, 15]);
        // OpExecutionMode %4 LocalSize 64 1 1
        emit(&mut words, 16, &[4, 17, 64, 1, 1]);
        // Annotations: descriptor set/binding on the buffer variable (%14), the
        // Block decoration on its struct (%7), the member's Offset, and the
        // built-in input (%15). Forward references are legal in SPIR-V.
        emit(&mut words, 71, &[14, 34, 0]);
        emit(&mut words, 71, &[14, 33, 0]);
        emit(&mut words, 71, &[7, 2]);
        emit(&mut words, 72, &[7, 0, 35, 0]);
        emit(&mut words, 71, &[15, 11, 28]);
        // Types and constants.
        emit(&mut words, 19, &[1]); // %1 = void
        emit(&mut words, 33, &[2, 1]); // %2 = fn void()
        emit(&mut words, 21, &[3, 32, 0]); // %3 = uint
        emit(&mut words, 22, &[5, 32]); // %5 = float
        emit(&mut words, 29, &[6, 5]); // %6 = runtime array of float
        emit(&mut words, 30, &[7, 6]); // %7 = struct { %6 }
        emit(&mut words, 32, &[8, 12, 7]); // %8 = ptr StorageBuffer %7
        emit(&mut words, 32, &[9, 12, 5]); // %9 = ptr StorageBuffer float
        emit(&mut words, 23, &[10, 3, 3]); // %10 = uvec3
        emit(&mut words, 32, &[11, 1, 10]); // %11 = ptr Input uvec3
        emit(&mut words, 43, &[3, 12, 0]); // %12 = uint 0 (the struct member)
        emit(&mut words, 43, &[5, 13, 0x3F80_0000]); // %13 = float 1.0
        // Globals: the storage buffer, then the built-in input.
        emit(&mut words, 59, &[8, 14, 12]);
        emit(&mut words, 59, &[11, 15, 1]);
        // The function body.
        emit(&mut words, 54, &[1, 4, 0, 2]); // OpFunction %1 %4 None %2
        emit(&mut words, 248, &[16]); // %16 = OpLabel
        emit(&mut words, 61, &[10, 17, 15]); // %17 = load uvec3 (%15)
        emit(&mut words, 81, &[3, 18, 17, 0]); // %18 = %17.x
        emit(&mut words, 65, &[9, 19, 14, 12, 18]); // %19 = &values[0][%18]
        emit(&mut words, 61, &[5, 20, 19]); // %20 = load (%19)
        emit(&mut words, 129, &[5, 21, 20, 13]); // %21 = %20 + 1.0
        emit(&mut words, 62, &[19, 21]); // store %21 to %19
        emit(&mut words, 253, &[]); // OpReturn
        emit(&mut words, 56, &[]); // OpFunctionEnd
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for word in &words {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn a_storage_buffer_shader_translates_with_its_binding_mapped() {
        let translated = translate_spirv(&add_one_spirv()).expect("translation");
        assert!(
            translated.source.contains("kernel void main"),
            "the compute entry point must come out as a Metal kernel:\n{}",
            translated.source
        );
        assert_eq!(translated.entry_points.len(), 1);
        assert_eq!(translated.entry_points[0].stage, "Compute");
        assert_eq!(translated.entry_points[0].spv_name, "main");
        // `(set 0, binding 0)` is the first buffer slot.
        assert_eq!(translated.bindings.len(), 1);
        let binding = &translated.bindings[0];
        assert_eq!((binding.set, binding.binding), (0, 0));
        assert_eq!(binding.kind, BindingKind::Buffer);
        assert_eq!(binding.slot, 0);
        assert!(
            translated.source.contains("[[buffer(0)]]"),
            "the storage buffer must be bound at slot 0:\n{}",
            translated.source
        );
        assert!(
            !translated.has_push_constants,
            "the shader declares no push-constant block"
        );
    }

    /// A dynamic index into a storage buffer is where an unchecked translation
    /// would read past the array. The emitted source must carry the guard.
    #[test]
    fn a_storage_buffer_index_is_bounds_checked() {
        let translated = translate_spirv(&add_one_spirv()).expect("translation");
        assert!(
            translated.source.contains(" < ") && translated.source.contains("? "),
            "a dynamic storage-buffer index must be guarded:\n{}",
            translated.source
        );
    }

    #[test]
    fn garbage_is_an_error_and_never_a_panic() {
        let error = translate_spirv(&[0_u8; 24]).expect_err("not SPIR-V");
        assert!(error.contains("SPIR-V parse"), "got {error}");
        // A length that is not a whole number of words is refused before the
        // front end sees it.
        let error = translate_spirv(&[0_u8; 23]).expect_err("incomplete words");
        assert!(error.contains("SPIR-V"), "got {error}");
    }

    #[test]
    fn a_module_without_a_gpu_still_translates_and_maps_its_bindings() {
        let module = build_shader_module(
            &add_one_spirv(),
            #[cfg(target_os = "macos")]
            None,
        )
        .expect("translation without a device");
        assert_eq!(module.code_size, add_one_spirv().len());
        assert_eq!(module.bindings.len(), 1);
        let binding = &module.bindings[0];
        assert_eq!((binding.set, binding.binding), (0, 0));
        assert_eq!(binding.kind, BindingKind::Buffer);
        assert_eq!(binding.slot, 0);
        assert!(module.entry_point("main").is_some());
        assert!(module.entry_point("not_a_kernel").is_none());
        let entry = module.sole_entry_point().expect("one entry point");
        assert_eq!(entry.spv_name, "main");
        assert_eq!(entry.stage, "Compute");
        assert_eq!(entry.workgroup_size, [64, 1, 1]);
        assert!(
            !entry.msl_name.is_empty(),
            "the Metal function needs a name to look up"
        );
    }

    /// The whole path a guest takes ends in a real GPU dispatch: SPIR-V in, MSL
    /// out, Metal compiles it, and `+1.0` is added to a buffer on the device.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_spirv_kernel_adds_one_on_the_gpu() {
        let Some(gpu) = crate::gpu::shared_gpu() else {
            return;
        };
        let device = gpu.device();
        let module = build_shader_module(&add_one_spirv(), Some(device)).expect("compiled module");
        let entry = module.sole_entry_point().expect("one entry point").clone();
        let pipeline = compile_kernel(&module, &entry, device).expect("compute pipeline");

        let values = [1.0_f32, 2.0, 3.0, 4.0];
        let buffer = safe_metal::buffer::Buffer::with_data(
            device,
            &values,
            safe_metal::buffer::StorageMode::Shared,
        )
        .expect("shared buffer");
        assert_eq!(buffer.len(), 16);

        let command = gpu.queue().command_buffer().expect("command buffer");
        {
            let mut encoder = command.compute_encoder().expect("compute encoder");
            encoder.set_pipeline(&pipeline);
            encoder.set_buffer(0, &buffer, 0).expect("bind the buffer");
            encoder
                .dispatch_threadgroups((1, 1, 1), (4, 1, 1))
                .expect("dispatch");
        }
        let committed = command.commit();
        assert!(
            committed.wait_until_completed().is_terminal(),
            "the command buffer did not finish"
        );
        assert!(committed.error().is_none(), "{:?}", committed.error());

        let mut back = [0.0_f32; 4];
        buffer.read(0, &mut back).expect("read back");
        assert_eq!(
            back,
            [2.0, 3.0, 4.0, 5.0],
            "the kernel must have added 1.0 to every element"
        );
    }
}
