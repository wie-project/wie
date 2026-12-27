//! SPIR-V modules and their translation to the Metal shading language.
//!
//! `vkCreateShaderModule` parses; the translation waits for the pipeline, because
//! it depends on what the pipeline says: its specialization constants, whether it
//! draws points, and how many buffer slots its vertices take. Metal's compiler
//! only ever sees naga's output, and [`crate::gpu::libraries`] keeps what it made.

use std::sync::Arc;

use anyhow::{Context, Result};
use foldhash::{HashMap, HashSet};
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
const TEXTURE_SLOTS: u32 = safe_metal::render::MAX_TEXTURE_SLOTS;
const SAMPLER_SLOTS: u32 = 16;

/// Which of Metal's argument tables a binding is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotKind {
    Buffer,
    Texture,
    Sampler,
    /// An array of textures, whose Metal ids are in a buffer.
    Textures {
        count: u32,
        writable: bool,
    },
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
    /// The length of every variable a workgroup shares, in order: Metal wants
    /// each set on the encoder.
    pub(crate) workgroup_memory: Vec<usize>,
}

/// Change what naga reads from SPIR-V but does not take from there: the rules of
/// WGSL are stricter.
fn repair(module: &mut naga::Module) -> Result<(), String> {
    use naga::{AddressSpace, Expression, Literal, MathFunction, PredeclaredType, StorageAccess};
    for (_, global) in module.global_variables.iter_mut() {
        if let AddressSpace::Storage { access } = &mut global.space {
            *access |= StorageAccess::LOAD;
        } else {
            // For buffers only; every access to a texture is coherent.
            global.memory_decorations = naga::MemoryDecorations::empty();
        }
    }
    let finite = |expression: &mut Expression| {
        if let Expression::Literal(Literal::F32(value)) = expression
            && !value.is_finite()
        {
            // The largest number stands for infinity in every comparison.
            *value = if value.is_nan() {
                0.0
            } else {
                f32::MAX.copysign(*value)
            };
        }
    };
    for (_, expression) in module.global_expressions.iter_mut() {
        finite(expression);
    }
    let mut takes_apart = false;
    for function in functions(module) {
        for (_, expression) in function.expressions.iter_mut() {
            finite(expression);
            takes_apart |= matches!(
                expression,
                Expression::Math {
                    fun: MathFunction::Modf | MathFunction::Frexp,
                    ..
                }
            );
        }
    }
    if takes_apart {
        // The types of their results, which the front end of WGSL adds.
        use naga::VectorSize::{Bi, Quad, Tri};
        let scalar = naga::Scalar::F32;
        for size in [None, Some(Bi), Some(Tri), Some(Quad)] {
            for result in [
                PredeclaredType::ModfResult { size, scalar },
                PredeclaredType::FrexpResult { size, scalar },
            ] {
                let _type = module.generate_predeclared_type(result);
            }
        }
    }
    compare_parameters(module);
    spread_arrays(module);
    restore_atomics(module);
    return_elements(module)
}

/// Every function of a module, those of the entry points last.
fn functions(module: &mut naga::Module) -> impl Iterator<Item = &mut naga::Function> {
    let functions = module.functions.iter_mut().map(|(_, function)| function);
    let entries = module.entry_points.iter_mut();
    functions.chain(entries.map(|entry| &mut entry.function))
}

/// Call `visit` with each statement of `block` and of the blocks in it.
fn each_statement(block: &mut naga::Block, visit: &mut impl FnMut(&mut naga::Statement)) {
    use naga::Statement;
    for statement in block.iter_mut() {
        match statement {
            Statement::Block(block) => each_statement(block, visit),
            Statement::If { accept, reject, .. } => {
                each_statement(accept, visit);
                each_statement(reject, visit);
            }
            Statement::Switch { cases, .. } => {
                for case in cases {
                    each_statement(&mut case.body, visit);
                }
            }
            Statement::Loop {
                body, continuing, ..
            } => {
                each_statement(body, visit);
                each_statement(continuing, visit);
            }
            _ => visit(statement),
        }
    }
}

