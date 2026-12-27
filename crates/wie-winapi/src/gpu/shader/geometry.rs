//! Geometry shaders without a geometry stage: `emit`/`cut` as buffer appends.
//!
//! # Why a pre-pass
//!
//! macOS Metal has no geometry stage, so `CreateGeometryShader` has nothing to
//! bind. What a geometry shader *is* — a shader invoked once per input primitive
//! that appends vertices to a stream — maps onto compute cleanly, which is what
//! DXMT and MoltenVK do: run the vertex stage once per vertex into a buffer,
//! then run the geometry stage once per primitive, translating `emit` into an
//! append and `cut` into a strip restart. A draw through a geometry shader then
//! becomes two dispatches and one pass-through draw:
//!
//! ```text
//!   pass 1 (compute)  vertex shader per vertex   -> rows of the vertex outputs
//!   pass 2 (compute)  geometry shader per prim   -> rows of emitted vertices, + indices
//!   pass 3 (render)   pass-through vertex stage  -> the bound pixel shader
//! ```
//!
//! # The row layout
//!
//! Every value crossing a stage boundary is one 16-byte row of four bit
//! patterns — the IR's own value, which is what D3D's untyped registers already
//! are. A stage's registers are addressed positionally, the way the vertex
//! attribute list already is: row `n` of vertex `v` holds register `n`, so a
//! shader that skips a register leaves a hole that costs one row and nothing
//! else.
//!
//! ```text
//!   vertex outputs:  [ (vertex 0, o0) (vertex 0, o1) … (vertex 1, o0) … ]
//!   emitted rows:    [ (primitive 0, emit 0) … (primitive 0, emit maxout-1) (primitive 1, …) … ]
//! ```
//!
//! # Where an invocation's output goes
//!
//! Invocation `p` (one input primitive) owns the `maxout` rows starting at
//! `p * maxout` and the `maxout * indices-per-vertex` index slots starting at
//! `p * maxout * indices-per-vertex`. Fixing the slot per invocation is what
//! keeps the *order* D3D promises — geometry output is appended in invocation
//! order — without an atomic append counter, which would make the order the
//! GPU's scheduling decision instead of the shader's.
//!
//! The unused tail of a slot is filled by the caller before the dispatch: the
//! index buffer with one repeated index (a zero-area triangle, a zero-length
//! line) and the vertex rows with zeros. A point cannot be made degenerate, so
//! the caller reserves one extra row past every slot, sets its `w` to `-1`
//! (outside the clip volume, so it is discarded) and points the unused indices
//! at it.
//!
//! # Strips become list indices on the GPU
//!
//! A `dcl_outputtopology` of `linestrip`/`trianglestrip` is a *strip*, and one
//! invocation's `cut` restarts it. Metal has no primitive restart through this
//! stack, so the kernel writes the list indices itself, flipping the first two
//! indices of every odd triangle so the winding a strip would have had
//! survives. A `pointlist` writes one index per vertex.
//!
//! # What is not lowered
//!
//! Anything whose answer would differ from the guest's is refused by name, in
//! [`ShaderError`], rather than approximated: a second output stream
//! (`emit_stream 1+`), a geometry shader that declares its own UAVs (the
//! pre-pass owns the `u#` registers it uses for the rows), `dcl_gsinstances`,
//! and an input primitive assembled from a strip or adjacency topology the
//! caller cannot enumerate.

use foldhash::{HashMap, HashMapExt};

use super::ir::{
    BinOp, ComputeBuiltins, Condition, ConvertOp, Dest, GeometryLayout, InputPrimitive, IrExpr,
    IrStmt, LANES, MASK_ALL, OutputTopology, PRIMITIVE_ID_REGISTER, ShaderModule, SwitchCase,
    TerOp, ThreadSpace, Uav, UavKind,
};
use super::{
    BuiltinSlot, ResourceBindingMap, ShaderError, ShaderStage, SignatureParam, SignatureSlot,
    TranslateOptions, TranslatedShader, to_naga,
};

/// The `u#` register a kernel reads its input rows from.
const INPUT_BUFFER: u32 = 0;

/// The `u#` register a kernel writes its output rows to.
const OUTPUT_BUFFER: u32 = 1;

/// The `u#` register the geometry kernel writes its list indices to.
const INDEX_BUFFER: u32 = 2;

/// Threads per threadgroup in both kernels.
///
/// One thread per input, so the dispatch is `ceil(inputs / 64)` groups and a
/// kernel reads its invocation index straight from `SV_DispatchThreadID`.
pub(crate) const THREAD_GROUP: [u32; 3] = [64, 1, 1];

/// The 32-bit words one row occupies: the IR's four lanes.
pub(super) const ROW_WORDS: u32 = LANES as u32;

