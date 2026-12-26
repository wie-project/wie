//! Tessellation without a tessellation stage: the hull and domain shaders as
//! compute kernels, with the fixed-function tessellator between them.
//!
//! # Why a pre-pass
//!
//! A Metal post-tessellation vertex function needs a `[[patch]]` attribute that
//! Naga's MSL backend cannot emit, so there is no way to hand this stack's
//! tessellation to the GPU. What tessellation *is* maps onto compute cleanly —
//! the same shape [`super::geometry`] uses for the geometry stage — so a draw
//! through a hull/domain pair becomes a chain of dispatches and one draw:
//!
//! ```text
//!   pass 1 (compute)  vertex shader, once per (patch, input control point)
//!   pass 2 (compute)  hs_control_point_phase, once per output control point
//!   pass 3 (compute)  one `hs_fork_phase` per patch per declared instance
//!   pass 4 (compute)  hs_join_phase, once per patch
//!   ---- CPU: read the tess factors back, tessellate (super::tessellator) ----
//!   pass 5 (compute)  domain shader, once per tessellated vertex
//!   pass 6 (render)   pass-through vertex stage -> the bound pixel shader
//! ```
//!
//! Phase 2 is skipped when the shader has no control-point phase, which is what
//! the compiler emits for a hull shader that passes its control points through:
//! the vertex stage's rows then serve as the hull's output control points
//! directly.
//!
//! # The row layout
//!
//! Every value crossing a stage boundary is one 16-byte row of four bit
//! patterns, exactly as in the geometry pre-pass: row `n` of a control point
//! holds register `n`. A patch is a *run* of rows, so a control point's row in a
//! buffer is `patch * control_points + index`, which is what makes one dispatch
//! cover every patch of a draw.
//!
//! # The tess factors travel through a buffer, not a signature
//!
//! The factors are ordinary patch-constant outputs; the pre-pass reads the rows
//! they landed in back to the CPU once per patch batch, because the tessellator
//! is CPU code ([`super::tessellator`], and why it is there). That read-back is
//! the one synchronisation point of the emulation.
//!
//! # What is not lowered
//!
//! Anything whose answer would differ from the guest's is refused by name in
//! [`ShaderError`]: a hull shader without `hs_decls`, a domain shader whose
//! control point count disagrees with the hull's, an output primitive the domain
//! does not define (§11.7.15), a missing `SV_TessFactor`, a stage with its own
//! UAVs (the pre-pass owns the `u#` registers it uses for the rows), and a
//! patch-constant phase that writes output control points.

use super::geometry::{
    ROW_WORDS, add, flat_column, flat_row, invocation, mul, owned_uav, pass_through, read_row,
    row_word, splat_first, store_row, vertex_kernel, zero_registers,
};
use super::ir::{
    ComputeBuiltins, Dest, HullLayout, IrExpr, IrStmt, LANES, PatchConstant, ShaderModule,
    ThreadSpace,
};
use super::tessellator::{Domain, OutputPrimitive, Partitioning};
use super::{
    ShaderError, ShaderStage, SignatureParam, SignatureSlot, TranslateOptions, TranslatedShader,
    to_naga,
};

/// The `u#` register the vertex stream's assembled inputs arrive in.
pub(crate) const VERTEX_INPUTS: u32 = 0;
/// The `u#` register the vertex stage writes, and every later stage reads as
/// `vicp`.
pub(crate) const VERTEX_ROWS: u32 = 1;
/// The `u#` register the control-point phase writes, and the patch-constant and
/// domain phases read as `vocp`.
pub(crate) const CONTROL_ROWS: u32 = 2;
/// The `u#` register the patch-constant phases write, and the domain stage reads
/// as `vpc`.
pub(crate) const PATCH_ROWS: u32 = 3;
/// The `u#` register the tessellator's domain locations arrive in.
pub(crate) const DOMAIN_POINTS: u32 = 4;
/// The `u#` register the domain stage writes its vertex rows to.
pub(crate) const DOMAIN_ROWS: u32 = 5;

/// Threads per threadgroup in every kernel: one thread per input, so a dispatch
/// is `ceil(inputs / 64)` groups and a kernel reads its index from
/// `SV_DispatchThreadID`.
pub(crate) const THREAD_GROUP: [u32; 3] = [64, 1, 1];

/// Where one tess factor lives in the patch-constant rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FactorSlot {
    /// The `o#` register the value was written to.
    pub(crate) register: u32,
    /// The lane of that register, 0 being `.x`.
    pub(crate) lane: u8,
}