/// Turn the marked writes of [`super::rewrite`] back into atomic operations.
fn restore_atomics(module: &mut naga::Module) {
    use naga::{Expression, ImageClass, Literal, Statement, StorageAccess, TypeInner};
    // The constants that are marks.
    let mut marks = HashMap::default();
    for (handle, constant) in module.constants.iter() {
        let mark = match module.global_expressions[constant.init] {
            Expression::Literal(Literal::U32(mark)) => mark,
            Expression::Literal(Literal::I32(mark)) => mark.cast_unsigned(),
            _ => continue,
        };
        if let Some(fun) = super::rewrite::atomic_function(mark) {
            marks.insert(handle, fun);
        }
    }
    let mut images = HashSet::default();
    for function in functions(module) {
        let expressions = &function.expressions;
        each_statement(&mut function.body, &mut |statement| {
            if let Statement::ImageStore {
                image,
                coordinate,
                array_index,
                value,
            } = *statement
                && let Expression::Compose { components, .. } = &expressions[value]
                && let [value, mark, ..] = components[..]
                && let Expression::Constant(mark) = expressions[mark]
                && let Some(fun) = marks.get(&mark)
                && let Expression::GlobalVariable(global) = expressions[image]
            {
                images.insert(global);
                *statement = Statement::ImageAtomic {
                    image,
                    coordinate,
                    array_index,
                    fun: *fun,
                    value,
                };
            }
        });
    }
    for image in images {
        let global = module.global_variables.get_mut(image);
        let mut inner = module.types[global.ty].inner.clone();
        if let TypeInner::Image {
            class: ImageClass::Storage { access, .. },
            ..
        } = &mut inner
        {
            *access |= StorageAccess::LOAD | StorageAccess::STORE | StorageAccess::ATOMIC;
        }
        let ty = naga::Type { name: None, inner };
        global.ty = module.types.insert(ty, naga::Span::UNDEFINED);
    }
}

/// Put the accesses to storage images in arrays, which [`super::rewrite`] moved
/// to functions, back where they were: naga writes no Metal function that takes
/// such an image. It also takes from the variable what is done with an image,
/// but not when the variable is an array.
///
/// shortcut: images with layers are left out; copy the function's expressions
/// too when a program has an array of those.
fn return_elements(module: &mut naga::Module) -> Result<(), String> {
    use naga::{Expression, ImageClass, Statement, StorageAccess, TypeInner};
    let is_storage = |ty: &TypeInner| {
        matches!(
            ty,
            TypeInner::Image {
                class: ImageClass::Storage { .. },
                ..
            }
        )
    };
    // Whether each such function reads, and what is done with each type.
    let mut reads = HashMap::default();
    let mut accesses: HashMap<_, StorageAccess> = HashMap::default();
    for (handle, function) in module.functions.iter_mut() {
        let storage =
            |argument: &naga::FunctionArgument| is_storage(&module.types[argument.ty].inner);
        if !function.arguments.iter().any(storage) {
            continue;
        }
        let expressions = &function.expressions;
        let is_argument = |value: naga::Handle<Expression>, index| matches!(expressions[value], Expression::FunctionArgument(own) if own == index);
        let mut found = None;
        each_statement(&mut function.body, &mut |statement| match *statement {
            Statement::ImageStore {
                image,
                coordinate,
                array_index: None,
                value,
            } if is_argument(image, 0) && is_argument(coordinate, 1) && is_argument(value, 2) => {
                found = Some(false);
            }
            Statement::Return { value: Some(value) } => {
                if let Expression::ImageLoad {
                    image,
                    coordinate,
                    array_index: None,
                    sample: None,
                    level: None,
                } = expressions[value]
                    && is_argument(image, 0)
                    && is_argument(coordinate, 1)
                {
                    found = Some(true);
                }
            }
            _ => {}
        });
        let (Some(is_read), Some(image)) = (found, function.arguments.first()) else {
            return Err("a storage image as an argument is not implemented".to_owned());
        };
        reads.insert(handle, is_read);
        *accesses.entry(image.ty).or_insert(StorageAccess::empty()) |= if is_read {
            StorageAccess::LOAD
        } else {
            StorageAccess::STORE
        };
        // An arena lets nothing go: an empty function takes its place.
        *function = naga::Function::default();
    }
    if reads.is_empty() {
        return Ok(());
    }
    for function in functions(module) {
        let expressions = &mut function.expressions;
        each_statement(&mut function.body, &mut |statement| {
            let Statement::Call {
                function,
                arguments,
                result,
            } = statement
            else {
                return;
            };
            match (reads.get(function), &arguments[..], *result) {
                (Some(false), [image, coordinate, value], _) => {
                    *statement = Statement::ImageStore {
                        image: *image,
                        coordinate: *coordinate,
                        array_index: None,
                        value: *value,
                    };
                }
                (Some(true), [image, coordinate], Some(result)) => {
                    *expressions.get_mut(result) = Expression::ImageLoad {
                        image: *image,
                        coordinate: *coordinate,
                        array_index: None,
                        sample: None,
                        level: None,
                    };
                    let range = naga::Range::new_from_bounds(result, result);
                    *statement = Statement::Emit(range);
                }
                _ => {}
            }
        });
    }
    for (handle, done) in accesses {
        let mut inner = module.types[handle].inner.clone();
        if let TypeInner::Image {
            class: ImageClass::Storage { access, .. },
            ..
        } = &mut inner
        {
            *access = done;
        }
        // The name keeps it apart from the same type of a variable: an arena
        // holds nothing twice.
        let name = Some(format!("element_{}", handle.index()));
        module.types.replace(handle, naga::Type { name, inner });
    }
    Ok(())
}