/// The three translated programs and the layout that binds them.
#[derive(Debug, Clone)]
pub(crate) struct GeometryPlan {
    /// Pass 1: the vertex shader as a compute kernel.
    pub(crate) vertex: TranslatedShader,
    /// Pass 2: the geometry shader as a compute kernel.
    pub(crate) geometry: TranslatedShader,
    /// Pass 3: the pass-through vertex stage of the final draw.
    pub(crate) passthrough: TranslatedShader,
    /// What the geometry shader declared.
    pub(crate) layout: GeometryLayout,
    /// The vertex stage's declared inputs, as `(register, semantic, index)`.
    ///
    /// The kernels read those registers from a buffer rather than from a vertex
    /// stream, so this is what tells the caller which row of the input buffer
    /// each of the draw's input elements fills.
    pub(crate) vertex_inputs: Vec<(u32, String, u32)>,
    /// Rows per vertex in the vertex stage's output buffer: one per `v#` the
    /// vertex shader declares, positionally.
    pub(crate) vertex_rows: u32,
    /// Rows per vertex in the vertex stage's *output* buffer: one per `o#` the
    /// vertex shader declares, positionally. Also the geometry stage's input
    /// row count.
    pub(crate) vertex_output_rows: u32,
    /// Rows per emitted vertex in the geometry stage's output buffer.
    pub(crate) output_rows: u32,
    /// The row of the geometry output that carries `SV_Position`, which is the
    /// one the caller poisons in the buffer's spare row.
    pub(crate) position_row: Option<u32>,
    /// The `u#` registers the pre-pass's buffers use: the rows a kernel reads,
    /// the rows it writes, and the geometry kernel's list indices. The vertex
    /// stage's output and the geometry stage's input are the *same* buffer, so
    /// `1` names it in the vertex kernel and `0` in the geometry kernel.
    pub(crate) buffers: [u32; 3],
    /// The compute kernels' threadgroup size.
    pub(crate) thread_group: [u32; 3],
    /// The vertex stage's own bindings, which the first dispatch rebinds.
    pub(crate) vertex_bindings: ResourceBindingMap,
    /// The geometry stage's own bindings, which the second dispatch rebinds.
    pub(crate) geometry_bindings: ResourceBindingMap,
}

impl GeometryPlan {
    /// The Metal buffer slot the input rows reach the vertex kernel through.
    pub(crate) fn input_slot(&self) -> Option<u32> {
        self.vertex_bindings.uav_buffer(self.buffers[0], 0)
    }

    /// The Metal buffer slot the vertex kernel writes its rows to.
    pub(crate) fn vertex_slot(&self) -> Option<u32> {
        self.vertex_bindings.uav_buffer(self.buffers[1], 0)
    }

    /// The Metal buffer slot the geometry kernel reads the vertex rows from.
    pub(crate) fn geometry_input_slot(&self) -> Option<u32> {
        self.geometry_bindings.uav_buffer(self.buffers[0], 0)
    }

    /// The Metal buffer slot the geometry kernel writes its rows to.
    pub(crate) fn output_slot(&self) -> Option<u32> {
        self.geometry_bindings.uav_buffer(self.buffers[1], 0)
    }

    /// The Metal buffer slot the geometry kernel writes its indices to.
    pub(crate) fn index_slot(&self) -> Option<u32> {
        self.geometry_bindings.uav_buffer(self.buffers[2], 0)
    }
}

/// Lower a vertex/geometry pair into the three programs a draw needs.
///
/// `uav_words` sizes the row buffers, and is the length every UAV array in both
/// kernels is declared with: a fixed count rather than Naga's runtime-sized
/// array, so no buffer-length table has to be bound alongside them.
///
/// # Errors
///
/// See [`ShaderError`]: a geometry shader without a complete
/// [`GeometryLayout`], an input register the vertex stage does not produce, a
/// stage that declares its own UAVs, or a kernel Naga will not validate.
pub(crate) fn plan(
    vertex: &ShaderModule,
    geometry: &ShaderModule,
    uav_words: u32,
    options: &TranslateOptions,
) -> Result<GeometryPlan, ShaderError> {
    let Some(layout) = geometry.geometry else {
        return Err(ShaderError::Unsupported {
            what: "a geometry shader without `dcl_inputprimitive`/`dcl_outputtopology`".to_string(),
        });
    };
    if geometry.stage != ShaderStage::Geometry || vertex.stage != ShaderStage::Vertex {
        return Err(ShaderError::Unsupported {
            what: "a geometry pre-pass whose stages are not a vertex/geometry pair".to_string(),
        });
    }
    if layout.max_output_vertices == 0 {
        return Err(ShaderError::Unsupported {
            what: "a geometry shader without `dcl_maxout`".to_string(),
        });
    }
    for (module, stage) in [(vertex, "vertex"), (geometry, "geometry")] {
        if !module.uavs.is_empty() || !module.atomic_uavs.is_empty() {
            return Err(ShaderError::Unsupported {
                what: format!(
                    "a {stage} shader that uses its own UAVs alongside a geometry shader"
                ),
            });
        }
    }

    let vertex_rows = highest_register(vertex.inputs.iter()).unwrap_or(0) + 1;
    let mut vertex_inputs: Vec<(u32, String, u32)> = vertex
        .inputs
        .iter()
        .filter(|input| {
            matches!(
                input.slot,
                SignatureSlot::Location(_) | SignatureSlot::BuiltIn(BuiltinSlot::VertexIndex)
            )
        })
        .map(|input| (input.register, input.semantic.clone(), input.semantic_index))
        .collect();
    vertex_inputs.sort_by_key(|(register, ..)| *register);
    let vertex_output_rows = highest_register(vertex.outputs.iter()).unwrap_or(0) + 1;
    let output_rows = highest_register(geometry.outputs.iter()).unwrap_or(0) + 1;
    let uav_words = uav_words.max(ROW_WORDS);

    // The geometry stage reads the vertex stage's output by *semantic*, not by
    // register number: the two signatures are matched the way the pipeline pairs
    // them, and a register with no counterpart is a mismatch D3D would have
    // rejected when the pair was bound.
    let position_row = geometry
        .outputs
        .iter()
        .find(|output| matches!(output.slot, SignatureSlot::BuiltIn(BuiltinSlot::Position)))
        .map(|output| output.register);

    let mut registers: Vec<(u32, u32)> = Vec::new();
    let mut primitive_id: Vec<u32> = Vec::new();
    for input in &geometry.inputs {
        if matches!(input.slot, SignatureSlot::BuiltIn(BuiltinSlot::PrimitiveId)) {
            primitive_id.push(input.register);
            continue;
        }
        let Some(produced) = vertex.outputs.iter().find(|output| {
            output.semantic.eq_ignore_ascii_case(&input.semantic)
                && output.semantic_index == input.semantic_index
        }) else {
            return Err(ShaderError::Unsupported {
                what: format!(
                    "a geometry input {} that the vertex shader does not produce",
                    input.semantic
                ),
            });
        };
        registers.push((input.register, produced.register));
    }

    let vertex_kernel = vertex_kernel(
        vertex,
        vertex_rows,
        vertex_output_rows,
        uav_words,
        invocation(),
    )?;
    let geometry_kernel = geometry_kernel(
        geometry,
        &layout,
        &registers,
        &primitive_id,
        vertex_output_rows,
        output_rows,
        uav_words,
    )?;
    let passthrough = pass_through(geometry, output_rows)?;
    let vertex = to_naga::translate(&vertex_kernel, options)?;
    let geometry = to_naga::translate(&geometry_kernel, options)?;
    let passthrough = to_naga::translate(&passthrough, options)?;
    Ok(GeometryPlan {
        // The row bindings come from the translations: they are whatever
        // `plan_bindings` assigned the kernels' own `u#` registers.
        vertex_bindings: vertex.bindings.clone(),
        geometry_bindings: geometry.bindings.clone(),
        vertex,
        geometry,
        passthrough,
        layout,
        vertex_inputs,
        vertex_rows,
        vertex_output_rows,
        output_rows,
        position_row,
        buffers: [INPUT_BUFFER, OUTPUT_BUFFER, INDEX_BUFFER],
        thread_group: THREAD_GROUP,
    })
}

