//! The geometry pre-pass on the D3D11 side: the buffers a geometry shader
//! expands into, and the three submissions that fill and consume them.
//!
//! [`crate::gpu::shader::geometry`] turns the vertex/geometry pair into Metal
//! shading language; everything Metal-visible about *running* it lives here:
//!
//! 1. warm — assemble the vertex stream's inputs on the CPU into the rows the
//!    vertex kernel reads, size the buffers, create the pipelines;
//! 2. encode — dispatch the vertex kernel, dispatch the geometry kernel, then
//!    draw the emitted vertices with the pass-through stage.
//!
//! # One buffer set per command
//!
//! The buffers are per *draw*, not per renderer: `warm` uploads every command of
//! a submission before `encode` replays any of it, so a shared set would hold
//! only the last draw's rows. [`Renderer::prepasses`] is indexed by the command's
//! position in the list and rebuilt on every submission.
//!
//! # Sizes are baked into the kernels
//!
//! A kernel declares its row buffers as fixed-length arrays, which is what keeps
//! Naga from needing a `_mslBufferSizes` argument. The length is therefore part
//! of the compiled shader, so it is bucketed: a draw rounds its word count up to
//! a power of two, kernels are cached per bucket, and every buffer is allocated
//! at the bucket size — longer than any row region a kernel will address, and
//! never shorter than the length it declared.
//!
//! # The spare row
//!
//! One invocation owns `dcl_maxout` rows, and an invocation can emit fewer. The
//! unused tail cannot be "not drawn" — the draw's index count is fixed before the
//! GPU runs — so the index buffer is pre-filled with the index of one spare row
//! past every slot, and that row's `w` is set to `-1`: outside the clip volume,
//! so the rasterizer discards the primitive instead of drawing it at the origin.
//! A triangle or a line of repeated vertices would already be degenerate; a point
//! is not, which is why the row exists.
//!
//! # The inputs are assembled on the CPU
//!
//! Pass 1 reads its inputs from a buffer rather than from a vertex stream, so the
//! draw's vertex buffers are decoded into `(vertex, register)` rows here. That
//! keeps the format conversion in Rust — where [`super::formats::vertex_format`]
//! already says which formats WIE models — instead of in generated code, and it
//! is why the input layout only has to agree with what the guest declared.

use std::sync::Arc;

use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::command::CommandBuffer;
use safe_metal::compute::{ComputeEncoder, ComputePipeline};
use safe_metal::library::{CompileOptions, FunctionKind, Library};
use safe_metal::pipeline::{
    RenderPipelineState, VertexAttribute, VertexBufferLayout, VertexDescriptor, VertexFormat,
};
use safe_metal::render::IndexType;

use super::encode::{OpenPass, PassKey, PassLoads, PipelineKey, Presentation, end_pass, note_pass};
use super::formats::{primitive, render_pipeline_descriptor, topology_class};
use super::render::{Renderer, blend_state, stage_function};
use super::state::{Bindings, D3d11State, DrawArgs, InputElement, StateDesc};
use crate::gpu::shader::geometry;
use crate::gpu::shader::ir::ShaderModule;
use crate::gpu::shader::{TranslateOptions, TranslatedShader};
use crate::gpu::{GpuDevice, stats};

/// What identifies a compiled geometry pre-pass.
///
/// The shader pair decides the kernels' code and the word bucket decides their
/// array lengths; nothing else reaches them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct GeometryKey {
    vertex_shader: u64,
    geometry_shader: u64,
    /// The buffer length the kernels are declared with, in 32-bit words.
    words: u32,
}

impl GeometryKey {
    /// Whether the pre-pass was lowered from one of `objects`.
    pub(super) fn names(&self, objects: &[u64]) -> bool {
        [self.vertex_shader, self.geometry_shader]
            .iter()
            .any(|shader| objects.contains(shader))
    }
}

/// The two compute kernels of one pre-pass.
pub(crate) struct GeometryKernels {
    vertex: ComputePipeline,
    geometry: ComputePipeline,
}

/// One draw's pre-pass buffers: filled by [`Renderer::warm`], consumed by
/// [`Renderer::draw_geometry`].
pub(crate) struct GeometryDraw {
    key: GeometryKey,
    /// The vertex stream's inputs, assembled into rows.
    input: Arc<Buffer>,
    /// The vertex stage's output rows.
    vertex_rows: Arc<Buffer>,
    /// The emitted vertices, plus the spare row.
    output_rows: Arc<Buffer>,
    /// The list indices the geometry kernel writes.
    indices: Arc<Buffer>,
    /// Vertices the first kernel runs, and primitives the second one runs.
    vertex_count: u32,
    primitive_count: u32,
    /// Indices the final draw consumes.
    index_count: u32,
    /// The pass-through render pipeline's key.
    render: PipelineKey,
}

/// A draw whose geometry shader an order of corners replaces.
pub(crate) struct ReorderedDraw {
    /// `u32` indices of a triangle list.
    pub(super) indices: Buffer,
    pub(super) count: u32,
}