/// Give each element of an array that goes from one stage to the next a location
/// of its own, as SPIR-V numbers them: naga takes no array there.
fn spread_arrays(module: &mut naga::Module) {
    use naga::{Binding, Expression, Span, Statement, TypeInner};
    /// The element type of an array at a location, and the elements' bindings.
    fn spread(
        types: &naga::UniqueArena<naga::Type>,
        ty: naga::Handle<naga::Type>,
        binding: Option<&Binding>,
    ) -> Option<(naga::Handle<naga::Type>, Vec<Binding>)> {
        let TypeInner::Array {
            base,
            size: naga::ArraySize::Constant(count),
            ..
        } = types[ty].inner
        else {
            return None;
        };
        let Some(Binding::Location { location: from, .. }) = binding else {
            return None;
        };
        let bindings = (0..count.get()).filter_map(|index| {
            let mut binding = binding.cloned()?;
            if let Binding::Location {
                location,
                interpolation,
                ..
            } = &mut binding
            {
                *location = from.saturating_add(index);
                let float = types[base].inner.scalar_kind() == Some(naga::ScalarKind::Float);
                interpolation.get_or_insert(if float {
                    naga::Interpolation::Perspective
                } else {
                    naga::Interpolation::Flat
                });
            }
            Some(binding)
        });
        Some((base, bindings.collect()))
    }

    for entry in &mut module.entry_points {
        let function = &mut entry.function;
        // Inputs: the first element takes the array's place, the others come last.
        for index in 0..function.arguments.len() {
            let Some(argument) = function.arguments.get_mut(index) else {
                continue;
            };
            let array = argument.ty;
            let found = spread(&module.types, array, argument.binding.as_ref());
            let Some((base, bindings)) = found else {
                continue;
            };
            let mut places = Vec::with_capacity(bindings.len());
            for (element, binding) in bindings.into_iter().enumerate() {
                let new = naga::FunctionArgument {
                    name: None,
                    ty: base,
                    binding: Some(binding),
                };
                if element == 0
                    && let Some(argument) = function.arguments.get_mut(index)
                {
                    *argument = new;
                    places.push(index);
                } else {
                    places.push(function.arguments.len());
                    function.arguments.push(new);
                }
            }
            let mut components = Vec::with_capacity(places.len());
            for place in places {
                let place = Expression::FunctionArgument(u32::try_from(place).unwrap_or(u32::MAX));
                components.push(function.expressions.append(place, Span::UNDEFINED));
            }
            let whole = Expression::Compose {
                ty: array,
                components,
            };
            let whole = function.expressions.append(whole, Span::UNDEFINED);
            let mut body = naga::Block::new();
            let range = naga::Range::new_from_bounds(whole, whole);
            body.push(Statement::Emit(range), Span::UNDEFINED);
            // The front end copies the inputs first, outside of any block.
            for statement in function.body.iter_mut() {
                if let Statement::Store { value, .. } = statement
                    && let Expression::FunctionArgument(from) = function.expressions[*value]
                    && usize::try_from(from) == Ok(index)
                {
                    *value = whole;
                }
            }
            body.extend_block(std::mem::take(&mut function.body));
            function.body = body;
        }

        // Outputs: another struct, made of the elements of the first.
        let Some(result) = &mut function.result else {
            continue;
        };
        let TypeInner::Struct { members, span } = module.types[result.ty].inner.clone() else {
            continue;
        };
        let Some(Statement::Return { value: Some(value) }) = function.body.last().cloned() else {
            continue;
        };
        let Expression::Compose { components, .. } = function.expressions[value].clone() else {
            continue;
        };
        let (mut parts, mut values, mut first) = (Vec::new(), Vec::new(), None);
        for (member, component) in members.into_iter().zip(components) {
            let found = spread(&module.types, member.ty, member.binding.as_ref());
            let Some((base, bindings)) = found else {
                parts.push(member);
                values.push(component);
                continue;
            };
            for (index, binding) in (0_u32..).zip(bindings) {
                let element = Expression::AccessIndex {
                    base: component,
                    index,
                };
                let element = function.expressions.append(element, Span::UNDEFINED);
                first = first.or(Some(element));
                values.push(element);
                parts.push(naga::StructMember {
                    name: None,
                    ty: base,
                    binding: Some(binding),
                    offset: member.offset,
                });
            }
        }
        let Some(first) = first else {
            continue;
        };
        for part in &mut parts {
            // Nothing reads them, and naga refuses members that overlap.
            part.offset = 0;
        }
        let inner = TypeInner::Struct {
            members: parts,
            span,
        };
        let ty = naga::Type { name: None, inner };
        result.ty = module.types.insert(ty, Span::UNDEFINED);
        let whole = Expression::Compose {
            ty: result.ty,
            components: values,
        };
        let whole = function.expressions.append(whole, Span::UNDEFINED);
        let end = function.body.len().saturating_sub(1);
        function.body.cull(end..);
        let range = naga::Range::new_from_bounds(first, whole);
        function.body.push(Statement::Emit(range), Span::UNDEFINED);
        let done = Statement::Return { value: Some(whole) };
        function.body.push(done, Span::UNDEFINED);
    }
}