// ── a geometry shader that only chooses a corner ───────────────────────────

/// What one lane holds, as far as [`provoking_corners`] follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Bits(u32),
    Input {
        register: u32,
        vertex: u32,
        lane: usize,
    },
    Unknown,
}

/// The corner of the triangle that the flat outputs of `geometry` come from,
/// for even and for odd primitives, when handing over the corners and choosing
/// that one is all it does.
///
/// `None` for every other shader, which then goes through the pre-pass. The
/// `pixel` shader has to take those outputs from one corner.
pub(crate) fn provoking_corners(
    vertex: &ShaderModule,
    geometry: &ShaderModule,
    pixel: Option<&ShaderModule>,
) -> Option<[usize; 2]> {
    let layout = geometry.geometry.as_ref()?;
    if layout.input != InputPrimitive::Triangle || layout.output != OutputTopology::TriangleStrip {
        return None;
    }
    let corners = |primitive| corner_of_primitive(vertex, geometry, pixel, primitive);
    let found = [corners(0)?, corners(1)?];
    (found == [corners(2)?, corners(3)?]).then_some(found)
}

fn corner_of_primitive(
    vertex: &ShaderModule,
    geometry: &ShaderModule,
    pixel: Option<&ShaderModule>,
    primitive: u32,
) -> Option<usize> {
    let emitted: [HashMap<u32, [Lane; LANES]>; 3] = emitted_vertices(&geometry.body, primitive)?
        .try_into()
        .ok()?;
    let mut chosen = None;
    for output in &geometry.outputs {
        // Without the geometry shader the pixel shader reads the vertex
        // shader's registers, which must then be the same ones.
        let named = |param: &&SignatureParam| {
            param.register == output.register
                && param.semantic.eq_ignore_ascii_case(&output.semantic)
                && param.semantic_index == output.semantic_index
        };
        geometry.inputs.iter().find(named)?;
        vertex.outputs.iter().find(named)?;
        for lane in (0..LANES).filter(|lane| output.mask & (1 << lane) != 0) {
            let mut sources = [0_u32; 3];
            for (source, values) in sources.iter_mut().zip(&emitted) {
                match values.get(&output.register)?.get(lane)? {
                    Lane::Input {
                        register,
                        vertex,
                        lane: from,
                    } if *register == output.register && *from == lane => *source = *vertex,
                    _ => return None,
                }
            }
            match sources {
                [0, 1, 2] => {}
                [corner, second, third]
                    if corner == second
                        && corner == third
                        && corner < 3
                        && pixel.is_none_or(|pixel| pixel.is_flat_input(output.register))
                        && *chosen.get_or_insert(corner) == corner => {}
                _ => return None,
            }
        }
    }
    usize::try_from(chosen.unwrap_or(0)).ok()
}

/// The output registers at every `emit` of a body without control flow.
fn emitted_vertices(body: &[IrStmt], primitive: u32) -> Option<Vec<HashMap<u32, [Lane; LANES]>>> {
    let mut temps: HashMap<u32, [Lane; LANES]> = HashMap::new();
    let mut outputs: HashMap<u32, [Lane; LANES]> = HashMap::new();
    let mut emitted = Vec::new();
    for statement in body {
        match statement {
            IrStmt::Write { dest, mask, value } => {
                let value = follow(value, &temps, primitive);
                let slot = match dest {
                    Dest::Temp(register) => temps.entry(*register),
                    Dest::Output(register) => outputs.entry(*register),
                    Dest::OutputIndexed { .. } | Dest::IndexableTemp { .. } => return None,
                }
                .or_insert([Lane::Unknown; LANES]);
                for (lane, (to, from)) in slot.iter_mut().zip(value).enumerate() {
                    if mask & (1 << lane) != 0 {
                        *to = from;
                    }
                }
            }
            IrStmt::Emit => emitted.push(outputs.clone()),
            // One strip: its end has to come after the whole triangle.
            IrStmt::Cut if emitted.len() == 3 => {}
            IrStmt::Return => break,
            _ => return None,
        }
    }
    Some(emitted)
}