/// The triangles of `stream` as a list, each one starting at the corner its
/// number calls for: `corners` has the even ones' and the odd ones'.
fn reordered_corners(
    stream: &[u32],
    strip: bool,
    restart: Option<u32>,
    corners: [usize; 2],
) -> Vec<u32> {
    let mut indices = Vec::with_capacity(stream.len().saturating_mul(3));
    let mut number = 0_usize;
    let mut add = |mut triangle: [u32; 3]| {
        triangle.rotate_left(corners[number % 2]);
        indices.extend(triangle);
        number = number.wrapping_add(1);
    };
    if !strip {
        for triangle in stream.as_chunks::<3>().0 {
            add(*triangle);
        }
        return indices;
    }
    for part in stream.split(|&index| Some(index) == restart) {
        for (at, triangle) in part.array_windows::<3>().enumerate() {
            let [first, second, third] = *triangle;
            // Every other triangle of a strip is wound the other way.
            add(if at % 2 == 0 {
                [first, second, third]
            } else {
                [first, third, second]
            });
        }
    }
    indices
}

impl std::fmt::Debug for GeometryDraw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeometryDraw")
            .field("vertex_count", &self.vertex_count)
            .field("primitive_count", &self.primitive_count)
            .field("index_count", &self.index_count)
            .finish_non_exhaustive()
    }
}

/// The row counts a draw's buffers and pipeline are built from.
#[derive(Debug, Clone, Copy)]
struct Facts {
    /// Rows per emitted vertex.
    output_rows: u32,
    /// The row that carries `SV_Position`, which the spare row poisons.
    position_row: Option<u32>,
    /// The `D3D11_PRIMITIVE_TOPOLOGY` the produced list is drawn with.
    output_topology: u32,
}

/// The most 32-bit words one pre-pass buffer may hold.
///
/// Four buffers of this size are 16 MiB each. A draw that needs more is refused
/// by name rather than silently truncated.
pub(super) const MAX_PREPASS_WORDS: u32 = 1 << 22;

/// The smallest pre-pass buffer, so a one-point draw does not compile a kernel
/// for an eight-word array.
pub(super) const MIN_PREPASS_WORDS: u32 = 1 << 10;

/// The vertex buffer slot the pass-through stage reads its rows from.
pub(super) const ROW_BUFFER_SLOT: u32 = 0;

impl Renderer {
    /// The list indices that make `bindings.geometry` unnecessary, when all it
    /// does is choose which corner its flat values come from.
    ///
    /// ANGLE binds such a shader for every `flat` varying: OpenGL takes the
    /// value of the last corner, Direct3D and Metal that of the first. Listing
    /// the corners from that one on has the same effect, and the GPU draws it
    /// like any other draw, instances included.
    pub(super) fn reordered_draw(
        &self,
        bindings: &Bindings,
        args: DrawArgs,
        state: &D3d11State,
    ) -> Option<ReorderedDraw> {
        const TRIANGLE_LIST: u32 = 4;
        const TRIANGLE_STRIP: u32 = 5;

        let vertex = state.shader(bindings.shaders[0]?)?.program.as_ref()?;
        let geometry = state.shader(bindings.geometry.shader?)?.module.as_ref()?;
        let pixel = match bindings.shaders[1] {
            Some(pixel) => Some(&state.shader(pixel)?.program.as_ref()?.module),
            None => None,
        };
        let corners = geometry::provoking_corners(&vertex.module, geometry, pixel)?;
        let strip = match bindings.topology {
            TRIANGLE_LIST => false,
            TRIANGLE_STRIP => true,
            _ => return None,
        };
        let count = if args.indexed {
            args.index_count
        } else {
            args.vertex_count
        };
        let restart = match bindings.index_buffer {
            Some((_, format, _)) if args.indexed && strip => {
                Some(match super::formats::index_type(format) {
                    IndexType::U16 => u32::from(u16::MAX),
                    IndexType::U32 => u32::MAX,
                })
            }
            _ => None,
        };
        let stream = (0..usize::try_from(count).ok()?)
            .map(|position| self.stream_index(bindings, args, position, state))
            .collect::<Option<Vec<u32>>>()?;
        let indices = reordered_corners(&stream, strip, restart, corners);
        let bytes: Vec<u8> = indices
            .iter()
            .flat_map(|index| index.to_le_bytes())
            .collect();
        // A draw of nothing still needs a buffer Metal can make.
        let bytes = if bytes.is_empty() { vec![0; 4] } else { bytes };
        Some(ReorderedDraw {
            indices: Buffer::with_data(self.device.device(), &bytes, BufferStorage::Shared).ok()?,
            count: u32::try_from(indices.len()).ok()?,
        })
    }

