//! The tessellation pre-pass on the D3D11 side: the buffers a hull/domain pair
//! expands into, the dispatches that fill them, and the one stall between.
//!
//! [`crate::gpu::shader::hull`] turns the vertex, hull and domain stages into
//! Metal shading language; everything Metal-visible about *running* them lives
//! here:
//!
//! 1. warm — assemble the patch vertices on the CPU into the rows the vertex
//!    kernel reads, size the buffers, create the pipelines;
//! 2. warm — dispatch the vertex, control-point, fork and join kernels, wait,
//!    read the tess factors back, tessellate on the CPU
//!    ([`crate::gpu::shader::tessellator`]), upload the domain points with their
//!    index list, create the domain stage's pipelines;
//! 3. encode — dispatch the domain kernel, then draw the rows it wrote with the
//!    pass-through stage and the bound pixel shader.
//!
//! # The one stall
//!
//! A tessellation factor is a *shader output*, and the fixed-function tessellator
//! that consumes it is CPU code here, because Metal's tessellator needs a
//! `[[patch]]` post-tessellation vertex function that Naga cannot emit. So the
//! four pre-tessellator dispatches are committed and waited on inside `warm`,
//! which costs one `waitUntilCompleted` per tessellated draw — a pipeline flush
//! per draw, and the reason this is emulation rather than a fast path. The final
//! submission is ordered after it because a Metal queue runs its command buffers
//! in commit order, so the domain dispatch needs no second synchronisation to see
//! the rows.
//!
//! # Sizes are baked into the kernels
//!
//! As in the geometry pre-pass, a kernel declares its row buffers as fixed-length
//! arrays, so the array length is part of the compiled shader and buffers are
//! bucketed to a power of two. The difference is that a tessellated draw's halves
//! are sized by different facts: the control-point half by the draw's patch and
//! control-point counts, the domain half by the tessellator's output, which is
//! only known after the read-back. So they are lowered separately —
//! [`hull::prefix`], then [`hull::domain_stage`] — and cached under separate keys.
//!
//! # What is refused
//!
//! Every refusal is logged once, by name, and makes the draw a no-op rather than
//! a wrong picture: a topology that is not a control-point patch list, a patch
//! list whose control point count disagrees with `dcl_input_control_point_count`,
//! an instanced or indirect draw, a hull/domain/geometry triple (one pipeline
//! cannot be owned by both pre-passes), an incomplete patch, and a draw whose
//! buffers or kernels Metal would not create. A patch whose edge factors cull it
//! draws nothing, which is what D3D11 defines rather than a refusal.

use std::sync::Arc;

use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::command::CommandBuffer;
use safe_metal::compute::{ComputeEncoder, ComputePipeline};
use safe_metal::render::IndexType;

use super::encode::{OpenPass, PassKey, PassLoads, PipelineKey, Presentation, end_pass, note_pass};
use super::formats::{primitive, topology_class};
use super::geometry::{MAX_PREPASS_WORDS, MIN_PREPASS_WORDS, ROW_BUFFER_SLOT, compile_kernel};
use super::geometry::{compile_pass_through, groups, tuple, zeroed};
use super::render::{Renderer, blend_state};

/// One pre-pass stage's bindings: constant buffers with their byte offsets,
/// shader resources, samplers.
type KernelStage<'a> = ((&'a Vec<u64>, &'a Vec<u32>), &'a [u64], &'a [u64]);
use super::state::{Bindings, D3d11State, DrawArgs};
use crate::gpu::shader::hull::{self, HullPrefix, Rows};
use crate::gpu::shader::ir::ShaderModule;
use crate::gpu::shader::tessellator::{self, Request};
use crate::gpu::shader::{TranslateOptions, TranslatedShader};
use crate::gpu::{GpuDevice, stats};

/// What identifies a lowered tessellation pre-pass.
///
/// The shader triple decides the kernels' code and the word bucket decides their
/// array lengths, so both are part of the identity — twice over, once per half of
/// the pipeline (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TessellationKey {
    vertex_shader: u64,
    hull_shader: u64,
    domain_shader: u64,
    /// The buffer length the kernels are declared with, in 32-bit words.
    words: u32,
}

impl TessellationKey {
    /// Whether the pre-pass was lowered from one of `objects`.
    pub(super) fn names(&self, objects: &[u64]) -> bool {
        [self.vertex_shader, self.hull_shader, self.domain_shader]
            .iter()
            .any(|shader| objects.contains(shader))
    }
}