/// The value of an expression made of inputs, constants and choices.
fn follow(value: &IrExpr, temps: &HashMap<u32, [Lane; LANES]>, primitive: u32) -> [Lane; LANES] {
    match value {
        IrExpr::Uint(bits) => bits.map(Lane::Bits),
        IrExpr::Float(values) => values.map(|value| Lane::Bits(value.to_bits())),
        IrExpr::Temp(register) => temps
            .get(register)
            .copied()
            .unwrap_or([Lane::Unknown; LANES]),
        IrExpr::Input {
            register: PRIMITIVE_ID_REGISTER,
            ..
        } => [Lane::Bits(primitive); LANES],
        IrExpr::Input { register, vertex } => std::array::from_fn(|lane| Lane::Input {
            register: *register,
            vertex: *vertex,
            lane,
        }),
        IrExpr::Swizzle { value, lanes } => {
            let value = follow(value, temps, primitive);
            lanes.map(|lane| {
                value
                    .get(usize::from(lane))
                    .copied()
                    .unwrap_or(Lane::Unknown)
            })
        }
        IrExpr::Convert {
            op: ConvertOp::Bitcast,
            value,
        } => follow(value, temps, primitive),
        IrExpr::Binary { op, lhs, rhs } => {
            let rhs = follow(rhs, temps, primitive);
            let mut lanes = follow(lhs, temps, primitive);
            for (lhs, rhs) in lanes.iter_mut().zip(rhs) {
                *lhs = match (op, *lhs, rhs) {
                    (BinOp::And, Lane::Bits(a), Lane::Bits(b)) => Lane::Bits(a & b),
                    // Wine's compiler writes `x % 2` as a division, Microsoft's as an `and`.
                    (BinOp::URem, Lane::Bits(a), Lane::Bits(b)) if b != 0 => Lane::Bits(a % b),
                    (BinOp::IAdd, Lane::Bits(a), Lane::Bits(b)) => Lane::Bits(a.wrapping_add(b)),
                    (BinOp::IEq, Lane::Bits(a), Lane::Bits(b)) => {
                        Lane::Bits(if a == b { u32::MAX } else { 0 })
                    }
                    _ => Lane::Unknown,
                };
            }
            lanes
        }
        IrExpr::Ternary {
            op: TerOp::Select,
            a,
            b,
            c,
        } => {
            let test = follow(a, temps, primitive);
            let yes = follow(b, temps, primitive);
            let mut lanes = follow(c, temps, primitive);
            for (no, (test, yes)) in lanes.iter_mut().zip(test.into_iter().zip(yes)) {
                match test {
                    Lane::Bits(0) => {}
                    Lane::Bits(_) => *no = yes,
                    _ => *no = Lane::Unknown,
                }
            }
            lanes
        }
        _ => [Lane::Unknown; LANES],
    }
}

/// The highest register among a signature, or `None` for an empty one.
fn highest_register<'a>(params: impl Iterator<Item = &'a SignatureParam>) -> Option<u32> {
    params.map(|param| param.register).max()
}

/// One `u#` the pre-pass owns: an array of 32-bit words.
pub(super) fn owned_uav(register: u32) -> Uav {
    Uav {
        register,
        space: 0,
        kind: UavKind::Raw { stride: 4 },
    }
}

/// The four words of `register` in row `row` of a `rows`-per-vertex buffer.
pub(super) fn read_row(register: u32, row: IrExpr, rows: u32, at: u32) -> IrExpr {
    IrExpr::BufferRead {
        register,
        word: Box::new(row_word(row, rows, at)),
    }
}

/// The word index of `register` in row `row` of a `rows`-per-vertex buffer.
pub(super) fn row_word(row: IrExpr, rows: u32, register: u32) -> IrExpr {
    mul(
        add(mul(row, constant(rows)), constant(register)),
        constant(ROW_WORDS),
    )
}

/// The invocation index a kernel reads: `SV_DispatchThreadID.x`.
pub(super) fn invocation() -> IrExpr {
    IrExpr::ThreadId {
        space: ThreadSpace::ThreadId,
    }
}

pub(super) fn constant(value: u32) -> IrExpr {
    IrExpr::Uint([value; LANES])
}

pub(super) fn add(lhs: IrExpr, rhs: IrExpr) -> IrExpr {
    IrExpr::Binary {
        op: BinOp::IAdd,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
    }
}

pub(super) fn sub(lhs: IrExpr, rhs: IrExpr) -> IrExpr {
    IrExpr::Binary {
        op: BinOp::ISub,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
    }
}

pub(super) fn mul(lhs: IrExpr, rhs: IrExpr) -> IrExpr {
    IrExpr::Binary {
        op: BinOp::IMul,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
    }
}

fn and(lhs: IrExpr, rhs: IrExpr) -> IrExpr {
    IrExpr::Binary {
        op: BinOp::And,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
    }
}

/// `value` with its first lane in all four, so a comparison or an arithmetic
/// step on it cannot disagree between lanes.
pub(super) fn splat_first(value: IrExpr) -> IrExpr {
    IrExpr::Swizzle {
        value: Box::new(value),
        lanes: [0; LANES],
    }
}