/// The four programs a patch's control points and tess factors come from, and
/// the layout that binds them.
///
/// This is the half of a tessellated draw whose buffers are sized by the *draw*
/// alone (control points and patches, not tessellated vertices), so it can be
/// lowered before the tess factors are known. The domain stage is lowered
/// separately, once the tessellator has said how many vertices there are
/// ([`domain_stage`]).
#[derive(Debug, Clone)]
pub(crate) struct HullPrefix {
    /// Pass 1: the vertex shader, once per input control point.
    pub(crate) vertex: TranslatedShader,
    /// Pass 2: the hull control-point phase, once per output control point. The
    /// vertex stage stands in for it when the shader has no such phase.
    pub(crate) control_point: Option<TranslatedShader>,
    /// Pass 3: the fork phases, each once per patch per declared instance.
    pub(crate) forks: Vec<TranslatedShader>,
    /// The declared instance count of each fork phase, parallel to `forks`.
    pub(crate) fork_instances: Vec<u32>,
    /// Pass 4: the join phase, once per patch.
    pub(crate) join: Option<TranslatedShader>,
    /// The tessellator domain the hull shader declared.
    pub(crate) domain: Domain,
    pub(crate) partitioning: Partitioning,
    pub(crate) output_primitive: OutputPrimitive,
    pub(crate) max_tess_factor: f32,
    /// Control points per patch in and out.
    pub(crate) input_control_points: u32,
    pub(crate) output_control_points: u32,
    /// Rows per control point in the vertex stage's output buffer.
    pub(crate) vertex_rows: u32,
    /// Rows per control point in the control-point buffer.
    pub(crate) control_rows: u32,
    /// Rows per patch in the patch-constant buffer.
    pub(crate) patch_rows: u32,
    /// Rows per vertex in the assembled-inputs buffer.
    pub(crate) input_rows: u32,
    /// The vertex stage's declared inputs, as `(register, semantic, index)`.
    pub(crate) vertex_inputs: Vec<(u32, String, u32)>,
    /// Where each edge tess factor is, in the domain's own edge order.
    pub(crate) edge_factors: Vec<Option<FactorSlot>>,
    /// Where each inside tess factor is.
    pub(crate) inside_factors: Vec<Option<FactorSlot>>,
    /// Whether the control-point phase exists, and therefore which buffer holds
    /// the hull's output control points.
    pub(crate) has_control_point_phase: bool,
}

impl HullPrefix {
    /// The buffer its control points are read from, and the rows per control
    /// point in it: the control-point phase's output when the shader has that
    /// phase, the vertex stage's otherwise.
    pub(crate) const fn control_points(&self) -> (u32, u32) {
        if self.has_control_point_phase {
            (CONTROL_ROWS, self.control_rows)
        } else {
            (VERTEX_ROWS, self.vertex_rows)
        }
    }

    /// The Metal buffer slot a kernel binds `register` to.
    pub(crate) fn slot(program: &TranslatedShader, register: u32) -> Option<u32> {
        program.bindings.uav_buffer(register, 0)
    }
}

/// The domain stage as a compute kernel: one invocation per tessellated vertex.
#[derive(Debug, Clone)]
pub(crate) struct DomainStage {
    /// Pass 5: the domain shader, once per tessellated vertex.
    pub(crate) shader: TranslatedShader,
    /// Pass 6: the pass-through vertex stage of the final draw.
    pub(crate) passthrough: TranslatedShader,
    /// Rows per tessellated vertex.
    pub(crate) rows: u32,
}