/// The four compute kernels that run before the tessellator.
pub(crate) struct HullKernels {
    vertex: ComputePipeline,
    control_point: Option<ComputePipeline>,
    forks: Vec<ComputePipeline>,
    join: Option<ComputePipeline>,
}

/// One draw's pre-pass: the buffers [`Renderer::warm_tessellation`] filled and
/// [`Renderer::draw_tessellation`] consumes.
pub(crate) struct TessellationDraw {
    key: TessellationKey,
    domain_key: TessellationKey,
    /// The vertex stage's output rows, one run per input control point.
    vertex_rows: Arc<Buffer>,
    /// The control-point phase's output rows, when the shader has that phase.
    control_rows: Arc<Buffer>,
    /// The patch constants the fork and join phases wrote, then read back.
    patch_rows: Arc<Buffer>,
    /// The tessellated vertices, as `(u, v, w, patch)` rows.
    domain_points: Arc<Buffer>,
    /// The domain stage's output rows, one run per tessellated vertex.
    domain_rows: Arc<Buffer>,
    /// The index list that draws the tessellated vertices.
    indices: Arc<Buffer>,
    /// Patches the control-point kernels run, vertices the domain kernel runs,
    /// indices the final draw consumes, and the primitive they name.
    patch_count: u32,
    vertex_count: u32,
    index_count: u32,
    topology: u32,
    render: PipelineKey,
}

impl std::fmt::Debug for TessellationDraw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TessellationDraw")
            .field("patch_count", &self.patch_count)
            .field("vertex_count", &self.vertex_count)
            .field("index_count", &self.index_count)
            .finish_non_exhaustive()
    }
}

/// The shader module a bound pre-pass shader object was decoded into.
///
/// Hull and domain shaders store their decoded module in `record.module`,
/// whereas a vertex shader was translated at creation time and carries its
/// module on `record.program`.
fn module(state: &D3d11State, shader: u64) -> Option<Arc<ShaderModule>> {
    state.shader(shader).and_then(|record| {
        record.module.clone().or_else(|| {
            record
                .program
                .as_ref()
                .map(|program| Arc::new(program.module.clone()))
        })
    })
}