/// `lhs >= rhs`, as an all-ones/zero lane mask.
fn at_least(lhs: IrExpr, rhs: u32) -> IrExpr {
    IrExpr::Binary {
        op: BinOp::UGe,
        lhs: Box::new(splat_first(lhs)),
        rhs: Box::new(constant(rhs)),
    }
}

/// A masked store of four lanes into word `word` of buffer `register`.
pub(super) fn store_row(register: u32, word: IrExpr, value: IrExpr) -> IrStmt {
    IrStmt::StoreBuffer {
        register,
        word,
        mask: MASK_ALL,
        value,
    }
}

/// A one-lane store of an index into word `word` of buffer `register`.
fn store_index(register: u32, word: IrExpr, value: IrExpr) -> IrStmt {
    IrStmt::StoreBuffer {
        register,
        word,
        mask: 0x1,
        value,
    }
}

/// Write `value` into temp `register`, all four lanes.
fn write_temp(register: u32, value: IrExpr) -> IrStmt {
    IrStmt::Write {
        dest: Dest::Temp(register),
        mask: MASK_ALL,
        value,
    }
}

// ── pass 1: the vertex stage ────────────────────────────────────────────────

/// The invocation's row in a row buffer, from a flat invocation index.
///
/// A stage that runs once per input reads its own index; one that runs once per
/// (patch, control point) pair has to divide, which is why this is a helper
/// rather than a call to [`invocation`].
pub(super) fn flat_row(index: IrExpr, stride: u32) -> IrExpr {
    if stride <= 1 {
        return index;
    }
    IrExpr::Binary {
        op: BinOp::UDiv,
        lhs: Box::new(index.clone()),
        rhs: Box::new(constant(stride)),
    }
}

/// `index % stride`, the position within a flat invocation's group.
pub(super) fn flat_column(index: IrExpr, stride: u32) -> IrExpr {
    if stride <= 1 {
        return constant(0);
    }
    IrExpr::Binary {
        op: BinOp::ISub,
        lhs: Box::new(index.clone()),
        rhs: Box::new(mul(flat_row(index, stride), constant(stride))),
    }
}

/// The vertex stage as a compute kernel: inputs from `u0`, outputs to `u1`.
///
/// Its `o#` writes accumulate in temps rather than landing in the buffer one at
/// a time, so a masked write (`mov o0.xyz, r0`) leaves the lanes it does not
/// cover alone; the epilogue stores each row once.
pub(super) fn vertex_kernel(
    vertex: &ShaderModule,
    input_rows: u32,
    output_rows: u32,
    uav_words: u32,
    row: IrExpr,
) -> Result<ShaderModule, ShaderError> {
    let base = vertex.temps;
    let mut module = ShaderModule::new(ShaderStage::Compute, vertex.model);
    module.constant_buffers = vertex.constant_buffers.clone();
    module.textures = vertex.textures.clone();
    module.samplers = vertex.samplers.clone();
    module.temps = base + output_rows;
    module.thread_group = THREAD_GROUP;
    module.builtins = ComputeBuiltins::default();
    module.builtins.note(ThreadSpace::ThreadId);
    module.uavs = vec![owned_uav(INPUT_BUFFER), owned_uav(OUTPUT_BUFFER)];
    module.uav_words = Some(uav_words);

    let row = splat_first(row);
    let mut epilogue = Vec::with_capacity(output_rows as usize);
    for register in 0..output_rows {
        epilogue.push(store_row(
            OUTPUT_BUFFER,
            row_word(row.clone(), output_rows, register),
            IrExpr::Temp(base + register),
        ));
    }
    let mut body = zero_registers(base, output_rows);
    body.extend(lower_body(
        &vertex.body,
        base,
        &|register, _vertex| Ok(read_row(INPUT_BUFFER, row.clone(), input_rows, register)),
        None,
        &epilogue,
    )?);
    body.extend(epilogue);
    module.body = body;
    Ok(module)
}

// ── pass 2: the geometry stage ──────────────────────────────────────────────

/// What `emit` and `cut` append to.
struct Append {
    /// The `u#` register emitted vertices are written to.
    output: u32,
    /// The `u#` register the list indices are written to.
    indices: u32,
    /// Rows per emitted vertex.
    output_rows: u32,
    /// The first row of this invocation's slot.
    row_base: IrExpr,
    /// The first index slot of this invocation's slot.
    index_base: IrExpr,
    /// Index slots one emitted vertex can need.
    indices_per_vertex: u32,
    topology: OutputTopology,
    /// Temp holding the vertices this invocation has emitted.
    vertex_counter: u32,
    /// Temp holding the list indices this invocation has written.
    index_counter: u32,
    /// Temp holding the vertex counter the current strip started at.
    strip_start: u32,
    /// The temp `o#` writes land in, indexed by register.
    registers: u32,
}