/// The highest register a signature declares, plus one, or `1` for an empty one.
fn highest_register(params: &[SignatureParam]) -> u32 {
    params
        .iter()
        .map(|param| param.register)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// The highest output register a phase body writes, dynamic writes excluded.
fn highest_written(body: &[IrStmt]) -> Option<u32> {
    fn walk(statements: &[IrStmt], out: &mut Option<u32>) {
        for statement in statements {
            match statement {
                IrStmt::Write {
                    dest: Dest::Output(register),
                    ..
                } => *out = Some(out.map_or(*register, |seen: u32| seen.max(*register))),
                IrStmt::If {
                    then_body,
                    else_body,
                    ..
                } => {
                    walk(then_body, out);
                    walk(else_body, out);
                }
                IrStmt::Loop { body } => walk(body, out),
                IrStmt::Switch { cases, .. } => {
                    for case in cases {
                        walk(&case.body, out);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = None;
    walk(body, &mut out);
    out
}

/// Whether a phase body writes an output register it computes.
fn writes_dynamic_output(body: &[IrStmt]) -> bool {
    fn walk(statements: &[IrStmt]) -> bool {
        statements.iter().any(|statement| match statement {
            IrStmt::Write {
                dest: Dest::OutputIndexed { .. },
                ..
            } => true,
            IrStmt::If {
                then_body,
                else_body,
                ..
            } => walk(then_body) || walk(else_body),
            IrStmt::Loop { body } => walk(body),
            IrStmt::Switch { cases, .. } => cases.iter().any(|case| walk(&case.body)),
            _ => false,
        })
    }
    walk(body)
}

/// Every register file a phase reads, resolved to the buffer and row it lives in.
#[derive(Clone)]
struct Registers {
    input_control_points: u32,
    output_control_points: u32,
    patch_constants: u32,
    domain_points: u32,
    input_rows: u32,
    output_rows: u32,
    patch_rows: u32,
    input_control_point_count: u32,
    output_control_point_count: u32,
    /// The patch this invocation belongs to.
    patch: IrExpr,
    /// `vOutputControlPointID`.
    control_point: IrExpr,
    /// `vForkInstanceID`.
    instance: IrExpr,
    /// The tessellated vertex a domain invocation evaluates.
    vertex: IrExpr,
}

impl Registers {
    /// The row of `vertex`'s control point within `patch`.
    fn control_point_row(&self, vertex: &IrExpr, patch_count: u32) -> IrExpr {
        let index = add(
            mul(self.patch.clone(), const_u32(patch_count)),
            vertex.clone(),
        );
        splat_first(index)
    }
}

/// A four-lane `u32` literal.
fn const_u32(value: u32) -> IrExpr {
    IrExpr::Uint([value; LANES])
}

/// Where a phase's output writes land.
struct Sink {
    /// The buffer the rows land in.
    buffer: u32,
    /// When `Some`, static `o#` writes accumulate in temps starting at this
    /// register and are flushed by the epilogue. When `None` (patch-constant
    /// phases), static `o#` writes store directly to `buffer` with their write
    /// mask so multiple phases and fork instances do not clobber each other.
    registers: Option<u32>,
    /// The register a computed write is added to.
    base: u32,
}

/// Lower one phase body onto a kernel's sinks.
fn statements(
    source: &[IrStmt],
    registers: &Registers,
    sink: &Sink,
    epilogue: &[IrStmt],
) -> Result<Vec<IrStmt>, ShaderError> {
    let mut out = Vec::with_capacity(source.len());
    // A trailing `ret` is the phase's normal end, which the kernel reaches
    // anyway; dropping it keeps the epilogue from running twice.
    let body = match source {
        [head @ .., IrStmt::Return] => head,
        other => other,
    };
    for statement in body {
        lower_statement(statement, registers, sink, epilogue, &mut out)?;
    }
    Ok(out)
}

fn lower_statement(
    statement: &IrStmt,
    registers: &Registers,
    sink: &Sink,
    epilogue: &[IrStmt],
    out: &mut Vec<IrStmt>,
) -> Result<(), ShaderError> {
    match statement {
        IrStmt::Write { dest, mask, value } => {
            let value = lower_value(value, registers)?;
            match dest {
                Dest::Output(register) => match sink.registers {
                    Some(base) => out.push(IrStmt::Write {
                        dest: Dest::Temp(base.saturating_add(*register)),
                        mask: *mask,
                        value,
                    }),
                    None => out.push(IrStmt::StoreBuffer {
                        register: sink.buffer,
                        word: row_word(
                            splat_first(registers.patch.clone()),
                            registers.patch_rows,
                            *register,
                        ),
                        mask: *mask,
                        value,
                    }),
                },
                // A computed output register is stored directly into the
                // current patch's slice of the patch-constant buffer.
                Dest::OutputIndexed { base, index } => {
                    let index = lower_value(index, registers)?;
                    let offset = add(const_u32(sink.base.saturating_add(*base)), index);
                    let row = add(
                        mul(
                            splat_first(registers.patch.clone()),
                            const_u32(registers.patch_rows),
                        ),
                        offset,
                    );
                    out.push(IrStmt::StoreBuffer {
                        register: sink.buffer,
                        word: mul(row, const_u32(ROW_WORDS)),
                        mask: *mask,
                        value,
                    });
                }
                Dest::IndexableTemp { .. } => {
                    return Err(ShaderError::Unsupported {
                        what: "an `x#` register in a tessellation shader".to_string(),
                    });
                }
                Dest::Temp(register) => out.push(IrStmt::Write {
                    dest: Dest::Temp(*register),
                    mask: *mask,
                    value,
                }),
            }
        }
        IrStmt::If {
            test,
            then_body,
            else_body,
        } => out.push(IrStmt::If {
            test: super::ir::Condition {
                value: lower_value(&test.value, registers)?,
                nonzero: test.nonzero,
            },
            then_body: statements(then_body, registers, sink, epilogue)?,
            else_body: statements(else_body, registers, sink, epilogue)?,
        }),
        IrStmt::Loop { body } => out.push(IrStmt::Loop {
            body: statements(body, registers, sink, epilogue)?,
        }),
        IrStmt::Switch { selector, cases } => {
            let mut lowered = Vec::with_capacity(cases.len());
            for case in cases {
                lowered.push(super::ir::SwitchCase {
                    value: case.value,
                    body: statements(&case.body, registers, sink, epilogue)?,
                });
            }
            out.push(IrStmt::Switch {
                selector: lower_value(selector, registers)?,
                cases: lowered,
            });
        }
        IrStmt::Atomic {
            register,
            word,
            op,
            value,
            compare,
            result,
        } => {
            let result = result.as_ref().map(|(dest, mask)| (dest.clone(), *mask));
            out.push(IrStmt::Atomic {
                register: *register,
                word: lower_value(word, registers)?,
                op: *op,
                value: lower_value(value, registers)?,
                compare: match compare {
                    Some(compare) => Some(lower_value(compare, registers)?),
                    None => None,
                },
                result,
            });
        }
        IrStmt::StoreTexture {
            register,
            coord,
            mask,
            value,
        } => out.push(IrStmt::StoreTexture {
            register: *register,
            coord: lower_value(coord, registers)?,
            mask: *mask,
            value: lower_value(value, registers)?,
        }),
        IrStmt::StoreBuffer {
            register,
            word,
            mask,
            value,
        } => out.push(IrStmt::StoreBuffer {
            register: *register,
            word: lower_value(word, registers)?,
            mask: *mask,
            value: lower_value(value, registers)?,
        }),
        IrStmt::Return => {
            out.extend_from_slice(epilogue);
            out.push(IrStmt::Return);
        }
        IrStmt::Break
        | IrStmt::Continue
        | IrStmt::Discard
        | IrStmt::Barrier
        | IrStmt::Emit
        | IrStmt::Cut => {
            // `emit`/`cut` are geometry-stage statements; a hull phase has no
            // use for them, and a shader that reached one was not a hull shader.
            if matches!(statement, IrStmt::Emit | IrStmt::Cut) {
                return Err(ShaderError::Unsupported {
                    what: "`emit`/`cut` in a tessellation phase".to_string(),
                });
            }
            out.push(statement.clone());
        }
    }
    Ok(())
}

/// Rewrite every hull or domain register read in `value`.
fn lower_value(value: &IrExpr, registers: &Registers) -> Result<IrExpr, ShaderError> {
    Ok(match value {
        IrExpr::InputControlPoint { vertex, register } => {
            let row = registers.control_point_row(vertex, registers.input_control_point_count);
            read_row(
                registers.input_control_points,
                row,
                registers.input_rows,
                *register,
            )
        }
        IrExpr::OutputControlPoint { vertex, register } => {
            let row = registers.control_point_row(vertex, registers.output_control_point_count);
            read_row(
                registers.output_control_points,
                row,
                registers.output_rows,
                *register,
            )
        }
        IrExpr::PatchConstant { register } => {
            let row = splat_first(registers.patch.clone());
            read_row(
                registers.patch_constants,
                row,
                registers.patch_rows,
                *register,
            )
        }
        IrExpr::DomainPoint => {
            // One row per tessellated vertex: `(u, v, w, patch index)`.
            read_row(
                registers.domain_points,
                splat_first(registers.vertex.clone()),
                1,
                0,
            )
        }
        IrExpr::ControlPointId => registers.control_point.clone(),
        IrExpr::PhaseInstance { fork } => {
            if *fork {
                registers.instance.clone()
            } else {
                const_u32(0)
            }
        }
        IrExpr::Swizzle { value, lanes } => IrExpr::Swizzle {
            value: Box::new(lower_value(value, registers)?),
            lanes: *lanes,
        },
        IrExpr::Unary { op, value } => IrExpr::Unary {
            op: *op,
            value: Box::new(lower_value(value, registers)?),
        },
        IrExpr::Binary { op, lhs, rhs } => IrExpr::Binary {
            op: *op,
            lhs: Box::new(lower_value(lhs, registers)?),
            rhs: Box::new(lower_value(rhs, registers)?),
        },
        IrExpr::Ternary { op, a, b, c } => IrExpr::Ternary {
            op: *op,
            a: Box::new(lower_value(a, registers)?),
            b: Box::new(lower_value(b, registers)?),
            c: Box::new(lower_value(c, registers)?),
        },
        IrExpr::Dot { lhs, rhs, lanes } => IrExpr::Dot {
            lhs: Box::new(lower_value(lhs, registers)?),
            rhs: Box::new(lower_value(rhs, registers)?),
            lanes: *lanes,
        },
        IrExpr::Convert { op, value } => IrExpr::Convert {
            op: *op,
            value: Box::new(lower_value(value, registers)?),
        },
        IrExpr::Sample {
            resource,
            sampler,
            coord,
            level,
            lod,
            offset,
            compare,
        } => IrExpr::Sample {
            resource: *resource,
            sampler: *sampler,
            coord: Box::new(lower_value(coord, registers)?),
            level: *level,
            lod: match lod {
                Some(lod) => Some(Box::new(lower_value(lod, registers)?)),
                None => None,
            },
            offset: *offset,
            compare: match compare {
                Some(compare) => Some(Box::new(lower_value(compare, registers)?)),
                None => None,
            },
        },
        IrExpr::Fetch {
            resource,
            coord,
            lod,
        } => IrExpr::Fetch {
            resource: *resource,
            coord: Box::new(lower_value(coord, registers)?),
            lod: Box::new(lower_value(lod, registers)?),
        },
        IrExpr::ConstRegisterIndexed {
            buffer,
            space,
            index,
        } => IrExpr::ConstRegisterIndexed {
            buffer: *buffer,
            space: *space,
            index: Box::new(lower_value(index, registers)?),
        },
        IrExpr::BufferRead { register, word } => IrExpr::BufferRead {
            register: *register,
            word: Box::new(lower_value(word, registers)?),
        },
        IrExpr::Double { op, a, b, c } => IrExpr::Double {
            op: *op,
            a: Box::new(lower_value(a, registers)?),
            b: match b {
                Some(operand) => Some(Box::new(lower_value(operand, registers)?)),
                None => None,
            },
            c: match c {
                Some(operand) => Some(Box::new(lower_value(operand, registers)?)),
                None => None,
            },
        },
        IrExpr::ImmediateConstantBuffer { index } => IrExpr::ImmediateConstantBuffer {
            index: Box::new(lower_value(index, registers)?),
        },
        IrExpr::IndexableTemp { .. } => {
            return Err(ShaderError::Unsupported {
                what: "an `x#` register in a tessellation shader".to_string(),
            });
        }
        IrExpr::Float(_)
        | IrExpr::Uint(_)
        | IrExpr::Temp(_)
        | IrExpr::Input { .. }
        | IrExpr::ConstRegister { .. }
        | IrExpr::Info { .. }
        | IrExpr::ThreadId { .. } => value.clone(),
    })
}

/// Start a kernel from the guest stage it lowers, carrying its resources over.
fn kernel(source: &ShaderModule, uavs: &[u32], temps: u32, uav_words: u32) -> ShaderModule {
    let mut module = ShaderModule::new(ShaderStage::Compute, source.model);
    module.constant_buffers = source.constant_buffers.clone();
    module.textures = source.textures.clone();
    module.samplers = source.samplers.clone();
    module.temps = temps;
    module.thread_group = THREAD_GROUP;
    module.builtins = ComputeBuiltins::default();
    module.builtins.note(ThreadSpace::ThreadId);
    module.uavs = uavs.iter().copied().map(owned_uav).collect();
    module.uav_words = Some(uav_words);
    module
}

/// Lower a vertex/geometry-style row writer's epilogue for one buffer.
fn row_epilogue(buffer: u32, rows: u32, row: IrExpr, base: u32, count: u32) -> Vec<IrStmt> {
    (0..count)
        .map(|register| {
            store_row(
                buffer,
                row_word(splat_first(row.clone()), rows, register),
                IrExpr::Temp(base.saturating_add(register)),
            )
        })
        .collect()
}

/// The row counts one tessellated draw's buffers are sized by.
///
/// Computed from the three modules' declarations alone, so a caller can size the
/// kernels' array lengths before lowering anything — which is what makes the
/// domain stage lowerable *after* the tessellator has run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rows {
    /// Rows per vertex in the assembled-inputs buffer.
    pub(crate) input: u32,
    /// Rows per control point in the vertex stage's output buffer.
    pub(crate) vertex: u32,
    /// Rows per control point in the control-point buffer.
    pub(crate) control: u32,
    /// Rows per patch in the patch-constant buffer.
    pub(crate) patch: u32,
    /// Rows per tessellated vertex in the domain stage's output buffer.
    pub(crate) domain: u32,
    /// Control points per patch in and out.
    pub(crate) input_control_points: u32,
    pub(crate) output_control_points: u32,
}

/// The row counts of a vertex/hull/domain triple, and the checks that depend on
/// nothing but their declarations.
///
/// # Errors
///
/// See [`ShaderError`]: a hull shader without `hs_decls`, a domain shader whose
/// control point count or domain disagrees with the hull shader's, an output
/// primitive the domain does not define, a stage with its own UAVs, a
/// patch-constant phase writing a computed register with no `dcl_indexrange` to
/// bound it, or a stage with no output registers.
pub(crate) fn rows(
    vertex: &ShaderModule,
    hull: &ShaderModule,
    domain: &ShaderModule,
) -> Result<Rows, ShaderError> {
    if vertex.stage != ShaderStage::Vertex
        || hull.stage != ShaderStage::Hull
        || domain.stage != ShaderStage::Domain
    {
        return Err(ShaderError::Unsupported {
            what: "a tessellation pre-pass whose stages are not a vertex/hull/domain triple"
                .to_string(),
        });
    }
    let Some(layout) = hull.hull.as_ref() else {
        return Err(ShaderError::Unsupported {
            what: "a hull shader without `hs_decls`".to_string(),
        });
    };
    let Some(domain_layout) = domain.domain.as_ref() else {
        return Err(ShaderError::Unsupported {
            what: "a domain shader without `dcl_tessellator_domain`".to_string(),
        });
    };
    if !layout.output_primitive.fits(layout.domain) {
        return Err(ShaderError::Unsupported {
            what: format!(
                "{} from a {} patch, which D3D11 does not define",
                layout.output_primitive.name(),
                layout.domain.name()
            ),
        });
    }
    if layout.output_control_points == 0 {
        return Err(ShaderError::Unsupported {
            what: "a hull shader with no output control points".to_string(),
        });
    }
    if domain_layout.control_points != layout.output_control_points {
        return Err(ShaderError::Unsupported {
            what: format!(
                "a domain shader reading {} control points that the hull shader produced {} of",
                domain_layout.control_points, layout.output_control_points
            ),
        });
    }
    if domain_layout.domain != layout.domain {
        return Err(ShaderError::Unsupported {
            what: format!(
                "a domain shader declaring {} over a hull shader declaring {}",
                domain_layout.domain.name(),
                layout.domain.name()
            ),
        });
    }
    for (module, stage) in [(vertex, "vertex"), (hull, "hull"), (domain, "domain")] {
        if !module.uavs.is_empty() || !module.atomic_uavs.is_empty() {
            return Err(ShaderError::Unsupported {
                what: format!("a {stage} shader that uses its own UAVs alongside tessellation"),
            });
        }
    }
    for body in [Some(&layout.control_point_phase), Some(&layout.join_phase)]
        .into_iter()
        .flatten()
        .chain(layout.fork_phases.iter().map(|(body, _)| body))
    {
        if writes_dynamic_output(body) && layout.output_register_limit <= 1 {
            return Err(ShaderError::Unsupported {
                what: "a hull patch-constant phase writing a computed output register without \
                       `dcl_indexrange`"
                    .to_string(),
            });
        }
    }

    let rows = Rows {
        input: highest_register(&vertex.inputs),
        vertex: highest_register(&vertex.outputs),
        control: [
            highest_register(&hull.outputs),
            highest_written(&layout.control_point_phase).map_or(1, |register| register + 1),
            layout.output_register_limit,
        ]
        .into_iter()
        .max()
        .unwrap_or(1),
        patch: [
            hull.patch_constants
                .iter()
                .map(|entry| entry.register.saturating_add(1))
                .max()
                .unwrap_or(1),
            highest_written(&layout.join_phase).map_or(1, |register| register + 1),
            layout
                .fork_phases
                .iter()
                .filter_map(|(body, _)| highest_written(body))
                .map(|register| register + 1)
                .max()
                .unwrap_or(1),
            layout.output_register_limit,
        ]
        .into_iter()
        .max()
        .unwrap_or(1),
        domain: highest_register(&domain.outputs),
        input_control_points: layout.input_control_points.max(1),
        output_control_points: layout.output_control_points,
    };
    if rows.control == 0 || rows.patch == 0 || rows.domain == 0 || rows.vertex == 0 {
        return Err(ShaderError::Unsupported {
            what: "a tessellation stage with no output registers".to_string(),
        });
    }
    Ok(rows)
}

/// Lower the four stages that run before the tessellator.
///
/// `rows` is [`rows`]'s answer for the same triple, which the caller needs
/// anyway to size the buffers `uav_words` describes: `uav_words` is the length
/// every UAV array in every kernel is declared with, a fixed count rather than
/// Naga's runtime-sized array, so no buffer-length table has to be bound
/// alongside them.
///
/// The vertex and hull modules are the only two this half reads, so a caller that
/// is still validating its domain shader does not have to hold on to it.
///
/// # Errors
///
/// See [`ShaderError`]: a missing tess factor, or a kernel Naga will not
/// validate.
pub(crate) fn prefix(
    vertex: &ShaderModule,
    hull: &ShaderModule,
    rows: &Rows,
    uav_words: u32,
    options: &TranslateOptions,
) -> Result<HullPrefix, ShaderError> {
    let Some(layout) = hull.hull.as_ref() else {
        return Err(ShaderError::Unsupported {
            what: "a hull shader without `hs_decls`".to_string(),
        });
    };
    let (edge_factors, inside_factors) = factor_slots(layout, &hull.patch_constants)?;
    let Rows {
        input: input_rows,
        vertex: vertex_rows,
        control: control_rows,
        patch: patch_rows,
        input_control_points,
        output_control_points,
        ..
    } = *rows;
    let has_control_point_phase = !layout.control_point_phase.is_empty();

    // ── pass 1: the vertex stage, once per input control point ──────────────
    let thread = invocation();
    // Both buffers are indexed the same way: one row per (patch, input control
    // point), which is exactly the dispatch thread id.
    let vertex_program = to_naga::translate(
        &vertex_kernel(vertex, input_rows, vertex_rows, uav_words, thread.clone())?,
        options,
    )?;

    // Where the hull's output control points live: the control-point phase's
    // buffer when the shader has that phase, the vertex stage's otherwise — the
    // compiler omits the phase for a hull shader that passes its control points
    // through unchanged.
    let (control_buffer, control_stride) = if has_control_point_phase {
        (CONTROL_ROWS, control_rows)
    } else {
        (VERTEX_ROWS, vertex_rows)
    };

    // ── pass 2: the hull control-point phase ────────────────────────────────
    let patch = flat_row(thread.clone(), output_control_points);
    let output_point = flat_column(thread.clone(), output_control_points);
    let registers = Registers {
        input_control_points: VERTEX_ROWS,
        output_control_points: control_buffer,
        patch_constants: PATCH_ROWS,
        domain_points: DOMAIN_POINTS,
        input_rows: vertex_rows,
        output_rows: control_stride,
        patch_rows,
        input_control_point_count: input_control_points,
        output_control_point_count: output_control_points,
        patch: patch.clone(),
        control_point: splat_first(output_point.clone()),
        instance: splat_first(flat_column(thread.clone(), fork_stride(layout))),
        vertex: thread.clone(),
    };
    let control_point = if has_control_point_phase {
        let base = hull.temps;
        let count = control_rows;
        let mut module = kernel(hull, &[VERTEX_ROWS, CONTROL_ROWS], base + count, uav_words);
        let row = add(
            mul(patch.clone(), const_u32(output_control_points)),
            output_point.clone(),
        );
        let sink = Sink {
            buffer: CONTROL_ROWS,
            registers: Some(base),
            base: 0,
        };
        let epilogue = row_epilogue(CONTROL_ROWS, control_rows, row, base, count);
        let mut body = zero_registers(base, count);
        body.extend(statements(
            &layout.control_point_phase,
            &registers,
            &sink,
            &epilogue,
        )?);
        body.extend(epilogue);
        module.body = body;
        Some(to_naga::translate(&module, options)?)
    } else {
        None
    };

    // ── pass 3: the fork phases ─────────────────────────────────────────────
    let mut forks = Vec::with_capacity(layout.fork_phases.len());
    let mut fork_instances = Vec::with_capacity(layout.fork_phases.len());
    for (body, instances) in &layout.fork_phases {
        let instances = (*instances).max(1);
        fork_instances.push(instances);
        let mut module = kernel(
            hull,
            &[VERTEX_ROWS, CONTROL_ROWS, PATCH_ROWS],
            hull.temps,
            uav_words,
        );
        let patch_of_nodes = flat_row(thread.clone(), instances);
        let registers = Registers {
            patch: patch_of_nodes,
            instance: splat_first(flat_column(thread.clone(), instances)),
            ..registers.clone()
        };
        let sink = Sink {
            buffer: PATCH_ROWS,
            registers: None,
            base: 0,
        };
        module.body = statements(body, &registers, &sink, &[])?;
        forks.push(to_naga::translate(&module, options)?);
    }

    // ── pass 4: the join phase, once per patch ──────────────────────────────
    let join = if layout.has_join_phase {
        let mut module = kernel(
            hull,
            &[VERTEX_ROWS, CONTROL_ROWS, PATCH_ROWS],
            hull.temps,
            uav_words,
        );
        let registers = Registers {
            patch: thread.clone(),
            instance: const_u32(0),
            ..registers.clone()
        };
        let sink = Sink {
            buffer: PATCH_ROWS,
            registers: None,
            base: 0,
        };
        module.body = statements(&layout.join_phase, &registers, &sink, &[])?;
        Some(to_naga::translate(&module, options)?)
    } else {
        None
    };

    // The vertex stage's inputs, in register order, so the caller can assemble
    // the draw's vertex elements into the rows this stage reads.
    let mut vertex_inputs: Vec<(u32, String, u32)> = vertex
        .inputs
        .iter()
        .filter(|input| matches!(input.slot, SignatureSlot::Location(_)))
        .map(|input| (input.register, input.semantic.clone(), input.semantic_index))
        .collect();
    vertex_inputs.sort_by_key(|(register, ..)| *register);

    Ok(HullPrefix {
        vertex: vertex_program,
        control_point,
        forks,
        fork_instances,
        join,
        domain: layout.domain,
        partitioning: layout.partitioning,
        output_primitive: layout.output_primitive,
        max_tess_factor: layout.max_tess_factor,
        input_control_points,
        output_control_points,
        vertex_rows,
        control_rows,
        patch_rows,
        input_rows,
        vertex_inputs,
        edge_factors,
        inside_factors,
        has_control_point_phase,
    })
}

/// Lower the domain stage: one invocation per tessellated vertex.
///
/// Separate from [`prefix`] because its buffers are sized by the tessellator's
/// output, which is only known once the patch-constant phases have run: a draw
/// lowers its prefix with the bucket its *control points* need and its domain
/// stage with the bucket its *vertices* need, so neither kernel declares an
/// array far larger than the buffer bound to it.
///
/// # Errors
///
/// See [`ShaderError`]: a domain shader with no output registers, or a kernel
/// Naga will not validate.
pub(crate) fn domain_stage(
    prefix: &HullPrefix,
    domain: &ShaderModule,
    uav_words: u32,
    options: &TranslateOptions,
) -> Result<DomainStage, ShaderError> {
    if domain.stage != ShaderStage::Domain {
        return Err(ShaderError::Unsupported {
            what: "a tessellation domain stage that is not a domain shader".to_string(),
        });
    }
    let domain_rows = highest_register(&domain.outputs);
    if domain_rows == 0 {
        return Err(ShaderError::Unsupported {
            what: "a domain shader with no output registers".to_string(),
        });
    }
    let (control_buffer, control_stride) = prefix.control_points();
    // The domain phase's thread index names one tessellated vertex, whose domain
    // point row carries the patch it belongs to in its fourth lane — which is
    // what makes one dispatch cover every patch of a draw.
    let thread = invocation();
    let point_row = splat_first(thread.clone());
    let patch_lane = IrExpr::Swizzle {
        value: Box::new(read_row(DOMAIN_POINTS, point_row.clone(), 1, 0)),
        lanes: [3; LANES],
    };
    let registers = Registers {
        input_control_points: control_buffer,
        output_control_points: CONTROL_ROWS,
        patch_constants: PATCH_ROWS,
        domain_points: DOMAIN_POINTS,
        input_rows: control_stride,
        output_rows: prefix.control_rows,
        patch_rows: prefix.patch_rows,
        input_control_point_count: prefix.output_control_points,
        output_control_point_count: prefix.output_control_points,
        patch: patch_lane,
        control_point: const_u32(0),
        instance: const_u32(0),
        vertex: point_row,
    };
    let base = domain.temps;
    let count = domain_rows;
    let mut module = kernel(
        domain,
        &[control_buffer, PATCH_ROWS, DOMAIN_POINTS, DOMAIN_ROWS],
        base + count,
        uav_words,
    );
    let sink = Sink {
        buffer: DOMAIN_ROWS,
        registers: Some(base),
        base: 0,
    };
    let epilogue = row_epilogue(DOMAIN_ROWS, domain_rows, thread.clone(), base, count);
    let mut lowered = zero_registers(base, count);
    lowered.extend(statements(&domain.body, &registers, &sink, &epilogue)?);
    lowered.extend(epilogue);
    module.body = lowered;
    let shader = to_naga::translate(&module, options)?;
    let passthrough = to_naga::translate(&pass_through(domain, domain_rows)?, options)?;
    Ok(DomainStage {
        shader,
        passthrough,
        rows: domain_rows,
    })
}

/// The stride a fork phase's instance id divides out of the thread index.
fn fork_stride(layout: &HullLayout) -> u32 {
    layout
        .fork_phases
        .first()
        .map_or(1, |(_, instances)| (*instances).max(1))
}

/// The resolved edge and inside tess-factor slots of a hull shader.
type FactorSlots = (Vec<Option<FactorSlot>>, Vec<Option<FactorSlot>>);

/// Resolve every tess factor the domain needs to the register that carries it.
///
/// The signature is the authority here, not the writes: a hull shader that
/// computes no `SV_TessFactor` at all would tessellate into nothing, and one that
/// writes a register the signature does not name is a shader whose output the
/// guest would not read either way.
fn factor_slots(
    layout: &HullLayout,
    patch_constants: &[PatchConstant],
) -> Result<FactorSlots, ShaderError> {
    let mut edges = vec![None; layout.domain.edges()];
    let mut inside = vec![None; layout.domain.inside()];
    for entry in patch_constants {
        let Some(factor) = entry.tess_factor() else {
            continue;
        };
        let slot = FactorSlot {
            register: entry.register,
            lane: entry.mask.trailing_zeros() as u8,
        };
        match factor.kind {
            super::ir::TessFactorKind::Edge => {
                if let Some(slot_ref) = edges.get_mut(usize::try_from(factor.ordinal).unwrap_or(0))
                {
                    *slot_ref = Some(slot);
                }
            }
            super::ir::TessFactorKind::Inside => {
                if let Some(slot_ref) = inside.get_mut(usize::try_from(factor.ordinal).unwrap_or(0))
                {
                    *slot_ref = Some(slot);
                }
            }
        }
    }
    for (ordinal, slot) in edges.iter().enumerate() {
        if slot.is_none() {
            return Err(ShaderError::Unsupported {
                what: format!(
                    "a {} hull shader without `SV_TessFactor[{ordinal}]`",
                    layout.domain.name()
                ),
            });
        }
    }
    for (ordinal, slot) in inside.iter().enumerate() {
        if slot.is_none() {
            return Err(ShaderError::Unsupported {
                what: format!(
                    "a {} hull shader without `SV_InsideTessFactor[{ordinal}]`",
                    layout.domain.name()
                ),
            });
        }
    }
    Ok((edges, inside))
}