/// Give the images and samplers that functions compare depths with the types for
/// it. naga does so for variables, not for parameters.
fn compare_parameters(module: &mut naga::Module) {
    use naga::{Expression, ImageClass, Statement, TypeInner};
    // Callees come before their callers.
    let mut known: HashMap<_, HashSet<usize>> = HashMap::default();
    for (handle, function) in module.functions.iter_mut() {
        let mut found = HashSet::default();
        for (_, expression) in function.expressions.iter() {
            if let Expression::ImageSample {
                image,
                sampler,
                depth_ref: Some(_),
                ..
            } = expression
            {
                for used in [image, sampler] {
                    if let Expression::FunctionArgument(index) = function.expressions[*used]
                        && let Ok(index) = usize::try_from(index)
                    {
                        found.insert(index);
                    }
                }
            }
        }
        // And what it hands to a function that compares.
        let expressions = &function.expressions;
        each_statement(&mut function.body, &mut |statement| {
            let Statement::Call {
                function,
                arguments,
                ..
            } = statement
            else {
                return;
            };
            let Some(callee) = known.get(function) else {
                return;
            };
            for (index, argument) in arguments.iter().enumerate() {
                if HashSet::contains(callee, &index)
                    && let Expression::FunctionArgument(own) = expressions[*argument]
                    && let Ok(own) = usize::try_from(own)
                {
                    found.insert(own);
                }
            }
        });
        for index in &found {
            let Some(argument) = function.arguments.get_mut(*index) else {
                continue;
            };
            let inner = match module.types[argument.ty].inner {
                TypeInner::Image {
                    dim,
                    arrayed,
                    class: ImageClass::Sampled { multi, .. },
                } => TypeInner::Image {
                    dim,
                    arrayed,
                    class: ImageClass::Depth { multi },
                },
                TypeInner::Sampler { .. } => TypeInner::Sampler { comparison: true },
                _ => continue,
            };
            let name = module.types[argument.ty].name.clone();
            let ty = naga::Type { name, inner };
            argument.ty = module.types.insert(ty, naga::Span::UNDEFINED);
        }
        known.insert(handle, found);
    }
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
        // naga panics on some modules it does not support. That must not end the
        // guest's thread, which another would then wait for without end.
        // shortcut: a release build aborts on a panic, so there it still ends the
        // program; upgrade when naga answers with an error.
        let parsed = std::panic::catch_unwind(|| {
            naga::front::spv::Frontend::new(words.into_iter(), &options).parse()
        });
        let mut module = parsed
            .map_err(|_| "SPIR-V parse: naga panicked".to_owned())?
            .map_err(|error| format!("SPIR-V parse: {error}"))?;
        repair(&mut module)?;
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

        let workgroup_memory = module
            .global_variables
            .iter()
            .filter(|(handle, global)| {
                global.space == naga::AddressSpace::WorkGroup && is_used(*handle)
            })
            .map(|(_, global)| {
                let size = module.types[global.ty].inner.size(module.to_ctx());
                // Metal takes multiples of 16.
                usize::try_from(size).unwrap_or(0).next_multiple_of(16)
            })
            .collect();

        let resources = msl::EntryPointResources {
            resources: bind_targets(&slots)?,
            immediates_buffer: Some(slot_number(PUSH_CONSTANT_SLOT)?),
            sizes_buffer: Some(slot_number(SIZES_SLOT)?),
        };
        // An index outside its array reads zero, as `robustBufferAccess` says.
        let checked = naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite;
        let has_atomics = module.types.iter().any(|(_, ty)| {
            matches!(ty.inner, naga::TypeInner::Image {
                class: naga::ImageClass::Storage { access, .. },
                ..
            } if access.contains(naga::StorageAccess::ATOMIC))
        });
        let options = msl::Options {
            // The first with atomic operations on textures, from macOS 14 on.
            lang_version: if has_atomics { (3, 1) } else { (3, 0) },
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
            source: super::rewrite::with_helpers(source),
            function,
            slots,
            sizes,
            push_constants,
            workgroup: entry.workgroup_size,
            workgroup_memory,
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
            // shortcut: neither samplers nor buffers, and no array without a
            // size; `encode` can write them the same way when a program has one.
            naga::TypeInner::BindingArray {
                base,
                size: naga::ArraySize::Constant(count),
            } if let naga::TypeInner::Image { class, .. } = module.types[base].inner => {
                let kind = SlotKind::Textures {
                    count: count.get(),
                    writable: matches!(class, naga::ImageClass::Storage { .. }),
                };
                (kind, &mut buffers, BUFFER_SLOTS)
            }
            naga::TypeInner::BindingArray { .. } => {
                return Err("an array of this kind of descriptor is not implemented".to_owned());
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
            SlotKind::Buffer | SlotKind::Textures { .. } => {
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

    /// One workgroup over a buffer; `false` where there is no GPU.
    fn run(stage: &Stage, data: &mut [u32]) -> bool {
        let Some(gpu) = crate::gpu::shared_gpu() else {
            return false;
        };
        let device = gpu.device();
        let function = stage.compile().expect("Metal takes it");
        let pipeline = safe_metal::compute::ComputePipeline::new(device, &function);
        let pipeline = pipeline.expect("a pipeline");
        let shared = safe_metal::buffer::StorageMode::Shared;
        let buffer = safe_metal::buffer::Buffer::with_data(device, data, shared);
        let buffer = buffer.expect("a buffer");
        let commands = gpu.queue().command_buffer().expect("commands");
        {
            let mut encoder = commands.compute_encoder().expect("an encoder");
            encoder.set_pipeline(&pipeline);
            encoder.set_buffer(0, &buffer, 0).expect("slot 0");
            let size = u32::try_from(size_of_val(data)).expect("small");
            encoder
                .set_bytes(SIZES_SLOT, &size.to_le_bytes())
                .expect("the lengths");
            for (index, length) in (0..).zip(&stage.workgroup_memory) {
                encoder
                    .set_threadgroup_memory_length(index, *length)
                    .expect("the shared memory");
            }
            encoder
                .dispatch_threadgroups((1, 1, 1), (1, 1, 1))
                .expect("dispatch");
        }
        let committed = commands.commit();
        let _status = committed.wait_until_completed();
        assert!(committed.error().is_none(), "{:?}", committed.error());
        buffer.read(0, data).expect("in range");
        true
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

    /// What naga lacks still computes: a matrix inverse, a modulo, the bits of a
    /// 16-bit float, and memory a workgroup shares.
    #[test]
    fn instructions_naga_lacks_run_on_the_gpu() {
        let compute = naga::ShaderStage::Compute;
        let stage = stage(&fixtures::uncommon_kernel(), compute, None);
        assert_eq!(stage.workgroup_memory, [16]);
        let mut back = [0; 4];
        if run(&stage, &mut back) {
            assert_eq!(back.map(f32::from_bits), [0.25, 2.0, 15872.0, 5.0]);
        }
    }

    /// An atomic operation on one component of a shared vector, among reads and
    /// writes of all of it.
    #[test]
    fn a_shared_vector_has_atomic_components() {
        let compute = naga::ShaderStage::Compute;
        let stage = stage(&fixtures::masks_kernel(), compute, None);
        let mut value = [1, 0];
        if run(&stage, &mut value) {
            // (4, 8), with 3 joined to the component the buffer names.
            assert_eq!(value, [4, 11]);
        }
    }

    /// A `case` that ends the loop around its switch does, with its value.
    #[test]
    fn a_switch_can_end_a_loop() {
        let compute = naga::ShaderStage::Compute;
        let stage = stage(&fixtures::switch_kernel(), compute, None);
        for (given, wanted) in [(0_u32, 10_u32), (1, 20), (7, 30)] {
            let mut value = [given];
            if run(&stage, &mut value) {
                assert_eq!(value, [wanted], "from {given}");
            }
        }
    }

    /// An input attachment is a texture, and a fragment its own subgroup.
    #[test]
    fn a_subpass_reads_what_the_last_one_drew() {
        let stage = stage(
            &fixtures::subpass_fragment(),
            naga::ShaderStage::Fragment,
            None,
        );
        assert!(stage.source.contains(".read("), "{}", stage.source);
        assert!(!stage.source.contains("simd_is_first"), "{}", stage.source);
        if crate::gpu::shared_gpu().is_some() {
            stage.compile().expect("Metal takes it");
        }
    }

    #[test]
    fn a_shader_can_tell_a_helper_invocation() {
        let stage = stage(
            &fixtures::helper_fragment(),
            naga::ShaderStage::Fragment,
            None,
        );
        assert!(stage.source.contains("simd_is_helper_thread"));
        if crate::gpu::shared_gpu().is_some() {
            stage.compile().expect("Metal takes it");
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