/// The geometry stage as a compute kernel.
fn geometry_kernel(
    geometry: &ShaderModule,
    layout: &GeometryLayout,
    registers: &[(u32, u32)],
    primitive_id: &[u32],
    vertex_rows: u32,
    output_rows: u32,
    uav_words: u32,
) -> Result<ShaderModule, ShaderError> {
    let base = geometry.temps;
    let vertex_counter = base;
    let index_counter = base + 1;
    let strip_start = base + 2;
    let register_base = base + 3;

    let mut module = ShaderModule::new(ShaderStage::Compute, geometry.model);
    module.constant_buffers = geometry.constant_buffers.clone();
    module.textures = geometry.textures.clone();
    module.samplers = geometry.samplers.clone();
    module.temps = register_base + output_rows;
    module.thread_group = THREAD_GROUP;
    module.builtins = ComputeBuiltins::default();
    module.builtins.note(ThreadSpace::ThreadId);
    module.uavs = vec![
        owned_uav(INPUT_BUFFER),
        owned_uav(OUTPUT_BUFFER),
        owned_uav(INDEX_BUFFER),
    ];
    module.uav_words = Some(uav_words);

    let primitive = splat_first(invocation());
    let vertices = layout.input_vertices.max(layout.input.vertices());
    let append = Append {
        output: OUTPUT_BUFFER,
        indices: INDEX_BUFFER,
        output_rows,
        row_base: mul(primitive.clone(), constant(layout.max_output_vertices)),
        index_base: mul(
            primitive.clone(),
            constant(
                layout
                    .max_output_vertices
                    .saturating_mul(layout.output.indices_per_vertex()),
            ),
        ),
        indices_per_vertex: layout.output.indices_per_vertex(),
        topology: layout.output,
        vertex_counter,
        index_counter,
        strip_start,
        registers: register_base,
    };

    let registers = registers.to_vec();
    let primitive_id = primitive_id.to_vec();
    let input_word = move |register: u32, vertex: u32| -> Result<IrExpr, ShaderError> {
        if primitive_id.contains(&register) {
            // `SV_PrimitiveID` *is* the invocation: the thread that assembles
            // this primitive is numbered by it.
            return Ok(splat_first(invocation()));
        }
        let Some((_, produced)) = registers.iter().find(|(declared, _)| *declared == register)
        else {
            return Err(ShaderError::Unsupported {
                what: format!(
                    "a geometry input register v{register} the vertex shader does not produce"
                ),
            });
        };
        let row = add(mul(primitive.clone(), constant(vertices)), constant(vertex));
        Ok(read_row(INPUT_BUFFER, row, vertex_rows, *produced))
    };

    let mut body = zero_registers(register_base, output_rows);
    body.extend(lower_body(
        &geometry.body,
        register_base,
        &input_word,
        Some(&append),
        &[],
    )?);
    module.body = body;
    Ok(module)
}

// ── pass 3: the pass-through vertex stage ──────────────────────────────────

/// The vertex stage that feeds the pixel shader from the geometry output.
///
/// It reads the emitted rows as vertex attributes — one attribute per row, at
/// `offset = row * 16` of a buffer whose stride is the row count times 16 — so
/// the caller needs no shader-specific code beyond that descriptor.
pub(super) fn pass_through(
    geometry: &ShaderModule,
    output_rows: u32,
) -> Result<ShaderModule, ShaderError> {
    let mut module = ShaderModule::new(ShaderStage::Vertex, geometry.model);
    let mut seen: Vec<u32> = Vec::new();
    let mut body = Vec::new();
    let mut outputs: Vec<&SignatureParam> = geometry.outputs.iter().collect();
    outputs.sort_by_key(|param| param.register);
    for param in outputs {
        if seen.contains(&param.register) {
            continue;
        }
        seen.push(param.register);
        // Values that share the register all go through.
        let components = match param.slot {
            SignatureSlot::Location(_) => LANES as u8,
            SignatureSlot::BuiltIn(_) => param.components,
        };
        let index = u32::try_from(module.inputs.len()).unwrap_or(0);
        module.inputs.push(SignatureParam {
            semantic: param.semantic.clone(),
            semantic_index: param.semantic_index,
            register: index,
            components,
            mask: param.mask,
            component: param.component,
            buffer: param.buffer,
            slot: SignatureSlot::Location(index),
        });
        module.outputs.push(SignatureParam {
            semantic: param.semantic.clone(),
            semantic_index: param.semantic_index,
            register: index,
            components,
            mask: param.mask,
            component: param.component,
            buffer: param.buffer,
            slot: param.slot,
        });
        body.push(IrStmt::Write {
            dest: Dest::Output(index),
            mask: MASK_ALL,
            value: IrExpr::Input {
                register: index,
                vertex: 0,
            },
        });
    }
    if module.outputs.len() != output_rows as usize {
        // A sparse output signature would leave a row nothing fills, and the
        // attribute list is built from the row numbering: refusing keeps the two
        // the same list.
        return Err(ShaderError::Unsupported {
            what: format!(
                "a geometry output signature with {} of {output_rows} registers declared",
                module.outputs.len()
            ),
        });
    }
    module.body = body;
    Ok(module)
}

// ── the body walk ──────────────────────────────────────────────────────────

/// The zeroed output registers a kernel starts from.
pub(super) fn zero_registers(base: u32, count: u32) -> Vec<IrStmt> {
    (0..count)
        .map(|register| write_temp(base + register, constant(0)))
        .collect()
}

/// Lower a stage body onto one kernel's sinks.
///
/// `registers` is the temp the stage's `o#` writes land in, `input` answers
/// "where does `v[vertex][register]` read from now", `append` is `Some` for the
/// only stage that can `emit`, and `epilogue` runs before every `ret` so a
/// shader that returns early still writes its rows.
fn lower_body(
    statements: &[IrStmt],
    registers: u32,
    input: &impl Fn(u32, u32) -> Result<IrExpr, ShaderError>,
    append: Option<&Append>,
    epilogue: &[IrStmt],
) -> Result<Vec<IrStmt>, ShaderError> {
    let mut out = Vec::with_capacity(statements.len());
    // A trailing `ret` is the shader's normal end, which the kernel reaches
    // anyway; dropping it keeps the epilogue from running twice.
    let body = match statements {
        [.., IrStmt::Return] => &statements[..statements.len() - 1],
        _ => statements,
    };
    for statement in body {
        lower_statement(statement, registers, input, append, epilogue, &mut out)?;
    }
    Ok(out)
}