    /// The pre-pass for one draw, or `None` when the draw must draw nothing.
    ///
    /// `None` never means "draw it without the geometry shader": binding one and
    /// drawing the un-expanded primitives would paint a *wrong* picture, which is
    /// worse than none. Every refusal is logged once, by name.
    pub(crate) fn warm_geometry(
        &mut self,
        bindings: &Bindings,
        args: DrawArgs,
        state: &D3d11State,
    ) -> Option<GeometryDraw> {
        let geometry_shader = bindings.geometry.shader?;
        let vertex_shader = bindings.shaders[0]?;
        let Some(pixel_shader) = bindings.shaders[1] else {
            self.refuse_once("geometry-pixel", "a geometry draw with no pixel shader");
            return None;
        };
        let Some(geometry_module) = state
            .shader(geometry_shader)
            .and_then(|record| record.module.clone())
        else {
            self.refuse_once(
                "geometry-module",
                "a geometry shader the pre-pass did not decode",
            );
            return None;
        };
        let Some(vertex_module) = state
            .shader(vertex_shader)
            .and_then(|record| record.program.as_ref())
            .map(|program| program.module.clone())
        else {
            self.refuse_once(
                "geometry-vertex",
                "a geometry draw whose vertex shader was refused",
            );
            return None;
        };
        let Some(layout) = geometry_module.geometry else {
            self.refuse_once(
                "geometry-layout",
                "a geometry shader without an input primitive",
            );
            return None;
        };
        if args.instance_count > 1 {
            self.refuse_once(
                "geometry-instances",
                "an instanced draw through a geometry shader",
            );
            return None;
        }
        if !layout.input.list_topologies().contains(&bindings.topology) {
            self.refuse_once(
                "geometry-topology",
                &format!(
                    "a geometry shader fed {} primitives from a topology that is not a list",
                    layout.input.name()
                ),
            );
            return None;
        }

        let vertex_count = if args.indexed {
            args.index_count
        } else {
            args.vertex_count
        };
        let primitive_count = vertex_count / layout.input.vertices().max(1);
        if primitive_count == 0 {
            return None;
        }
        let rows = primitive_count.saturating_mul(layout.max_output_vertices);
        let index_count = rows.saturating_mul(layout.output.indices_per_vertex());
        // The row counts are read off the two signatures rather than the lowered
        // plan, because the plan's kernels are declared with the bucket this
        // computation produces.
        let vertex_rows = highest_register(&vertex_module.inputs);
        let vertex_output_rows = highest_register(&vertex_module.outputs);
        let output_rows = highest_register(&geometry_module.outputs);
        let words = prepass_words(
            vertex_count,
            vertex_rows.max(vertex_output_rows),
            rows,
            output_rows,
            index_count,
        )
        .next_power_of_two()
        .clamp(MIN_PREPASS_WORDS, MAX_PREPASS_WORDS);
        let key = GeometryKey {
            vertex_shader,
            geometry_shader,
            words,
        };
        if !self.ensure_plan(key, &vertex_module, &geometry_module) {
            return None;
        }
        let facts = self.facts(key)?;
        let Some(render) = self.geometry_render_key(key, &facts, bindings, pixel_shader, state)
        else {
            self.refuse_once(
                "geometry-attachments",
                "a geometry draw with no colour attachment WIE can render to",
            );
            return None;
        };
        if !self.ensure_kernels(key)
            || !self.ensure_render_pipeline(&render, key, pixel_shader, state)
        {
            return None;
        }

        let bytes = usize::try_from(words).unwrap_or(0).saturating_mul(4);
        let plan = self.geometry_plans.get(&key)?;
        let input_rows = usize::try_from(plan.vertex_rows).ok()?;
        let inputs: Vec<(u32, &str, u32)> = plan
            .vertex_inputs
            .iter()
            .map(|(register, semantic, index)| (*register, semantic.as_str(), *index))
            .collect();
        let Some(input) = self.assemble_input_rows(
            bindings,
            args,
            vertex_count,
            input_rows,
            &inputs,
            bytes,
            state,
        ) else {
            self.refuse_once(
                "geometry-inputs",
                "a geometry draw whose vertex elements WIE cannot decode",
            );
            return None;
        };
        let Some(vertex_rows) = zeroed(self.device.as_ref(), bytes) else {
            self.refuse_once(
                "geometry-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        let Some(output_rows) =
            self.output_row_buffer(bytes, rows, facts.position_row, facts.output_rows)
        else {
            self.refuse_once(
                "geometry-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        let Some(indices) = self.index_buffer(bytes, index_count, rows) else {
            self.refuse_once(
                "geometry-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        Some(GeometryDraw {
            key,
            input: Arc::new(input),
            vertex_rows: Arc::new(vertex_rows),
            output_rows: Arc::new(output_rows),
            indices: Arc::new(indices),
            vertex_count,
            primitive_count,
            index_count,
            render,
        })
    }

    /// Record the pre-pass and then the draw that consumes its output.
    pub(super) fn draw_geometry<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        draw: &GeometryDraw,
        bindings: &Bindings,
        state: &'a D3d11State,
        presentation: &mut Presentation,
    ) -> Result<(), String> {
        let (Some(plan), Some(kernels)) = (
            self.geometry_plans.get(&draw.key),
            self.geometry_kernels.get(&draw.key),
        ) else {
            return Ok(());
        };
        // The dispatches cannot be recorded inside a render pass.
        let mut open = pass.take();
        end_pass(&mut open);
        let thread_group = plan.thread_group;

        let mut encoder = command_buffer
            .compute_encoder()
            .map_err(|error| format!("geometry vertex encoder: {error}"))?;
        encoder.set_pipeline(&kernels.vertex);
        self.bind_kernel_stage(
            &mut encoder,
            (&bindings.constant_buffers[0], &bindings.constant_offsets[0]),
            &bindings.shader_resources[0],
            &bindings.samplers[0],
            state,
            &plan.vertex,
        )?;
        for (slot, buffer) in [
            (plan.input_slot(), &draw.input),
            (plan.vertex_slot(), &draw.vertex_rows),
        ] {
            let Some(slot) = slot else {
                return Err("the vertex kernel has no row buffer".to_string());
            };
            encoder
                .set_buffer(slot, buffer, 0)
                .map_err(|error| format!("bind vertex rows: {error}"))?;
        }
        encoder
            .dispatch_threadgroups(groups(draw.vertex_count, thread_group), tuple(thread_group))
            .map_err(|error| format!("geometry vertex dispatch: {error}"))?;
        encoder.end();

        let mut encoder = command_buffer
            .compute_encoder()
            .map_err(|error| format!("geometry shader encoder: {error}"))?;
        encoder.set_pipeline(&kernels.geometry);
        self.bind_kernel_stage(
            &mut encoder,
            (
                &bindings.geometry.constant_buffers,
                &bindings.geometry.constant_offsets,
            ),
            &bindings.geometry.shader_resources,
            &bindings.geometry.samplers,
            state,
            &plan.geometry,
        )?;
        for (slot, buffer) in [
            (plan.geometry_input_slot(), &draw.vertex_rows),
            (plan.output_slot(), &draw.output_rows),
            (plan.index_slot(), &draw.indices),
        ] {
            let Some(slot) = slot else {
                return Err("the geometry kernel has no row buffer".to_string());
            };
            encoder
                .set_buffer(slot, buffer, 0)
                .map_err(|error| format!("bind geometry rows: {error}"))?;
        }
        encoder
            .dispatch_threadgroups(
                groups(draw.primitive_count, thread_group),
                tuple(thread_group),
            )
            .map_err(|error| format!("geometry shader dispatch: {error}"))?;
        encoder.end();

        let Some(pipeline) = self.geometry_render.get(&draw.render) else {
            return Ok(());
        };
        let pass_key = PassKey::of(bindings);
        self.open_pass(pass, command_buffer, pass_key, PassLoads::default(), state)?;
        let Some(open) = pass.as_mut() else {
            return Ok(());
        };
        if open.key != pass_key {
            return Ok(());
        }
        note_pass(&pass_key, state, presentation);
        let encoder = &mut open.encoder;
        encoder
            .set_pipeline(pipeline)
            .map_err(|error| format!("bind geometry pipeline: {error}"))?;
        if !self.bind_states(encoder, bindings, state)? {
            return Ok(());
        }
        encoder
            .set_vertex_buffer(ROW_BUFFER_SLOT, &draw.output_rows, 0)
            .map_err(|error| format!("bind emitted rows: {error}"))?;
        self.bind_stage(encoder, bindings, state, 1)?;
        encoder
            .draw_indexed_primitives_scan(
                primitive(plan.layout.output.draw_topology()),
                draw.index_count,
                IndexType::U32,
                &draw.indices,
                0,
                1,
                0,
                0,
            )
            .map_err(|error| format!("geometry draw: {error}"))?;
        Ok(())
    }

    /// The lowered plan for a shader pair, creating it on first use.
    fn ensure_plan(
        &mut self,
        key: GeometryKey,
        vertex: &ShaderModule,
        geometry: &ShaderModule,
    ) -> bool {
        if self.geometry_plans.contains_key(&key) {
            return true;
        }
        let options = TranslateOptions::default();
        match geometry::plan(vertex, geometry, key.words, &options) {
            Ok(plan) => {
                self.geometry_plans.insert(key, plan);
                true
            }
            Err(error) => {
                self.refuse_once("geometry-plan", &format!("{error}"));
                false
            }
        }
    }

    /// The row counts of an already-lowered plan.
    fn facts(&self, key: GeometryKey) -> Option<Facts> {
        let plan = self.geometry_plans.get(&key)?;
        Some(Facts {
            output_rows: plan.output_rows,
            position_row: plan.position_row,
            output_topology: plan.layout.output.draw_topology(),
        })
    }

    /// The two compute kernels of a pre-pass, created on first use.
    fn ensure_kernels(&mut self, key: GeometryKey) -> bool {
        if self.geometry_kernels.contains_key(&key) {
            return true;
        }
        let built = {
            let Some(plan) = self.geometry_plans.get(&key) else {
                return false;
            };
            compile_kernel(self.device.as_ref(), &plan.vertex).and_then(|vertex| {
                compile_kernel(self.device.as_ref(), &plan.geometry)
                    .map(|geometry| GeometryKernels { vertex, geometry })
            })
        };
        match built {
            Ok(kernels) => {
                stats::add_pipeline();
                stats::add_pipeline();
                self.geometry_kernels.insert(key, kernels);
                true
            }
            Err(error) => {
                self.refuse_once("geometry-kernels", &error);
                false
            }
        }
    }

    /// The pipeline key the pass-through draw resolves to.
    fn geometry_render_key(
        &self,
        key: GeometryKey,
        facts: &Facts,
        bindings: &Bindings,
        pixel_shader: u64,
        state: &D3d11State,
    ) -> Option<PipelineKey> {
        Some(PipelineKey {
            // The geometry shader object stands in for the vertex shader: the
            // pass-through stage is not the guest's vertex shader, so two draws
            // with one pixel shader and different geometry shaders are different
            // pipelines. Nothing else is ever keyed on a geometry object.
            vertex_shader: key.geometry_shader,
            pixel_shader,
            input_layout: 0,
            attachments: self.attachments(bindings, state)?,
            blend: blend_state(bindings, state),
            // The emitted primitive is a *list* whatever the input topology was:
            // the kernel does the strip-to-list conversion.
            topology: topology_class(facts.output_topology),
            strides: vec![(ROW_BUFFER_SLOT, facts.output_rows.saturating_mul(16))],
        })
    }

    /// The pass-through render pipeline, created on first use.
    fn ensure_render_pipeline(
        &mut self,
        render: &PipelineKey,
        key: GeometryKey,
        pixel_shader: u64,
        state: &D3d11State,
    ) -> bool {
        if self.geometry_render.contains_key(render) {
            return true;
        }
        let built = {
            let Some(plan) = self.geometry_plans.get(&key) else {
                return false;
            };
            let Some(pixel_program) = state
                .shader(pixel_shader)
                .and_then(|record| record.program.as_ref())
            else {
                self.refuse_once(
                    "geometry-render",
                    "a geometry draw whose pixel shader was refused",
                );
                return false;
            };
            compile_pass_through(
                self.device.as_ref(),
                &plan.passthrough,
                plan.output_rows,
                pixel_program,
                render,
            )
        };
        match built {
            Ok(pipeline) => {
                stats::add_pipeline();
                self.geometry_render.insert(render.clone(), pipeline);
                true
            }
            Err(error) => {
                self.refuse_once("geometry-render", &error);
                false
            }
        }
    }

    /// Bind one kernel's constant buffers, textures and samplers.
    pub(super) fn bind_kernel_stage(
        &self,
        encoder: &mut ComputeEncoder<'_>,
        (constants, constant_offsets): (&Vec<u64>, &Vec<u32>),
        resources: &[u64],
        samplers: &[u64],
        state: &D3d11State,
        program: &TranslatedShader,
    ) -> Result<(), String> {
        for entry in &program.bindings.constant_buffers {
            let (buffer, offset) =
                self.bound_constants(Some(constants), Some(constant_offsets), entry.register);
            encoder
                .set_buffer(entry.metal_index, &buffer, offset)
                .map_err(|error| {
                    format!("bind kernel constant buffer {}: {error}", entry.register)
                })?;
        }
        for entry in &program.bindings.textures {
            let object = resources
                .get(usize::try_from(entry.register).unwrap_or(usize::MAX))
                .copied()
                .unwrap_or(0);
            encoder.set_texture(entry.metal_index, self.bound_texture(object, state));
        }
        for entry in &program.bindings.samplers {
            let desc = samplers
                .get(usize::try_from(entry.register).unwrap_or(usize::MAX))
                .and_then(|object| state.state(*object))
                .and_then(|desc| match desc {
                    StateDesc::Sampler(desc) => Some(*desc),
                    _ => None,
                });
            let sampler = match desc {
                Some(desc) => self.sampler_for(desc),
                None => &self.default_sampler,
            };
            encoder
                .set_sampler(entry.metal_index, sampler)
                .map_err(|error| format!("bind kernel sampler {}: {error}", entry.register))?;
        }
        Ok(())
    }

    /// The emitted-vertex buffer, with its spare row's position set to `-1`.
    fn output_row_buffer(
        &self,
        bytes: usize,
        rows: u32,
        position_row: Option<u32>,
        output_rows: u32,
    ) -> Option<Buffer> {
        let mut zeros = vec![0_u8; bytes];
        if let Some(position) = position_row {
            let word = rows
                .saturating_mul(output_rows)
                .saturating_add(position)
                .saturating_mul(16)
                .saturating_add(12);
            let start = usize::try_from(word).ok()?;
            let slot = zeros.get_mut(start..start.checked_add(4)?)?;
            slot.copy_from_slice(&(-1.0_f32).to_le_bytes());
        }
        Buffer::with_data(self.device.device(), &zeros, BufferStorage::Shared).ok()
    }

    /// The index buffer, pre-filled with the spare row's index.
    ///
    /// Every slot an invocation does not fill keeps this value, which is a
    /// primitive that names the spare row — and that row is clipped.
    fn index_buffer(&self, bytes: usize, indices: u32, spare: u32) -> Option<Buffer> {
        let pattern = spare.to_le_bytes();
        let mut words = vec![0_u8; bytes];
        for index in 0..usize::try_from(indices).unwrap_or(0) {
            let start = index.checked_mul(4)?;
            let slot = words.get_mut(start..start.checked_add(4)?)?;
            slot.copy_from_slice(&pattern);
        }
        Buffer::with_data(self.device.device(), &words, BufferStorage::Shared).ok()
    }

    /// Assemble the draw's vertex stream into the rows the vertex kernel reads.
    ///
    /// Row `register` of vertex `position` holds `v#register` of that vertex, with
    /// the unused components of an element set to D3D's defaults (`0,0,0,1`). A
    /// register the shader declares but no element supplies stays at those
    /// defaults, which is what a D3D vertex shader would have read.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments name the draw stream, layout, and row buffer"
    )]
    pub(super) fn assemble_input_rows(
        &self,
        bindings: &Bindings,
        args: DrawArgs,
        vertex_count: u32,
        rows: usize,
        inputs: &[(u32, &str, u32)],
        bytes: usize,
        state: &D3d11State,
    ) -> Option<Buffer> {
        let elements = state
            .input_layout(bindings.input_layout.unwrap_or(0))
            .unwrap_or(&[]);

        let mut out = vec![0_u8; bytes];
        for position in 0..usize::try_from(vertex_count).unwrap_or(0) {
            let vertex = self.stream_vertex(bindings, args, position, state);
            let base = position.checked_mul(rows)?.checked_mul(16)?;
            for register in 0..rows {
                let address = base.checked_add(register.checked_mul(16)?)?;
                let Some(slot) = out.get_mut(address..address.checked_add(16)?) else {
                    break;
                };
                for (lane, value) in [0.0_f32, 0.0, 0.0, 1.0].into_iter().enumerate() {
                    let start = lane * 4;
                    slot.get_mut(start..start + 4)?
                        .copy_from_slice(&value.to_le_bytes());
                }
            }
            let Some(vertex) = vertex else {
                continue;
            };
            for (register, semantic, semantic_index) in inputs {
                let element = if semantic.eq_ignore_ascii_case("SV_VertexID") {
                    // The number in the index buffer, without the base.
                    let number = vertex.wrapping_sub(args.vertex_start);
                    Some([f32::from_bits(number); 4])
                } else {
                    elements
                        .iter()
                        .find(|element| {
                            element.semantic.eq_ignore_ascii_case(semantic)
                                && element.index == *semantic_index
                        })
                        .and_then(|element| self.decode_element(element, vertex, bindings, state))
                };
                let Some(element) = element else {
                    continue;
                };
                let address =
                    base.checked_add(usize::try_from(*register).ok()?.checked_mul(16)?)?;
                let Some(slot) = out.get_mut(address..address.checked_add(16)?) else {
                    continue;
                };
                for (lane, value) in element.into_iter().enumerate() {
                    let start = lane * 4;
                    slot.get_mut(start..start + 4)?
                        .copy_from_slice(&value.to_le_bytes());
                }
            }
        }
        Buffer::with_data(self.device.device(), &out, BufferStorage::Shared).ok()
    }