impl Renderer {
    /// The pre-pass for one draw, or `None` when the draw must draw nothing.
    ///
    /// `None` never means "draw it un-expanded": binding a hull shader and
    /// drawing the raw patch vertices would paint a *wrong* picture, which is
    /// worse than none. Every refusal is logged once, by name.
    pub(crate) fn warm_tessellation(
        &mut self,
        bindings: &Bindings,
        args: DrawArgs,
        state: &D3d11State,
    ) -> Option<TessellationDraw> {
        let hull_shader = bindings.hull.shader?;
        let Some(domain_shader) = bindings.domain.shader else {
            self.refuse_tessellation_once(
                "tess-domain-unbound",
                "a hull shader draw with no domain shader bound",
            );
            return None;
        };
        if bindings.geometry.shader.is_some() {
            self.refuse_tessellation_once(
                "tess-geometry",
                "a draw through hull, domain and geometry shaders",
            );
            return None;
        }
        let Some(vertex_shader) = bindings.shaders[0] else {
            self.refuse_tessellation_once(
                "tess-vertex-unbound",
                "a hull shader draw with no vertex shader",
            );
            return None;
        };
        let Some(pixel_shader) = bindings.shaders[1] else {
            self.refuse_tessellation_once(
                "tess-pixel",
                "a tessellated draw with no pixel shader to shade it",
            );
            return None;
        };
        let Some(vertex_module) = module(state, vertex_shader) else {
            self.refuse_tessellation_once(
                "tess-vertex",
                "a tessellated draw whose vertex shader was refused",
            );
            return None;
        };
        let Some(hull_module) = module(state, hull_shader) else {
            self.refuse_tessellation_once("tess-hull", "a hull shader the pre-pass did not decode");
            return None;
        };
        let Some(domain_module) = module(state, domain_shader) else {
            self.refuse_tessellation_once(
                "tess-domain",
                "a domain shader the pre-pass did not decode",
            );
            return None;
        };
        if args.instance_count > 1 {
            self.refuse_tessellation_once(
                "tess-instances",
                "an instanced draw through a hull shader",
            );
            return None;
        }
        let rows = self.tessellation_rows(&vertex_module, &hull_module, &domain_module)?;
        // `D3D11_PRIMITIVE_TOPOLOGY_1_CONTROL_POINT_PATCHLIST` is 33, so the
        // control point count the topology names is the excess over 32. It must
        // be the count the hull shader reads: a patch with fewer vertices than it
        // declares leaves the extra control points undefined, which is a wrong
        // picture rather than a refusal.
        let Some(control_points) = bindings.topology.checked_sub(32).filter(|count| *count > 0)
        else {
            self.refuse_tessellation_once(
                "tess-topology",
                "a hull shader draw whose topology is not a control-point patch list",
            );
            return None;
        };
        if control_points != rows.input_control_points {
            self.refuse_tessellation_once(
                "tess-control-points",
                &format!(
                    "a {control_points} control point patch list through a hull shader reading {}",
                    rows.input_control_points
                ),
            );
            return None;
        }
        let vertex_count = if args.indexed {
            args.index_count
        } else {
            args.vertex_count
        };
        if vertex_count % rows.input_control_points != 0 {
            self.refuse_tessellation_once(
                "tess-patch",
                "a tessellated draw whose vertex count is not a whole number of patches",
            );
            return None;
        }
        let patch_count = vertex_count / rows.input_control_points;
        if patch_count == 0 {
            return None;
        }

        // ── the control-point half ──────────────────────────────────────────
        let words = self.tessellation_words(&rows, patch_count)?;
        let key = TessellationKey {
            vertex_shader,
            hull_shader,
            domain_shader,
            words,
        };
        if !self.ensure_tessellation_plan(key, &vertex_module, &hull_module, &rows)
            || !self.ensure_hull_kernels(key)
        {
            return None;
        }
        let bytes = words_to_bytes(words);
        let Some(input) =
            self.assemble_patch_inputs(key, bindings, args, vertex_count, bytes, state)
        else {
            self.refuse_tessellation_once(
                "tess-inputs",
                "a tessellated draw whose vertex elements WIE cannot decode",
            );
            return None;
        };
        let Some(vertex_rows) = zeroed(self.device.as_ref(), bytes) else {
            self.refuse_tessellation_once(
                "tess-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        let Some(control_rows) = zeroed(self.device.as_ref(), bytes) else {
            self.refuse_tessellation_once(
                "tess-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        let Some(patch_rows) = zeroed(self.device.as_ref(), bytes) else {
            self.refuse_tessellation_once(
                "tess-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };

        // ── passes 1-4, then the read-back this emulation costs ─────────────
        let phases = self.run_hull_phases(
            key,
            bindings,
            state,
            &input,
            &vertex_rows,
            &control_rows,
            &patch_rows,
            patch_count,
        );
        if !phases {
            self.refuse_tessellation_once(
                "tess-dispatch",
                "a tessellation dispatch Metal would not run",
            );
            return None;
        }
        let Some(factors) = self.patch_factors(key, &patch_rows, patch_count) else {
            self.refuse_tessellation_once(
                "tess-factors",
                "a tessellated draw whose patch-constant rows could not be read back",
            );
            return None;
        };

        // ── the tessellator ─────────────────────────────────────────────────
        let Some((points, indices)) = self.tessellate(key, &factors) else {
            // A patch whose edge factors cull it covers no area, which D3D11
            // defines as "draw nothing" rather than as a refusal.
            return None;
        };

        // ── the domain half ─────────────────────────────────────────────────
        let Some(domain_words) = domain_words(points.len(), indices.len(), &rows) else {
            self.refuse_tessellation_once(
                "tess-domain-words",
                "a tessellated draw with more vertices than the pre-pass buffers hold",
            );
            return None;
        };
        let domain_key = TessellationKey {
            words: domain_words,
            ..key
        };
        if !self.ensure_domain_plan(key, domain_key, &domain_module) {
            return None;
        }
        let Some(render) =
            self.tessellation_render_key(key, domain_key, bindings, pixel_shader, state)
        else {
            self.refuse_tessellation_once(
                "tess-attachments",
                "a tessellated draw with no colour attachment WIE can render to",
            );
            return None;
        };
        if !self.ensure_domain_kernels(domain_key, &render, pixel_shader, state) {
            return None;
        }
        let Some(domain_points) = point_buffer(self.device.as_ref(), &points) else {
            self.refuse_tessellation_once(
                "tess-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        let Some(index_buffer) = index_buffer(self.device.as_ref(), &indices) else {
            self.refuse_tessellation_once(
                "tess-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        let Some(domain_rows) = zeroed(self.device.as_ref(), words_to_bytes(domain_words)) else {
            self.refuse_tessellation_once(
                "tess-rows",
                "a pre-pass buffer Metal would not allocate",
            );
            return None;
        };
        let topology = self.tessellation_topology(key)?;

        Some(TessellationDraw {
            key,
            domain_key,
            vertex_rows: Arc::new(vertex_rows),
            control_rows: Arc::new(control_rows),
            patch_rows: Arc::new(patch_rows),
            domain_points: Arc::new(domain_points),
            domain_rows: Arc::new(domain_rows),
            indices: Arc::new(index_buffer),
            patch_count,
            vertex_count: u32::try_from(points.len()).unwrap_or(0),
            index_count: u32::try_from(indices.len()).unwrap_or(0),
            topology,
            render,
        })
    }

    /// Record the domain dispatch and then the draw that consumes its output.
    pub(super) fn draw_tessellation<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        draw: &TessellationDraw,
        bindings: &Bindings,
        state: &'a D3d11State,
        presentation: &mut Presentation,
    ) -> Result<(), String> {
        let (Some(plan), Some(stage), Some(kernel)) = (
            self.tessellation_plans.get(&draw.key),
            self.tessellation_domain_plans.get(&draw.domain_key),
            self.tessellation_compute.get(&draw.domain_key),
        ) else {
            return Ok(());
        };
        // The dispatch cannot be recorded inside a render pass.
        let mut open = pass.take();
        end_pass(&mut open);
        let thread_group = hull::THREAD_GROUP;

        let mut encoder = command_buffer
            .compute_encoder()
            .map_err(|error| format!("domain encoder: {error}"))?;
        encoder.set_pipeline(kernel);
        self.bind_kernel_stage(
            &mut encoder,
            (
                &bindings.domain.constant_buffers,
                &bindings.domain.constant_offsets,
            ),
            &bindings.domain.shader_resources,
            &bindings.domain.samplers,
            state,
            &stage.shader,
        )?;
        let (control_register, _) = plan.control_points();
        let control = if plan.has_control_point_phase {
            &draw.control_rows
        } else {
            &draw.vertex_rows
        };
        bind_rows(
            &mut encoder,
            &stage.shader,
            &[
                (control_register, control),
                (hull::PATCH_ROWS, &draw.patch_rows),
                (hull::DOMAIN_POINTS, &draw.domain_points),
                (hull::DOMAIN_ROWS, &draw.domain_rows),
            ],
        )?;
        encoder
            .dispatch_threadgroups(groups(draw.vertex_count, thread_group), tuple(thread_group))
            .map_err(|error| format!("domain dispatch: {error}"))?;
        encoder.end();

        let Some(pipeline) = self.tessellation_render.get(&draw.render) else {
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
            .map_err(|error| format!("bind tessellation pipeline: {error}"))?;
        if !self.bind_states(encoder, bindings, state)? {
            return Ok(());
        }
        encoder
            .set_vertex_buffer(ROW_BUFFER_SLOT, &draw.domain_rows, 0)
            .map_err(|error| format!("bind tessellated rows: {error}"))?;
        self.bind_stage(encoder, bindings, state, 1)?;
        encoder
            .draw_indexed_primitives_scan(
                primitive(draw.topology),
                draw.index_count,
                IndexType::U32,
                &draw.indices,
                0,
                1,
                0,
                0,
            )
            .map_err(|error| format!("tessellation draw: {error}"))?;
        Ok(())
    }

    /// The row counts of a shader triple, refusing by name when it cannot be
    /// lowered.
    fn tessellation_rows(
        &mut self,
        vertex: &ShaderModule,
        hull_module: &ShaderModule,
        domain_module: &ShaderModule,
    ) -> Option<Rows> {
        match hull::rows(vertex, hull_module, domain_module) {
            Ok(rows) => Some(rows),
            Err(error) => {
                self.refuse_tessellation_once("tess-rows", &format!("{error}"));
                None
            }
        }
    }

    /// The word bucket the control-point half's kernels are declared with.
    fn tessellation_words(&mut self, rows: &Rows, patches: u32) -> Option<u32> {
        let words = |count: u32, per_unit: u32| {
            patches
                .saturating_mul(count.max(1))
                .saturating_mul(per_unit)
                .saturating_mul(4)
        };
        let needed = words(rows.input_control_points, rows.input)
            .max(words(rows.input_control_points, rows.vertex))
            .max(words(rows.output_control_points, rows.control))
            .max(words(1, rows.patch))
            .max(4);
        if needed > MAX_PREPASS_WORDS {
            self.refuse_tessellation_once(
                "tess-words",
                "a tessellated draw with more control points than the pre-pass buffers hold",
            );
            return None;
        }
        Some(
            needed
                .next_power_of_two()
                .clamp(MIN_PREPASS_WORDS, MAX_PREPASS_WORDS),
        )
    }

    /// The lowered control-point half, created on first use.
    fn ensure_tessellation_plan(
        &mut self,
        key: TessellationKey,
        vertex: &ShaderModule,
        hull_module: &ShaderModule,
        rows: &Rows,
    ) -> bool {
        if self.tessellation_plans.contains_key(&key) {
            return true;
        }
        let options = TranslateOptions::default();
        match hull::prefix(vertex, hull_module, rows, key.words, &options) {
            Ok(plan) => {
                self.tessellation_plans.insert(key, plan);
                true
            }
            Err(error) => {
                self.refuse_tessellation_once("tess-plan", &format!("{error}"));
                false
            }
        }
    }

    /// The four compute kernels of the control-point half, created on first use.
    fn ensure_hull_kernels(&mut self, key: TessellationKey) -> bool {
        if self.tessellation_kernels.contains_key(&key) {
            return true;
        }
        let built = self.compile_hull_kernels(key);
        match built {
            Ok(kernels) => {
                let compiled = 1
                    + usize::from(kernels.control_point.is_some())
                    + kernels.forks.len()
                    + usize::from(kernels.join.is_some());
                for _ in 0..compiled {
                    stats::add_pipeline();
                }
                self.tessellation_kernels.insert(key, kernels);
                true
            }
            Err(error) => {
                self.refuse_tessellation_once("tess-kernels", &error);
                false
            }
        }
    }

    /// Compile every kernel of the control-point half.
    fn compile_hull_kernels(&self, key: TessellationKey) -> Result<HullKernels, String> {
        let Some(plan) = self.tessellation_plans.get(&key) else {
            return Err("the control-point plan is missing".to_string());
        };
        let device = self.device.as_ref();
        let vertex = compile_kernel(device, &plan.vertex)?;
        let control_point = plan
            .control_point
            .as_ref()
            .map(|program| compile_kernel(device, program))
            .transpose()?;
        let mut forks = Vec::with_capacity(plan.forks.len());
        for program in &plan.forks {
            forks.push(compile_kernel(device, program)?);
        }
        let join = plan
            .join
            .as_ref()
            .map(|program| compile_kernel(device, program))
            .transpose()?;
        Ok(HullKernels {
            vertex,
            control_point,
            forks,
            join,
        })
    }

    /// Assemble the draw's patch stream into the rows the vertex kernel reads.
    fn assemble_patch_inputs(
        &self,
        key: TessellationKey,
        bindings: &Bindings,
        args: DrawArgs,
        vertex_count: u32,
        bytes: usize,
        state: &D3d11State,
    ) -> Option<Buffer> {
        let plan = self.tessellation_plans.get(&key)?;
        let rows = usize::try_from(plan.input_rows).ok()?;
        let inputs: Vec<(u32, &str, u32)> = plan
            .vertex_inputs
            .iter()
            .map(|(register, semantic, index)| (*register, semantic.as_str(), *index))
            .collect();
        self.assemble_input_rows(bindings, args, vertex_count, rows, &inputs, bytes, state)
    }

    /// Dispatch the four pre-tessellator kernels and wait for them.
    ///
    /// This is the emulation's one synchronisation point: the tess factors are
    /// shader outputs the CPU's tessellator has to read, so the command buffer
    /// that produced them is committed and waited on here, before the frame's own
    /// command buffer is even built.
    #[expect(
        clippy::too_many_arguments,
        reason = "one buffer per stage boundary, all named at the call site"
    )]
    fn run_hull_phases(
        &self,
        key: TessellationKey,
        bindings: &Bindings,
        state: &D3d11State,
        input: &Buffer,
        vertex_rows: &Buffer,
        control_rows: &Buffer,
        patch_rows: &Buffer,
        patch_count: u32,
    ) -> bool {
        let (Some(plan), Some(kernels)) = (
            self.tessellation_plans.get(&key),
            self.tessellation_kernels.get(&key),
        ) else {
            return false;
        };
        let Ok(command_buffer) = self.device.queue().command_buffer() else {
            return false;
        };
        let inputs = plan.input_control_points.saturating_mul(patch_count);
        let points = plan.output_control_points.saturating_mul(patch_count);

        // ── pass 1: the vertex stage, once per input control point ──────────
        if dispatch(
            &command_buffer,
            &kernels.vertex,
            self,
            (
                (&bindings.constant_buffers[0], &bindings.constant_offsets[0]),
                &bindings.shader_resources[0],
                &bindings.samplers[0],
            ),
            state,
            &plan.vertex,
            &[
                (hull::VERTEX_INPUTS, input),
                (hull::VERTEX_ROWS, vertex_rows),
            ],
            inputs,
        )
        .is_err()
        {
            return false;
        }
        let hull_stage: KernelStage<'_> = (
            (
                &bindings.hull.constant_buffers,
                &bindings.hull.constant_offsets,
            ),
            &bindings.hull.shader_resources,
            &bindings.hull.samplers,
        );
        // ── pass 2: the control-point phase, once per output control point ──
        if let Some(kernel) = kernels.control_point.as_ref() {
            let Some(program) = plan.control_point.as_ref() else {
                return false;
            };
            if dispatch(
                &command_buffer,
                kernel,
                self,
                hull_stage,
                state,
                program,
                &[
                    (hull::VERTEX_ROWS, vertex_rows),
                    (hull::CONTROL_ROWS, control_rows),
                ],
                points,
            )
            .is_err()
            {
                return false;
            }
        }
        // ── pass 3: one fork phase per patch per declared instance ──────────
        for ((kernel, program), &instances) in kernels
            .forks
            .iter()
            .zip(plan.forks.iter())
            .zip(plan.fork_instances.iter())
        {
            if dispatch(
                &command_buffer,
                kernel,
                self,
                hull_stage,
                state,
                program,
                &[
                    (hull::VERTEX_ROWS, vertex_rows),
                    (hull::CONTROL_ROWS, control_rows),
                    (hull::PATCH_ROWS, patch_rows),
                ],
                patch_count.saturating_mul(instances.max(1)),
            )
            .is_err()
            {
                return false;
            }
        }
        // ── pass 4: the join phase, once per patch ──────────────────────────
        if let (Some(kernel), Some(program)) = (kernels.join.as_ref(), plan.join.as_ref())
            && dispatch(
                &command_buffer,
                kernel,
                self,
                hull_stage,
                state,
                program,
                &[
                    (hull::VERTEX_ROWS, vertex_rows),
                    (hull::CONTROL_ROWS, control_rows),
                    (hull::PATCH_ROWS, patch_rows),
                ],
                patch_count,
            )
            .is_err()
        {
            return false;
        }
        let committed = command_buffer.commit();
        stats::add_command_buffer();
        let status = committed.wait_until_completed();
        if !status.is_terminal() || committed.error().is_some() {
            return false;
        }
        true
    }

    /// Read each patch's tess factors back and turn them into requests.
    fn patch_factors(
        &self,
        key: TessellationKey,
        patch_rows: &Buffer,
        patch_count: u32,
    ) -> Option<Vec<Request>> {
        let plan = self.tessellation_plans.get(&key)?;
        let rows = usize::try_from(plan.patch_rows).ok()?;
        let patches = usize::try_from(patch_count).ok()?;
        let mut bytes = vec![0_u8; patches.checked_mul(rows)?.checked_mul(16)?];
        patch_rows.read_bytes(0, &mut bytes).ok()?;
        let word = |patch: usize, register: u32, lane: u8| -> Option<u32> {
            let index = patch
                .checked_mul(rows)?
                .checked_add(usize::try_from(register).ok()?)?
                .checked_mul(4)?
                .checked_add(usize::from(lane))?;
            let start = index.checked_mul(4)?;
            Some(u32::from_le_bytes(
                bytes.get(start..start.checked_add(4)?)?.try_into().ok()?,
            ))
        };
        let mut requests = Vec::with_capacity(patches);
        for patch in 0..patches {
            let mut edges = [0.0_f32; 4];
            for (ordinal, slot) in plan.edge_factors.iter().enumerate() {
                let Some(slot) = slot else {
                    return None;
                };
                let bits = word(patch, slot.register, slot.lane)?;
                *edges.get_mut(ordinal)? = f32::from_bits(bits);
            }
            let mut inside = [0.0_f32; 2];
            for (ordinal, slot) in plan.inside_factors.iter().enumerate() {
                let Some(slot) = slot else {
                    return None;
                };
                let bits = word(patch, slot.register, slot.lane)?;
                *inside.get_mut(ordinal)? = f32::from_bits(bits);
            }
            requests.push(Request {
                domain: plan.domain,
                partitioning: plan.partitioning,
                output: plan.output_primitive,
                max_factor: plan.max_tess_factor,
                edges,
                inside,
            });
        }
        Some(requests)
    }

    /// Tessellate every patch, appending its points and index list.
    ///
    /// Returns `None` when every patch was culled by its tess factors, which
    /// D3D11 defines as a draw with no geometry.
    fn tessellate(
        &self,
        key: TessellationKey,
        requests: &[Request],
    ) -> Option<(Vec<[f32; 4]>, Vec<u32>)> {
        self.tessellation_plans.get(&key)?;
        let mut points: Vec<[f32; 4]> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        for (patch, request) in requests.iter().enumerate() {
            let patch_index = u32::try_from(patch).ok()?;
            let Some(tessellated) = tessellator::tessellate(request) else {
                continue;
            };
            let base = u32::try_from(points.len()).ok()?;
            for point in &tessellated.points {
                points.push([point[0], point[1], point[2], f32::from_bits(patch_index)]);
            }
            for index in tessellated.indices {
                indices.push(base.checked_add(index)?);
            }
        }
        (!points.is_empty() && !indices.is_empty()).then_some((points, indices))
    }

    /// The lowered domain stage, created on first use.
    fn ensure_domain_plan(
        &mut self,
        key: TessellationKey,
        domain_key: TessellationKey,
        domain: &ShaderModule,
    ) -> bool {
        if self.tessellation_domain_plans.contains_key(&domain_key) {
            return true;
        }
        let options = TranslateOptions::default();
        let built = match self.tessellation_plans.get(&key) {
            Some(prefix) => hull::domain_stage(prefix, domain, domain_key.words, &options),
            None => return false,
        };
        match built {
            Ok(stage) => {
                self.tessellation_domain_plans.insert(domain_key, stage);
                true
            }
            Err(error) => {
                self.refuse_tessellation_once("tess-domain-plan", &format!("{error}"));
                false
            }
        }
    }

    /// The domain kernel and the pass-through pipeline, created on first use.
    fn ensure_domain_kernels(
        &mut self,
        domain_key: TessellationKey,
        render: &PipelineKey,
        pixel_shader: u64,
        state: &D3d11State,
    ) -> bool {
        if self.tessellation_compute.contains_key(&domain_key)
            && self.tessellation_render.contains_key(render)
        {
            return true;
        }
        let built = {
            let (Some(stage), Some(pixel_program)) = (
                self.tessellation_domain_plans.get(&domain_key),
                state
                    .shader(pixel_shader)
                    .and_then(|record| record.program.as_ref()),
            ) else {
                self.refuse_tessellation_once(
                    "tess-domain-render",
                    "a tessellated draw whose pixel shader was refused",
                );
                return false;
            };
            compile_kernel(self.device.as_ref(), &stage.shader).and_then(|kernel| {
                compile_pass_through(
                    self.device.as_ref(),
                    &stage.passthrough,
                    stage.rows,
                    pixel_program,
                    render,
                )
                .map(|pipeline| (kernel, pipeline))
            })
        };
        match built {
            Ok((kernel, pipeline)) => {
                stats::add_pipeline();
                stats::add_pipeline();
                self.tessellation_compute.insert(domain_key, kernel);
                self.tessellation_render.insert(render.clone(), pipeline);
                true
            }
            Err(error) => {
                self.refuse_tessellation_once("tess-domain-kernels", &error);
                false
            }
        }
    }

    /// The pipeline key the tessellated vertices are drawn with.
    fn tessellation_render_key(
        &self,
        key: TessellationKey,
        domain_key: TessellationKey,
        bindings: &Bindings,
        pixel_shader: u64,
        state: &D3d11State,
    ) -> Option<PipelineKey> {
        let stage = self.tessellation_domain_plans.get(&domain_key)?;
        let topology = self.tessellation_topology(key)?;
        Some(PipelineKey {
            // The hull shader object stands in for the vertex shader: the
            // pass-through stage is not the guest's vertex shader, so two draws
            // with one pixel shader and different hull shaders are different
            // pipelines.
            vertex_shader: domain_key.hull_shader,
            pixel_shader,
            input_layout: 0,
            attachments: self.attachments(bindings, state)?,
            blend: blend_state(bindings, state),
            topology: topology_class(topology),
            strides: vec![(ROW_BUFFER_SLOT, stage.rows.saturating_mul(16))],
        })
    }

    /// The `D3D11_PRIMITIVE_TOPOLOGY` the tessellated vertices are drawn with.
    fn tessellation_topology(&self, key: TessellationKey) -> Option<u32> {
        self.tessellation_plans
            .get(&key)
            .map(|plan| plan.output_primitive.draw_topology())
    }

    /// Log a tessellation refusal once, by name.
    pub(super) fn refuse_tessellation_once(&mut self, reason: &'static str, what: &str) {
        if self.tessellation_refusals.insert(reason) {
            tracing::warn!(
                target: "wiegui",
                reason,
                what,
                "D3D11 tessellated draw refused: the draw is a no-op"
            );
        }
    }
}

/// The domain kernel's word bucket: the largest of its four buffers, bucketed.
fn domain_words(points: usize, indices: usize, rows: &Rows) -> Option<u32> {
    let points = u32::try_from(points).ok()?;
    let indices = u32::try_from(indices).ok()?;
    let needed = points
        .saturating_mul(4)
        .max(points.saturating_mul(rows.domain.max(1)).saturating_mul(4))
        .max(indices)
        .max(4);
    (needed <= MAX_PREPASS_WORDS).then(|| {
        needed
            .next_power_of_two()
            .clamp(MIN_PREPASS_WORDS, MAX_PREPASS_WORDS)
    })
}

/// The byte length of a `words`-word buffer.
fn words_to_bytes(words: u32) -> usize {
    usize::try_from(words).unwrap_or(0).saturating_mul(4)
}

/// Bind every row buffer of a kernel that it declares.
///
/// A kernel binds only the registers it reads, so one kernel's list omits the
/// buffers another stage owns; the slot lookup is what skips them.
fn bind_rows(
    encoder: &mut ComputeEncoder<'_>,
    program: &TranslatedShader,
    rows: &[(u32, &Arc<Buffer>)],
) -> Result<(), String> {
    for (register, buffer) in rows {
        let Some(slot) = HullPrefix::slot(program, *register) else {
            continue;
        };
        encoder
            .set_buffer(slot, buffer, 0)
            .map_err(|error| format!("bind row buffer u{register}: {error}"))?;
    }
    Ok(())
}

/// One kernel's dispatch, with its stage's bindings and row buffers.
#[expect(
    clippy::too_many_arguments,
    reason = "the arguments name the dispatch, its stage bindings and its rows"
)]
fn dispatch(
    command_buffer: &CommandBuffer,
    kernel: &ComputePipeline,
    renderer: &Renderer,
    stage: KernelStage<'_>,
    state: &D3d11State,
    program: &TranslatedShader,
    rows: &[(u32, &Buffer)],
    count: u32,
) -> Result<(), String> {
    if count == 0 {
        return Ok(());
    }
    let thread_group = hull::THREAD_GROUP;
    let mut encoder = command_buffer
        .compute_encoder()
        .map_err(|error| format!("tessellation encoder: {error}"))?;
    encoder.set_pipeline(kernel);
    renderer.bind_kernel_stage(&mut encoder, stage.0, stage.1, stage.2, state, program)?;
    for (register, buffer) in rows {
        let Some(slot) = HullPrefix::slot(program, *register) else {
            continue;
        };
        encoder
            .set_buffer(slot, buffer, 0)
            .map_err(|error| format!("bind row buffer u{register}: {error}"))?;
    }
    encoder
        .dispatch_threadgroups(groups(count, thread_group), tuple(thread_group))
        .map_err(|error| format!("tessellation dispatch: {error}"))?;
    encoder.end();
    Ok(())
}

/// The tessellated vertices as `(u, v, w, patch)` rows.
fn point_buffer(device: &GpuDevice, points: &[[f32; 4]]) -> Option<Buffer> {
    let mut bytes = Vec::with_capacity(points.len().checked_mul(16)?);
    for point in points {
        for lane in point {
            bytes.extend_from_slice(&lane.to_le_bytes());
        }
    }
    if bytes.is_empty() {
        bytes.resize(16, 0);
    }
    Buffer::with_data(device.device(), &bytes, BufferStorage::Shared).ok()
}

/// The index list, as 32-bit words.
fn index_buffer(device: &GpuDevice, indices: &[u32]) -> Option<Buffer> {
    let mut bytes = Vec::with_capacity(indices.len().checked_mul(4)?);
    for index in indices {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    if bytes.is_empty() {
        bytes.resize(4, 0);
    }
    Buffer::with_data(device.device(), &bytes, BufferStorage::Shared).ok()
}