fn lower_statement(
    statement: &IrStmt,
    registers: u32,
    input: &impl Fn(u32, u32) -> Result<IrExpr, ShaderError>,
    append: Option<&Append>,
    epilogue: &[IrStmt],
    out: &mut Vec<IrStmt>,
) -> Result<(), ShaderError> {
    match statement {
        IrStmt::Write { dest, mask, value } => {
            let value = lower_value(value, input)?;
            let dest = match dest {
                Dest::Output(register) => Dest::Temp(registers.saturating_add(*register)),
                Dest::Temp(register) => Dest::Temp(*register),
                // A computed output register is a hull patch-constant construct,
                // which no geometry shader emits.
                Dest::IndexableTemp { .. } => {
                    return Err(ShaderError::Unsupported {
                        what: "an `x#` register in a geometry pre-pass".to_string(),
                    });
                }
                Dest::OutputIndexed { .. } => {
                    return Err(ShaderError::Unsupported {
                        what: "`o[expression]` outside a hull patch-constant phase".to_string(),
                    });
                }
            };
            out.push(IrStmt::Write {
                dest,
                mask: *mask,
                value,
            });
        }
        IrStmt::If {
            test,
            then_body,
            else_body,
        } => out.push(IrStmt::If {
            test: Condition {
                value: lower_value(&test.value, input)?,
                nonzero: test.nonzero,
            },
            then_body: lower_body(then_body, registers, input, append, epilogue)?,
            else_body: lower_body(else_body, registers, input, append, epilogue)?,
        }),
        IrStmt::Loop { body } => out.push(IrStmt::Loop {
            body: lower_body(body, registers, input, append, epilogue)?,
        }),
        IrStmt::Switch { selector, cases } => {
            let selector = lower_value(selector, input)?;
            let mut lowered = Vec::with_capacity(cases.len());
            for case in cases {
                lowered.push(SwitchCase {
                    value: case.value,
                    body: lower_body(&case.body, registers, input, append, epilogue)?,
                });
            }
            out.push(IrStmt::Switch {
                selector,
                cases: lowered,
            });
        }
        IrStmt::Emit => {
            let Some(append) = append else {
                return Err(ShaderError::Unsupported {
                    what: "`emit` outside a geometry shader".to_string(),
                });
            };
            emit(append, out);
        }
        IrStmt::Cut => {
            let Some(append) = append else {
                return Err(ShaderError::Unsupported {
                    what: "`cut` outside a geometry shader".to_string(),
                });
            };
            // The next emitted vertex starts a new strip; the rows and the list
            // indices keep counting, so the invocation's slot stays contiguous.
            out.push(write_temp(
                append.strip_start,
                IrExpr::Temp(append.vertex_counter),
            ));
        }
        IrStmt::Atomic {
            word,
            value,
            compare,
            ..
        } => {
            let mut lowered = statement.clone();
            if let IrStmt::Atomic {
                word: slot,
                value: stored,
                compare: compared,
                ..
            } = &mut lowered
            {
                *slot = lower_value(word, input)?;
                *stored = lower_value(value, input)?;
                *compared = match compare {
                    Some(compare) => Some(lower_value(compare, input)?),
                    None => None,
                };
            }
            out.push(lowered);
        }
        IrStmt::StoreTexture { coord, value, .. } => {
            let mut lowered = statement.clone();
            if let IrStmt::StoreTexture {
                coord: coordinate,
                value: stored,
                ..
            } = &mut lowered
            {
                *coordinate = lower_value(coord, input)?;
                *stored = lower_value(value, input)?;
            }
            out.push(lowered);
        }
        IrStmt::StoreBuffer { word, value, .. } => {
            let mut lowered = statement.clone();
            if let IrStmt::StoreBuffer {
                word: slot,
                value: stored,
                ..
            } = &mut lowered
            {
                *slot = lower_value(word, input)?;
                *stored = lower_value(value, input)?;
            }
            out.push(lowered);
        }
        IrStmt::Return => {
            out.extend_from_slice(epilogue);
            out.push(IrStmt::Return);
        }
        IrStmt::Break | IrStmt::Continue | IrStmt::Discard | IrStmt::Barrier => {
            out.push(statement.clone());
        }
    }
    Ok(())
}