    /// The vertex a draw's stream position names.
    fn stream_vertex(
        &self,
        bindings: &Bindings,
        args: DrawArgs,
        position: usize,
        state: &D3d11State,
    ) -> Option<u32> {
        let vertex = self.stream_index(bindings, args, position, state)?;
        // `BaseVertexLocation` is signed, which wrapping addition covers.
        Some(vertex.wrapping_add(args.vertex_start))
    }

    /// What the index buffer has at a stream position, or the position itself.
    fn stream_index(
        &self,
        bindings: &Bindings,
        args: DrawArgs,
        position: usize,
        state: &D3d11State,
    ) -> Option<u32> {
        if !args.indexed {
            return u32::try_from(position).ok();
        }
        let (object, format, offset) = bindings.index_buffer?;
        let record = state.resource(object)?;
        let width = if super::formats::index_type(format) == IndexType::U16 {
            2
        } else {
            4
        };
        let start = usize::try_from(offset)
            .ok()?
            .checked_add(usize::try_from(args.start_index).ok()?.checked_mul(width)?)?
            .checked_add(position.checked_mul(width)?)?;
        let bytes = record.bytes.get(start..start.checked_add(width)?)?;
        let index = if width == 2 {
            u32::from(u16::from_le_bytes(bytes.try_into().ok()?))
        } else {
            u32::from_le_bytes(bytes.try_into().ok()?)
        };
        Some(index)
    }