/// One `emit`: write the output registers into the invocation's next row, then
/// the list indices that row completes.
fn emit(append: &Append, out: &mut Vec<IrStmt>) {
    let counter = splat_first(IrExpr::Temp(append.vertex_counter));
    let row = add(append.row_base.clone(), counter.clone());
    for register in 0..append.output_rows {
        out.push(store_row(
            append.output,
            row_word(row.clone(), append.output_rows, register),
            IrExpr::Temp(append.registers.saturating_add(register)),
        ));
    }
    let index_word = |offset: u32| -> IrExpr {
        add(
            add(
                append.index_base.clone(),
                splat_first(IrExpr::Temp(append.index_counter)),
            ),
            constant(offset),
        )
    };
    match append.topology {
        OutputTopology::PointList => {
            out.push(store_index(append.indices, index_word(0), row));
            out.push(advance(append.index_counter, append.indices_per_vertex));
        }
        OutputTopology::LineStrip => {
            // The vertex that completes a line is the strip's second one.
            let completes = at_least(sub(counter.clone(), IrExpr::Temp(append.strip_start)), 1);
            let body = vec![
                store_index(append.indices, index_word(0), sub(row.clone(), constant(1))),
                store_index(append.indices, index_word(1), row.clone()),
                advance(append.index_counter, append.indices_per_vertex),
            ];
            out.push(IrStmt::If {
                test: Condition {
                    value: completes,
                    nonzero: true,
                },
                then_body: body,
                else_body: Vec::new(),
            });
        }
        OutputTopology::TriangleStrip => {
            let strip = sub(counter.clone(), IrExpr::Temp(append.strip_start));
            let completes = at_least(strip.clone(), 2);
            // A strip's `t`th triangle is `(t, t+1, t+2)`, and every odd one is
            // wound the other way; writing the same order as a list keeps the
            // winding the strip had.
            let parity = and(sub(strip, constant(2)), constant(1));
            let even = sub(constant(1), parity);
            let first = sub(sub(row.clone(), constant(1)), even.clone());
            let second = add(sub(row.clone(), constant(2)), even);
            let body = vec![
                store_index(append.indices, index_word(0), first),
                store_index(append.indices, index_word(1), second),
                store_index(append.indices, index_word(2), row.clone()),
                advance(append.index_counter, append.indices_per_vertex),
            ];
            out.push(IrStmt::If {
                test: Condition {
                    value: completes,
                    nonzero: true,
                },
                then_body: body,
                else_body: Vec::new(),
            });
        }
    }
    out.push(advance(append.vertex_counter, 1));
}

/// `counter += step`.
fn advance(counter: u32, step: u32) -> IrStmt {
    write_temp(counter, add(IrExpr::Temp(counter), constant(step)))
}

/// Rewrite every stage-value read in `value`.
fn lower_value(
    value: &IrExpr,
    input: &impl Fn(u32, u32) -> Result<IrExpr, ShaderError>,
) -> Result<IrExpr, ShaderError> {
    Ok(match value {
        IrExpr::Input { register, vertex } => input(*register, *vertex)?,
        IrExpr::Swizzle { value, lanes } => IrExpr::Swizzle {
            value: Box::new(lower_value(value, input)?),
            lanes: *lanes,
        },
        IrExpr::Unary { op, value } => IrExpr::Unary {
            op: *op,
            value: Box::new(lower_value(value, input)?),
        },
        IrExpr::Binary { op, lhs, rhs } => IrExpr::Binary {
            op: *op,
            lhs: Box::new(lower_value(lhs, input)?),
            rhs: Box::new(lower_value(rhs, input)?),
        },
        IrExpr::Ternary { op, a, b, c } => IrExpr::Ternary {
            op: *op,
            a: Box::new(lower_value(a, input)?),
            b: Box::new(lower_value(b, input)?),
            c: Box::new(lower_value(c, input)?),
        },
        IrExpr::Dot { lhs, rhs, lanes } => IrExpr::Dot {
            lhs: Box::new(lower_value(lhs, input)?),
            rhs: Box::new(lower_value(rhs, input)?),
            lanes: *lanes,
        },
        IrExpr::Convert { op, value } => IrExpr::Convert {
            op: *op,
            value: Box::new(lower_value(value, input)?),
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
            coord: Box::new(lower_value(coord, input)?),
            level: *level,
            lod: match lod {
                Some(lod) => Some(Box::new(lower_value(lod, input)?)),
                None => None,
            },
            offset: *offset,
            compare: match compare {
                Some(compare) => Some(Box::new(lower_value(compare, input)?)),
                None => None,
            },
        },
        IrExpr::Fetch {
            resource,
            coord,
            lod,
        } => IrExpr::Fetch {
            resource: *resource,
            coord: Box::new(lower_value(coord, input)?),
            lod: Box::new(lower_value(lod, input)?),
        },
        IrExpr::ConstRegisterIndexed {
            buffer,
            space,
            index,
        } => IrExpr::ConstRegisterIndexed {
            buffer: *buffer,
            space: *space,
            index: Box::new(lower_value(index, input)?),
        },
        IrExpr::BufferRead { register, word } => IrExpr::BufferRead {
            register: *register,
            word: Box::new(lower_value(word, input)?),
        },
        IrExpr::Double { op, a, b, c } => IrExpr::Double {
            op: *op,
            a: Box::new(lower_value(a, input)?),
            b: match b {
                Some(operand) => Some(Box::new(lower_value(operand, input)?)),
                None => None,
            },
            c: match c {
                Some(operand) => Some(Box::new(lower_value(operand, input)?)),
                None => None,
            },
        },
        // Hull and domain register files reach the geometry lowering only from a
        // module it did not synthesise, which cannot happen: the pre-pass builds
        // its kernels from a vertex/geometry pair.
        IrExpr::InputControlPoint { .. }
        | IrExpr::OutputControlPoint { .. }
        | IrExpr::PatchConstant { .. }
        | IrExpr::DomainPoint
        | IrExpr::ControlPointId
        | IrExpr::PhaseInstance { .. } => {
            return Err(ShaderError::Unsupported {
                what: "a hull or domain register file in a geometry pre-pass".to_string(),
            });
        }
        IrExpr::ImmediateConstantBuffer { index } => IrExpr::ImmediateConstantBuffer {
            index: Box::new(lower_value(index, input)?),
        },
        IrExpr::IndexableTemp { .. } => {
            return Err(ShaderError::Unsupported {
                what: "an `x#` register in a geometry pre-pass".to_string(),
            });
        }
        IrExpr::Float(_)
        | IrExpr::Uint(_)
        | IrExpr::Temp(_)
        | IrExpr::ConstRegister { .. }
        | IrExpr::Info { .. }
        | IrExpr::ThreadId { .. } => value.clone(),
    })
}