    /// One input element of one vertex, as four lanes.
    ///
    /// A component the element's format does not supply takes the value D3D's
    /// input assembler gives it: `0`, except for `w`, which is `1` — a three
    /// float position is a point at `w = 1`, not a clipped `w = 0`.
    ///
    /// A format this module does not model makes the whole draw refused rather
    /// than silently zero: `None` from here propagates to the caller's refusal.
    fn decode_element(
        &self,
        element: &InputElement,
        vertex: u32,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Option<[f32; 4]> {
        let (object, stride, offset) = *bindings
            .vertex_buffers
            .get(usize::try_from(element.slot).unwrap_or(usize::MAX))?;
        let record = state.resource(object)?;
        let start = usize::try_from(offset)
            .ok()?
            .checked_add(
                usize::try_from(vertex)
                    .ok()?
                    .checked_mul(usize::try_from(stride).ok()?)?,
            )?
            .checked_add(usize::try_from(element.offset).ok()?)?;
        let bytes = record.bytes.get(start..)?;
        element_value(element.format, bytes)
    }

    /// Log a refusal once per reason, so a draw that repeats does not flood the
    /// log with the same line.
    pub(super) fn refuse_once(&mut self, reason: &'static str, what: &str) {
        if self.geometry_refusals.insert(reason) {
            tracing::warn!(
                target: "wiegui",
                reason,
                what,
                "D3D11 geometry shader draw refused: the draw is a no-op"
            );
        }
    }
}

/// Reinterpret a three-element threadgroup size as the tuple Metal takes.
pub(super) fn tuple(size: [u32; 3]) -> (u32, u32, u32) {
    (size[0], size[1], size[2])
}

/// The threadgroup count that covers `count` invocations.
pub(super) fn groups(count: u32, size: [u32; 3]) -> (u32, u32, u32) {
    (count.div_ceil(size[0].max(1)), 1, 1)
}

/// Compile one pre-pass kernel.
pub(super) fn compile_kernel(
    device: &GpuDevice,
    program: &TranslatedShader,
) -> Result<ComputePipeline, String> {
    let library = Library::from_source(
        device.device(),
        &program.msl_source,
        &CompileOptions::default(),
    )
    .map_err(|error| format!("compile: {error}"))?;
    let function = stage_function(&library, FunctionKind::Kernel)?;
    ComputePipeline::new(device.device(), &function).map_err(|error| format!("pipeline: {error}"))
}

/// Compile a pass-through vertex stage and the bound pixel shader together.
///
/// Shared with the tessellation pre-pass: both end in a draw whose vertices are
/// rows of a buffer, so neither the stage nor the descriptor is geometry-specific.
pub(super) fn compile_pass_through(
    device: &GpuDevice,
    passthrough: &TranslatedShader,
    rows: u32,
    pixel: &TranslatedShader,
    render: &PipelineKey,
) -> Result<RenderPipelineState, String> {
    let library = Library::from_source(
        device.device(),
        &passthrough.msl_source,
        &CompileOptions::default(),
    )
    .map_err(|error| format!("pass-through compile: {error}"))?;
    let vertex = stage_function(&library, FunctionKind::Vertex)?;
    let pixel_library = Library::from_source(
        device.device(),
        &pixel.msl_source,
        &CompileOptions::default(),
    )
    .map_err(|error| format!("pixel shader compile: {error}"))?;
    let fragment = stage_function(&pixel_library, FunctionKind::Fragment)?;
    let mut descriptor = render_pipeline_descriptor(vertex, Some(fragment), render);
    if let Some(vertex_descriptor) = pass_through_descriptor(rows, &passthrough.inputs) {
        descriptor = descriptor.with_vertex_descriptor(vertex_descriptor);
    }
    RenderPipelineState::new(device.device(), &descriptor)
        .map_err(|error| format!("pass-through pipeline: {error}"))
}

/// The vertex attribute list the pass-through stage reads the emitted rows with.
///
/// One attribute per row, at `offset = row * 16` in a buffer whose stride is the
/// row count times 16, so `[[attribute(n)]]` is the `n`th output register.
pub(super) fn pass_through_descriptor(
    rows: u32,
    inputs: &[crate::gpu::shader::SignatureParam],
) -> Option<VertexDescriptor> {
    let stride = u64::from(rows).checked_mul(16)?;
    let mut descriptor = VertexDescriptor::new()
        .with_layout(VertexBufferLayout::new(u64::from(ROW_BUFFER_SLOT), stride));
    for (row, input) in inputs.iter().enumerate() {
        let format = match input.components {
            1 => VertexFormat::Float1,
            2 => VertexFormat::Float2,
            3 => VertexFormat::Float3,
            4 => VertexFormat::Float4,
            _ => return None,
        };
        let offset = u64::try_from(row).ok()?.checked_mul(16)?;
        descriptor = descriptor.with_attribute(VertexAttribute::new(
            format,
            offset,
            u64::from(ROW_BUFFER_SLOT),
        ));
    }
    Some(descriptor)
}

/// A buffer of `bytes` zero bytes.
pub(super) fn zeroed(device: &GpuDevice, bytes: usize) -> Option<Buffer> {
    let zeros = vec![0_u8; bytes];
    Buffer::with_data(device.device(), &zeros, BufferStorage::Shared).ok()
}

/// The words a draw's pre-pass buffers need, before bucketing.
///
/// The four buffers are separate Metal allocations, so the bucket is the largest
/// of them rather than their sum: the vertex stage's rows, the emitted rows plus
/// the spare one, and the index list.
fn prepass_words(
    vertex_count: u32,
    rows_per_vertex: u32,
    rows: u32,
    output_rows: u32,
    indices: u32,
) -> u32 {
    let stage = vertex_count
        .saturating_mul(rows_per_vertex.max(1))
        .saturating_mul(4);
    let emitted = rows
        .saturating_add(1)
        .saturating_mul(output_rows.max(1))
        .saturating_mul(4);
    stage.max(emitted).max(indices).max(4)
}

/// The highest register a signature declares, plus one, or `1` for an empty one.
pub(super) fn highest_register(params: &[crate::gpu::shader::SignatureParam]) -> u32 {
    params
        .iter()
        .map(|param| param.register)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// Decode one vertex element into four lanes.
///
/// Integer formats land in the lanes as their bit patterns, because that is what
/// the IR's float lanes hold and what the shader's own typed read expects.
fn element_value(format: u32, bytes: &[u8]) -> Option<[f32; 4]> {
    let float = |index: usize| -> Option<f32> {
        let start = index.checked_mul(4)?;
        Some(f32::from_le_bytes(
            bytes.get(start..start.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let half = |index: usize| -> Option<f32> { half_word(bytes, index).map(decode_half) };
    let byte = |index: usize| -> Option<u8> { bytes.get(index).copied() };
    let word = |index: usize| -> Option<u32> {
        let start = index.checked_mul(4)?;
        Some(u32::from_le_bytes(
            bytes.get(start..start.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    Some(match format {
        // R32G32B32A32_FLOAT.
        2 => [float(0)?, float(1)?, float(2)?, float(3)?],
        // R32G32B32_FLOAT.
        6 => [float(0)?, float(1)?, float(2)?, 1.0],
        // R32G32_FLOAT.
        15 => [float(0)?, float(1)?, 0.0, 1.0],
        // R32_FLOAT.
        40 => [float(0)?, 0.0, 0.0, 1.0],
        // R16G16B16A16_FLOAT.
        10 => [half(0)?, half(1)?, half(2)?, half(3)?],
        // R16G16B16A16_UNORM.
        11 => [
            half_word(bytes, 0)? as f32 / 65535.0,
            half_word(bytes, 1)? as f32 / 65535.0,
            half_word(bytes, 2)? as f32 / 65535.0,
            half_word(bytes, 3)? as f32 / 65535.0,
        ],
        // R16G16_FLOAT.
        33 => [half(0)?, half(1)?, 0.0, 1.0],
        // R16G16_UNORM.
        34 => [
            half_word(bytes, 0)? as f32 / 65535.0,
            half_word(bytes, 1)? as f32 / 65535.0,
            0.0,
            1.0,
        ],
        // R8G8B8A8_UNORM and its typeless/SRGB forms.
        27..=29 => [
            f32::from(byte(0)?) / 255.0,
            f32::from(byte(1)?) / 255.0,
            f32::from(byte(2)?) / 255.0,
            f32::from(byte(3)?) / 255.0,
        ],
        // R8G8B8A8_SNORM.
        30 => [
            signed_byte(byte(0)?),
            signed_byte(byte(1)?),
            signed_byte(byte(2)?),
            signed_byte(byte(3)?),
        ],
        // R8G8_UNORM.
        48 => [
            f32::from(byte(0)?) / 255.0,
            f32::from(byte(1)?) / 255.0,
            0.0,
            1.0,
        ],
        // R8G8_UINT: the two bytes as their integer bit patterns.
        49 => [
            f32::from_bits(u32::from(byte(0)?)),
            f32::from_bits(u32::from(byte(1)?)),
            0.0,
            1.0,
        ],
        // R16G16_SINT.
        35 => [
            f32::from_bits(i32::from(half_word(bytes, 0)? as i16) as u32),
            f32::from_bits(i32::from(half_word(bytes, 1)? as i16) as u32),
            0.0,
            1.0,
        ],
        // R16G16_UINT.
        36 => [
            f32::from_bits(u32::from(half_word(bytes, 0)?)),
            f32::from_bits(u32::from(half_word(bytes, 1)?)),
            0.0,
            1.0,
        ],
        // R16G16_SNORM.
        37 => [
            f32::from(half_word(bytes, 0)? as i16) / 32767.0,
            f32::from(half_word(bytes, 1)? as i16) / 32767.0,
            0.0,
            1.0,
        ],
        // R32_UINT.
        41 => [f32::from_bits(word(0)?), 0.0, 0.0, 1.0],
        _ => return None,
    })
}

/// The `index`th `u16` of `bytes`.
fn half_word(bytes: &[u8], index: usize) -> Option<u16> {
    let start = index.checked_mul(2)?;
    Some(u16::from_le_bytes(
        bytes.get(start..start.checked_add(2)?)?.try_into().ok()?,
    ))
}

/// A signed 8-bit normalized value in `[-1, 1]`.
fn signed_byte(value: u8) -> f32 {
    (f32::from(value as i8) / 127.0).max(-1.0)
}

/// IEEE-754 binary16 to binary32.
fn decode_half(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exponent = (bits >> 10) & 0x1F;
    let mantissa = u32::from(bits & 0x3FF);
    if exponent == 0 {
        // A subnormal (or zero): `mantissa * 2^-24`.
        (mantissa as f32) * 5.960_464_5e-8
    } else if exponent == 0x1F {
        // Infinity or NaN.
        f32::from_bits(sign | 0x7F80_0000 | (mantissa << 13))
    } else {
        f32::from_bits(sign | ((u32::from(exponent) + 112) << 23) | (mantissa << 13))
    }
}

#[cfg(test)]
mod tests {
    use super::reordered_corners;

    #[test]
    fn corners_start_at_the_one_that_supplies_the_flat_values() {
        // OpenGL's last corner, as ANGLE names it for a list and for a strip.
        assert_eq!(
            reordered_corners(&[0, 1, 2, 3, 4, 5, 6], false, None, [2, 2]),
            [2, 0, 1, 5, 3, 4]
        );
        assert_eq!(
            reordered_corners(&[0, 1, 2, 3, 4], true, None, [2, 1]),
            [2, 0, 1, 3, 2, 1, 4, 2, 3]
        );
        assert_eq!(
            reordered_corners(&[0, 1, 2, 0xFFFF, 3, 4, 5], true, Some(0xFFFF), [0, 0]),
            [0, 1, 2, 3, 4, 5]
        );
        assert!(reordered_corners(&[0, 1], true, None, [0, 0]).is_empty());
    }
}
