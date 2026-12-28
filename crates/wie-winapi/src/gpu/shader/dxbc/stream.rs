//! The SM 4.0–5.1 instruction stream.
//!
//! # How an instruction is decoded
//!
//! Every opcode token says how many DWORDs its instruction spans, so the decoder
//! only ever *reads* the operands it understands and then jumps to the declared
//! end ([`Tokenizer::decode`]). Two consequences matter:
//!
//! - An opcode with a form this decoder models loosely cannot desynchronise the
//!   stream: anything left unconsumed is skipped.
//! - A declaration with operands this front end ignores (`dcl_global_flags`,
//!   `dcl_input` interpolation modes) needs no special case.
//!
//! Operands are decoded by [`Tokenizer::operand`] from the D3D11 tokenized
//! program format's fields: component-selection mode and mask (bits 2–11), the
//! register kind (bits 12–19), the index dimension (bits 20–21), and one
//! index-representation field per dimension (bits 22–30). A relative index is a
//! *nested operand token*, which is why [`Tokenizer::operand`] recurses.
//!
//! # What this refuses, and why refusing is the right answer
//!
//! The append/consume counters (`imm_atomic_alloc`) are not modeled, and `sample`'s immediate texel offsets are dropped to a
//! refusal as well. A translation that guessed would compute a
//! different number than the guest's own CPU path, which is worse than the
//! caller falling back: [`ShaderError::Unsupported`] names the construct so the
//! `WARN` line says which shader feature the GPU path does not have.

use super::super::ir::{
    AtomicOp, BinOp, Condition, ConstantBuffer, ConvertOp, Dest, DomainLayout, DoubleOp,
    GeometryLayout, HullLayout, InfoKind, InputPrimitive, IrExpr, IrStmt, LANES, Level, MASK_ALL,
    OutputTopology, PatchConstant, SRV_BUFFER, Sampler, ShaderModule, SwitchCase, TerOp, Texture,
    TextureShape, Uav, UavKind, UnOp, WriteMask,
};
use super::super::tessellator::{Domain, OutputPrimitive, Partitioning};
use super::super::{ComponentType, ShaderError, ShaderStage, SignatureParam};
use super::opcodes::*;
use super::operand::{Extended, swizzle};
use super::{malformed, unsupported};

/// The kind of block a [`Frame`] collects.
enum FrameKind {
    /// The function body itself.
    Root,
    /// An `if`/`else`/`endif`, with the test the `if` read.
    If(Condition),
    /// A `loop`/`endloop`.
    Loop,
    /// A `switch`/`endswitch`, with the selector the `switch` read.
    Switch {
        selector: IrExpr,
        /// Arms already closed by a later `case`/`default`/`endswitch`.
        arms: Vec<SwitchCase>,
        /// The label the open arm carries: `None` before the first `case`,
        /// `Some(None)` for `default`, `Some(Some(value))` for `case value`.
        open: Option<Option<u32>>,
    },
}

/// One open block.
struct Frame {
    kind: FrameKind,
    /// `if` only: the body collected up to `else`.
    then_body: Option<Vec<IrStmt>>,
    body: Vec<IrStmt>,
}

/// The bit of `v<register>`, of which there are 32.
fn register_bit(register: u32) -> u32 {
    1_u32.checked_shl(register).unwrap_or(0)
}

fn unary(op: UnOp, value: IrExpr) -> IrExpr {
    IrExpr::Unary {
        op,
        value: Box::new(value),
    }
}

fn binary(op: BinOp, lhs: IrExpr, rhs: IrExpr) -> IrExpr {
    IrExpr::Binary {
        op,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
    }
}

/// `test != 0 ? yes : no`, lane by lane.
fn select(test: IrExpr, yes: IrExpr, no: IrExpr) -> IrExpr {
    IrExpr::Ternary {
        op: TerOp::Select,
        a: Box::new(test),
        b: Box::new(yes),
        c: Box::new(no),
    }
}

/// Which hull shader sub-shader the statements being decoded belong to.
///
/// A hull shader is not one program: `hs_decls` holds its declarations, and each
/// phase that follows is a sub-program with its own invocation space, so a
/// statement is only meaningful together with the phase it was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HsPhase {
    /// Outside every phase: the root body, which a hull shader does not have.
    None,
    /// `hs_decls`: declarations only, no statements.
    Decls,
    /// `hs_control_point_phase`: one invocation per output control point.
    ControlPoint,
    /// `hs_fork_phase`: one invocation per fork-phase instance.
    Fork,
    /// `hs_join_phase`: one invocation per patch.
    Join,
}

/// Decode a program chunk into a module.
pub(super) fn decode_program(
    program: &[u8],
    length: u32,
    major: u8,
    minor: u8,
    stage: ShaderStage,
) -> Result<ShaderModule, ShaderError> {
    // The header's length field is the authority: a `SHDR` payload can be
    // padded, and reading the padding as tokens would invent instructions.
    let words = (length as usize).min(program.len() / 4);
    if words < 2 {
        return Err(malformed("program shorter than its two header tokens"));
    }
    let mut stream = Vec::with_capacity(words);
    for index in 0..words {
        let word = program
            .get(index * 4..index * 4 + 4)
            .ok_or_else(|| malformed("program token outside the chunk"))?;
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(word);
        stream.push(u32::from_le_bytes(bytes));
    }
    let mut tokenizer = Tokenizer {
        words: stream,
        position: 2,
        instruction_end: 0,
        module: ShaderModule::new(stage, (major, minor)),
        opcode: OP_ADD,
        frames: vec![Frame {
            kind: FrameKind::Root,
            then_body: None,
            body: Vec::new(),
        }],
        declared_inputs: Vec::new(),
        declared_outputs: Vec::new(),
        input_primitive: None,
        output_topology: None,
        max_output_vertices: 0,
        indexable: Vec::new(),
        input_vertices: 0,
        hull_phase: HsPhase::None,
        hull_phase_body: Vec::new(),
        hull_input_control_points: 0,
        hull_output_control_points: 0,
        hull_domain: None,
        hull_partitioning: None,
        hull_output_primitive: None,
        hull_max_tess_factor: 64.0,
        hull_fork_phases: Vec::new(),
        hull_join_phase: Vec::new(),
        hull_has_join_phase: false,
        hull_pending_fork_instances: None,
        hull_control_point_phase: Vec::new(),
        hull_output_register_limit: 1,
        domain_control_points: 0,
        domain_tessellation_domain: None,
        patch_constants: Vec::new(),
    };
    tokenizer.run()?;
    Ok(tokenizer.finish())
}

/// A cursor over an instruction stream, and the module it builds.
pub(super) struct Tokenizer {
    pub(super) words: Vec<u32>,
    pub(super) position: usize,
    /// One past the last word of the instruction being decoded.
    instruction_end: usize,
    pub(super) module: ShaderModule,
    /// The opcode whose operands are being decoded, which decides how an
    /// operand modifier's `_neg` negates (float sign bit or two's complement).
    pub(super) opcode: u32,
    frames: Vec<Frame>,
    /// Input registers `dcl_input` declared, for a container with no `ISGN`.
    declared_inputs: Vec<(u32, WriteMask)>,
    /// Output registers `dcl_output` declared, for a container with no `OSGN`.
    declared_outputs: Vec<(u32, WriteMask)>,
    /// `dcl_inputprimitive`, for a geometry shader.
    input_primitive: Option<InputPrimitive>,
    /// `dcl_outputtopology`, for a geometry shader.
    output_topology: Option<OutputTopology>,
    /// `dcl_maxout`: the most vertices one invocation may emit.
    max_output_vertices: u32,
    /// Each `x#`: its number, its first row in the shared array, its rows.
    pub(super) indexable: Vec<(u32, u32, u32)>,
    /// The vertex count the geometry shader's `dcl_input v[n][m]` declared.
    pub(super) input_vertices: u32,
    /// Which hull phase is being decoded, and the statements it has collected.
    hull_phase: HsPhase,
    hull_phase_body: Vec<IrStmt>,
    /// `dcl_input_control_point_count`.
    hull_input_control_points: u32,
    /// `dcl_output_control_point_count`.
    hull_output_control_points: u32,
    hull_domain: Option<Domain>,
    hull_partitioning: Option<Partitioning>,
    hull_output_primitive: Option<OutputPrimitive>,
    /// `dcl_hs_max_tessfactor`, a float32 after the opcode token.
    hull_max_tess_factor: f32,
    /// The fork bodies closed so far, with their instance counts.
    hull_fork_phases: Vec<(Vec<IrStmt>, u32)>,
    hull_join_phase: Vec<IrStmt>,
    hull_has_join_phase: bool,
    /// A `dcl_hs_fork_phase_instance_count` that arrived before its phase.
    hull_pending_fork_instances: Option<u32>,
    /// The `hs_control_point_phase` body, once its phase closed.
    hull_control_point_phase: Vec<IrStmt>,
    /// The highest output register `dcl_indexrange` declared, plus one.
    hull_output_register_limit: u32,
    /// The control points a domain shader reads.
    domain_control_points: u32,
    domain_tessellation_domain: Option<Domain>,
    /// The patch-constant system values `dcl_output_siv` named, before the
    /// container's `PCSG` chunk (if any) confirms them.
    patch_constants: Vec<PatchConstant>,
}

/// `dcl_temps`' count field, and `dcl_thread_group`'s three 10-bit sizes.
const TEMP_COUNT_MASK: u32 = 0x001F_F800;
const TEMP_COUNT_SHIFT: u32 = 11;
const THREAD_GROUP_FIELD: u32 = 0x3FF;
/// `D3D10_SB_INTERPOLATION_MODE`, in a `dcl_input_ps` token.
const INTERPOLATION_SHIFT: u32 = 11;
const INTERPOLATION_FIELD: u32 = 0xF;
const INTERPOLATION_CONSTANT: u32 = 1;

impl Tokenizer {
    /// Decode until the end token.
    fn run(&mut self) -> Result<(), ShaderError> {
        while self.position < self.words.len() {
            let start = self.position;
            let token = self.word()?;
            if token == 0 {
                break;
            }
            let opcode = token & 0x7FF;
            let length = ((token & INSTRUCTION_LENGTH_MASK) >> INSTRUCTION_LENGTH_SHIFT) as usize;

            if opcode == OP_CUSTOMDATA {
                // A custom-data block carries its own DWORD count in the second
                // word; the opcode token's length field is not used here.
                let count = self.word()? as usize;
                if count < 2 {
                    return Err(malformed("custom-data block without its two header words"));
                }
                let end = start.saturating_add(count);
                if end > self.words.len() {
                    return Err(malformed("custom-data block runs past the program"));
                }
                if token >> 11 == CUSTOMDATA_DCL_IMMEDIATE_CONSTANT_BUFFER {
                    // `dcl_immediateConstantBuffer`: the payload is raw 32-bit
                    // words, four per vec4 entry, indexed by `icb[...]` reads.
                    let payload = self
                        .words
                        .get(start + 2..end)
                        .ok_or_else(|| malformed("custom-data payload lost"))?;
                    let mut rows = Vec::new();
                    for row in payload.chunks_exact(LANES) {
                        let mut lanes = [0u32; LANES];
                        let bytes: Vec<_> = row.iter().copied().collect();
                        lanes.copy_from_slice(&bytes);
                        rows.push(lanes);
                    }
                    self.module.immediate_constants = rows;
                }
                // Every other class (comments, debug info, shader messages) is
                // skipped by length: nothing in it changes what the shader
                // computes.
                self.position = end;
                continue;
            }
            if length == 0 {
                return Err(malformed(format!("opcode {opcode} declares zero length")));
            }
            self.instruction_end = start.saturating_add(length);
            let extended = self.extended_tokens(token)?;
            let stop = self.instruction(opcode, token, length, extended)?;
            let end = start.saturating_add(length);
            if self.position > end {
                return Err(malformed(format!(
                    "opcode {opcode} consumed more tokens than it declares"
                )));
            }
            if end > self.words.len() {
                return Err(malformed(format!(
                    "opcode {opcode} runs past the end of the program"
                )));
            }
            self.position = end;
            if stop {
                break;
            }
        }
        Ok(())
    }

    /// Close the frame stack and hand back the module.
    fn finish(mut self) -> ShaderModule {
        self.close_hull_phase();
        let mut body = Vec::new();
        while let Some(frame) = self.frames.pop() {
            body = close_frame(frame, body);
        }
        self.module.body = body;
        if self.module.stage == ShaderStage::Pixel {
            // What is not declared is not read, and one corner's value will do.
            let read = self
                .declared_inputs
                .iter()
                .fold(0, |read, (register, _)| read | register_bit(*register));
            self.module.flat_inputs |= !read;
        }
        // A container with no signature chunk still declared its registers, and
        // the caller's input layout is built from this list.
        if self.module.inputs.is_empty() {
            self.module.inputs = self
                .declared_inputs
                .iter()
                .map(|(register, mask)| self.synthetic(*register, *mask))
                .collect();
        }
        if self.module.outputs.is_empty() {
            self.module.outputs = self
                .declared_outputs
                .iter()
                .map(|(register, mask)| self.synthetic(*register, *mask))
                .collect();
        }
        // A geometry shader declares its primitive streams in the instruction
        // stream; a module that names only one of the two cannot describe the
        // primitive it consumes or produces, so it carries no layout and the
        // caller refuses it rather than guessing.
        if self.module.stage == ShaderStage::Geometry
            && let (Some(input), Some(output)) = (self.input_primitive, self.output_topology)
        {
            self.module.geometry = Some(GeometryLayout {
                input,
                output,
                max_output_vertices: self.max_output_vertices,
                input_vertices: self.input_vertices.max(input.vertices()),
            });
        }
        // The system values the patch-constant phases wrote, which say which of
        // `o#` holds which tess factor. The container's `PCSG` chunk repeats
        // them; `dxbc::decode` merges the two lists.
        self.module
            .patch_constants
            .clone_from(&self.patch_constants);
        if self.module.stage == ShaderStage::Hull
            && let (Some(domain), Some(partitioning), Some(output_primitive)) = (
                self.hull_domain,
                self.hull_partitioning,
                self.hull_output_primitive,
            )
        {
            // A hull shader's statements live in its phases, not in its root
            // body, so anything left there is unreachable and dropped.
            self.module.body.clear();
            self.module.hull = Some(HullLayout {
                input_control_points: self.hull_input_control_points,
                output_control_points: self.hull_output_control_points,
                domain,
                partitioning,
                output_primitive,
                max_tess_factor: self.hull_max_tess_factor,
                control_point_phase: self.hull_control_point_phase,
                fork_phases: self.hull_fork_phases,
                join_phase: self.hull_join_phase,
                has_join_phase: self.hull_has_join_phase,
                output_register_limit: self.hull_output_register_limit,
            });
        }
        if self.module.stage == ShaderStage::Domain
            && let Some(domain) = self.domain_tessellation_domain
        {
            self.module.domain = Some(DomainLayout {
                control_points: self.domain_control_points.max(1),
                domain,
            });
        }
        self.module
    }

    /// Close the hull phase being decoded, filing its statements where the
    /// layout wants them.
    fn close_hull_phase(&mut self) {
        let body = std::mem::take(&mut self.hull_phase_body);
        match self.hull_phase {
            HsPhase::ControlPoint => self.hull_control_point_phase = body,
            HsPhase::Join => self.hull_join_phase = body,
            HsPhase::Fork => {
                if let Some(last) = self.hull_fork_phases.last_mut() {
                    last.0 = body;
                }
            }
            // A declaration phase carries no statements, and a body outside
            // every phase belongs to no sub-shader.
            HsPhase::None | HsPhase::Decls => {}
        }
        self.hull_phase = HsPhase::None;
    }

    /// A signature entry synthesized from a `dcl_*` operand.
    ///
    /// A `dcl_*` operand carries no component type, and a register the signature
    /// chunk did not name was never typed either: float, as before.
    fn synthetic(&self, register: u32, mask: WriteMask) -> SignatureParam {
        let components = (0..LANES).filter(|bit| mask & (1 << bit) != 0).count() as u8;
        SignatureParam {
            semantic: format!("REG{register}"),
            semantic_index: 0,
            register,
            components: components.max(1),
            mask,
            component: ComponentType::Float,
            buffer: ComponentType::Float,
            slot: super::signature_slot(&format!("REG{register}"), 0, register),
        }
    }

    /// Read the chained extended opcode tokens that follow an opcode token.
    fn extended_tokens(&mut self, token: u32) -> Result<Extended, ShaderError> {
        let mut extended = Extended::default();
        let mut more = token & OPCODE_EXTENDED != 0;
        let mut seen = 0;
        while more {
            seen += 1;
            if seen > 8 {
                return Err(malformed("more than eight chained extended opcode tokens"));
            }
            let word = self.word()?;
            match word & 0x3F {
                // `D3D10_SB_EXTENDED_OPCODE_SAMPLE_CONTROLS`: three 4-bit
                // two's-complement texel offsets.
                1 => {
                    let mut offset = [0i8; LANES];
                    for (lane, shift) in [9u32, 13, 17].into_iter().enumerate() {
                        let nibble = ((word >> shift) & 0xF) as u8;
                        offset[lane] = ((nibble << 4) as i8) >> 4;
                    }
                    extended.offset = Some(offset);
                }
                // `D3D11_SB_EXTENDED_OPCODE_RESOURCE_DIM`, whose stride field
                // doubles as the structured-buffer stride.
                2 => {
                    extended.dimension = Some((word >> 6) & 0x1F);
                    extended.stride = Some((word >> 11) & 0xFFF);
                }
                // Return types and kinds this front end does not need.
                _ => {}
            }
            more = word & OPCODE_EXTENDED != 0;
        }
        Ok(extended)
    }

    /// Consume the next word.
    pub(super) fn word(&mut self) -> Result<u32, ShaderError> {
        let word = self
            .words
            .get(self.position)
            .copied()
            .ok_or_else(|| malformed("instruction stream ended mid-token"))?;
        self.position += 1;
        Ok(word)
    }

    /// Append a statement to the innermost open block.
    fn push(&mut self, statement: IrStmt) {
        // Inside a hull shader's phase there is no block stack to reach: the
        // phase *is* the sub-program, and its statements belong to it.
        if self.hull_phase != HsPhase::None {
            self.hull_phase_body.push(statement);
            return;
        }
        if let Some(frame) = self.frames.last_mut() {
            frame.body.push(statement);
        }
    }
}

/// Close `frame` with `tail` as the part of the body collected after `else`
/// (or the whole body, for a `loop`), returning the enclosing block's body.
fn close_frame(frame: Frame, tail: Vec<IrStmt>) -> Vec<IrStmt> {
    let mut outer = tail;
    match frame.kind {
        FrameKind::Root => {
            let mut body = frame.body;
            body.append(&mut outer);
            return body;
        }
        // `then_body` is only set once `else` was reached; without an `else`
        // everything collected is the then-part.
        FrameKind::If(test) => {
            let (then_body, else_body) = match frame.then_body {
                Some(then_body) => (then_body, frame.body),
                None => (frame.body, Vec::new()),
            };
            outer.push(IrStmt::If {
                test,
                then_body,
                else_body,
            });
        }
        FrameKind::Loop => outer.push(IrStmt::Loop { body: frame.body }),
        FrameKind::Switch {
            selector,
            mut arms,
            open,
        } => {
            // The statements collected after the last `case` are that arm's
            // body; the ones of a `switch` that never opened an arm are dead
            // code the compiler does not emit, so they are dropped.
            if let Some(label) = open {
                arms.push(SwitchCase {
                    value: label,
                    body: frame.body,
                });
            }
            outer.push(IrStmt::Switch {
                selector,
                cases: arms,
            });
        }
    }
    outer
}

impl Tokenizer {
    /// Decode one instruction. Returns `true` when decoding should stop (a
    /// `ret` ended the shader).
    fn instruction(
        &mut self,
        opcode: u32,
        token: u32,
        length: usize,
        extended: Extended,
    ) -> Result<bool, ShaderError> {
        // The operands about to be decoded read their modifiers in this
        // instruction's interpretation.
        self.opcode = opcode;
        match opcode {
            OP_ADD => self.binary(BinOp::Add, token)?,
            OP_AND => self.binary(BinOp::And, token)?,
            OP_CONTINUE => self.push(IrStmt::Continue),
            OP_CONTINUEC => self.continue_if()?,
            // Metal has one precision for these.
            OP_DERIV_RTX | OP_DERIV_RTX_COARSE | OP_DERIV_RTX_FINE => {
                self.unary(UnOp::DerivX, token)?
            }
            OP_DERIV_RTY | OP_DERIV_RTY_COARSE | OP_DERIV_RTY_FINE => {
                self.unary(UnOp::DerivY, token)?
            }
            OP_DISCARD => self.discard(length, token)?,
            OP_DIV => self.binary(BinOp::Div, token)?,
            OP_DP2 => self.dot(2, token)?,
            OP_DP3 => self.dot(3, token)?,
            OP_DP4 => self.dot(LANES as u8, token)?,
            OP_EMIT => self.push(IrStmt::Emit),
            OP_CUT => self.push(IrStmt::Cut),
            OP_EMIT_THEN_CUT => {
                self.push(IrStmt::Emit);
                self.push(IrStmt::Cut);
            }
            OP_DCL_STREAM => self.first_stream()?,
            OP_EMIT_STREAM => {
                self.first_stream()?;
                self.push(IrStmt::Emit);
            }
            OP_CUT_STREAM => {
                self.first_stream()?;
                self.push(IrStmt::Cut);
            }
            OP_EMIT_THEN_CUT_STREAM => {
                self.first_stream()?;
                self.push(IrStmt::Emit);
                self.push(IrStmt::Cut);
            }
            OP_EQ => self.binary(BinOp::Eq, token)?,
            OP_EXP => self.unary(UnOp::Exp2, token)?,
            OP_FRC => self.unary(UnOp::Fract, token)?,
            OP_FTOI => self.convert(ConvertOp::FtoI)?,
            OP_FTOU => self.convert(ConvertOp::FtoU)?,
            OP_GE => self.binary(BinOp::Ge, token)?,
            OP_IADD => self.binary(BinOp::IAdd, token)?,
            OP_IEQ => self.binary(BinOp::IEq, token)?,
            OP_IGE => self.binary(BinOp::IGe, token)?,
            OP_ILT => self.binary(BinOp::ILt, token)?,
            OP_IMAD => self.ternary(TerOp::IMad, token)?,
            OP_IMAX => self.binary(BinOp::IMax, token)?,
            OP_IMIN => self.binary(BinOp::IMin, token)?,
            OP_IMUL | OP_UMUL => self.multiply()?,
            OP_INE => self.binary(BinOp::INe, token)?,
            OP_INEG => {
                // Integer negate: `0 - x` on the bit pattern, so a shader that
                // wrote the result as an integer sees an integer negation.
                let (dest, mask) = self.destination()?;
                let value = self.source()?;
                let bits = IrExpr::Convert {
                    op: ConvertOp::Bitcast,
                    value: Box::new(value),
                };
                let negated = IrExpr::Binary {
                    op: BinOp::ISub,
                    lhs: Box::new(IrExpr::Uint([0; LANES])),
                    rhs: Box::new(bits),
                };
                self.write(dest, mask, negated);
            }
            OP_ISHL => self.binary(BinOp::Shl, token)?,
            OP_ISHR => self.binary(BinOp::ShrI, token)?,
            OP_ITOF => self.convert(ConvertOp::Itof)?,
            OP_LD => self.fetch(false)?,
            OP_LOG => self.unary(UnOp::Log2, token)?,
            OP_LT => self.binary(BinOp::Lt, token)?,
            OP_MAD => self.ternary(TerOp::Mad, token)?,
            OP_MIN => self.binary(BinOp::Min, token)?,
            OP_MAX => self.binary(BinOp::Max, token)?,
            OP_MOV => {
                let (dest, mask) = self.destination()?;
                let value = self.source()?;
                self.write(dest, mask, value);
            }
            OP_MOVC => {
                let (dest, mask) = self.destination()?;
                let a = self.source()?;
                let b = self.source()?;
                let c = self.source()?;
                let value = IrExpr::Ternary {
                    op: TerOp::Select,
                    a: Box::new(a),
                    b: Box::new(b),
                    c: Box::new(c),
                };
                self.write(dest, mask, value);
            }
            OP_MUL => self.binary(BinOp::Mul, token)?,
            OP_NE => self.binary(BinOp::Ne, token)?,
            OP_NOP => {}
            OP_NOT => {
                // SM4 `not` is a per-component 32-bit complement, not a boolean
                // negation.
                let (dest, mask) = self.destination()?;
                let value = self.source()?;
                let bits = IrExpr::Convert {
                    op: ConvertOp::Bitcast,
                    value: Box::new(value),
                };
                let not = IrExpr::Binary {
                    op: BinOp::Xor,
                    lhs: Box::new(bits),
                    rhs: Box::new(IrExpr::Uint([u32::MAX; LANES])),
                };
                self.write(dest, mask, not);
            }
            OP_OR => self.binary(BinOp::Or, token)?,
            OP_RESINFO => self.info(token)?,
            OP_RET => {
                self.push(IrStmt::Return);
                if self.hull_phase != HsPhase::None {
                    self.close_hull_phase();
                    return Ok(false);
                }
                // Inside a block it ends that path only.
                return Ok(self.frames.len() <= 1);
            }
            OP_RETC => {
                let value = self.source()?;
                self.push(IrStmt::If {
                    test: Condition {
                        value,
                        nonzero: token & TEST_NONZERO != 0,
                    },
                    then_body: vec![IrStmt::Return],
                    else_body: Vec::new(),
                });
            }
            OP_ROUND_NE => self.unary(UnOp::RoundNearest, token)?,
            OP_ROUND_NI => self.unary(UnOp::Floor, token)?,
            OP_ROUND_PI => self.unary(UnOp::Ceil, token)?,
            OP_ROUND_Z => self.unary(UnOp::Trunc, token)?,
            OP_RSQ => self.unary(UnOp::Rsq, token)?,
            OP_SAMPLE | OP_SAMPLE_C | OP_SAMPLE_C_LZ | OP_SAMPLE_B => {
                self.sample(opcode, extended)?
            }
            OP_SAMPLE_L => self.sample_level()?,
            OP_SQRT => self.unary(UnOp::Sqrt, token)?,
            OP_SINCOS => {
                let sine = self.destination()?;
                let cosine = self.destination()?;
                let angle = self.source()?;
                let sin = self.saturate(token, unary(UnOp::Sin, angle.clone()));
                let cos = self.saturate(token, unary(UnOp::Cos, angle));
                self.write_both(sine, sin, cosine, cos);
            }
            OP_UDIV => {
                let quotient = self.destination()?;
                let remainder = self.destination()?;
                let left = self.source()?;
                let right = self.source()?;
                let divided = binary(BinOp::UDiv, left.clone(), right.clone());
                let rest = binary(BinOp::URem, left, right);
                self.write_both(quotient, divided, remainder, rest);
            }
            OP_SWAPC => {
                let first = self.destination()?;
                let second = self.destination()?;
                let test = self.source()?;
                let left = self.source()?;
                let right = self.source()?;
                let chosen = select(test.clone(), right.clone(), left.clone());
                let other = select(test, left, right);
                self.write_both(first, chosen, second, other);
            }
            OP_RCP => {
                let (dest, mask) = self.destination()?;
                let value = self.source()?;
                let value = binary(BinOp::Div, IrExpr::Float([1.0; LANES]), value);
                let value = self.saturate(token, value);
                self.write(dest, mask, value);
            }
            OP_F32TOF16 => self.unary(UnOp::F32ToF16, 0)?,
            OP_F16TOF32 => self.unary(UnOp::F16ToF32, 0)?,
            OP_COUNTBITS => self.unary(UnOp::CountBits, 0)?,
            OP_BFREV => self.unary(UnOp::ReverseBits, 0)?,
            OP_FIRSTBIT_LO => self.unary(UnOp::FirstBitLow, 0)?,
            OP_FIRSTBIT_HI | OP_FIRSTBIT_SHI => {
                // Counted from the top, and all ones when there is no such bit.
                // The signed one looks for the first bit unlike the sign.
                let (dest, mask) = self.destination()?;
                let mut value = self.source()?;
                if opcode == OP_FIRSTBIT_SHI {
                    let sign = binary(BinOp::ShrI, value.clone(), IrExpr::Uint([31; LANES]));
                    value = binary(BinOp::Xor, value, sign);
                }
                let place = unary(UnOp::LeadingZeros, value.clone());
                let value = select(value, place, IrExpr::Uint([u32::MAX; LANES]));
                self.write(dest, mask, value);
            }
            OP_UBFE | OP_IBFE => {
                // The field moves to the top, then down, which clears or signs
                // the bits above it.
                let (dest, mask) = self.destination()?;
                let width = self.bit_count()?;
                let offset = self.bit_count()?;
                let value = self.source()?;
                let above = binary(BinOp::ISub, IrExpr::Uint([32; LANES]), width.clone());
                let shift = if opcode == OP_IBFE {
                    BinOp::ShrI
                } else {
                    BinOp::ShrU
                };
                // A field that would end past the top stops there.
                let up = binary(
                    BinOp::IMax,
                    binary(BinOp::ISub, above.clone(), offset.clone()),
                    IrExpr::Uint([0; LANES]),
                );
                let down = binary(BinOp::IMax, above, offset);
                let field = binary(shift, binary(BinOp::Shl, value, up), down);
                let value = select(width, field, IrExpr::Uint([0; LANES]));
                self.write(dest, mask, value);
            }
            OP_BFI => {
                let (dest, mask) = self.destination()?;
                let width = self.bit_count()?;
                let offset = self.bit_count()?;
                let insert = self.source()?;
                let base = self.source()?;
                let one = IrExpr::Uint([1; LANES]);
                let ones = binary(BinOp::ISub, binary(BinOp::Shl, one.clone(), width), one);
                let field = binary(BinOp::Shl, ones, offset.clone());
                let kept = binary(BinOp::Xor, field.clone(), IrExpr::Uint([u32::MAX; LANES]));
                let moved = binary(BinOp::Shl, insert, offset);
                let value = binary(
                    BinOp::Or,
                    binary(BinOp::And, moved, field),
                    binary(BinOp::And, base, kept),
                );
                self.write(dest, mask, value);
            }
            OP_ULT => self.binary(BinOp::ULt, token)?,
            OP_UGE => self.binary(BinOp::UGe, token)?,
            OP_UMAD => self.ternary(TerOp::IMad, token)?,
            OP_UMAX => self.binary(BinOp::UMax, token)?,
            OP_UMIN => self.binary(BinOp::UMin, token)?,
            OP_USHR => self.binary(BinOp::ShrU, token)?,
            OP_UTOF => self.convert(ConvertOp::Utof)?,
            OP_XOR => self.binary(BinOp::Xor, token)?,

            OP_IF => {
                let value = self.source()?;
                self.frames.push(Frame {
                    kind: FrameKind::If(Condition {
                        value,
                        nonzero: token & TEST_NONZERO != 0,
                    }),
                    then_body: None,
                    body: Vec::new(),
                });
            }
            OP_ELSE => {
                if let Some(frame) = self.frames.last_mut() {
                    frame.then_body = Some(std::mem::take(&mut frame.body));
                } else {
                    return Err(malformed("`else` outside an `if`"));
                }
            }
            OP_ENDIF => {
                let Some(frame) = self.frames.pop() else {
                    return Err(malformed("`endif` without an `if`"));
                };
                if !matches!(frame.kind, FrameKind::If(_)) {
                    return Err(malformed("`endif` closed a block that was not an `if`"));
                }
                self.clone_into_parent(close_frame(frame, Vec::new()));
            }
            OP_LOOP => self.frames.push(Frame {
                kind: FrameKind::Loop,
                then_body: None,
                body: Vec::new(),
            }),
            OP_ENDLOOP => {
                let Some(frame) = self.frames.pop() else {
                    return Err(malformed("`endloop` without a `loop`"));
                };
                if !matches!(frame.kind, FrameKind::Loop) {
                    return Err(malformed("`endloop` closed a block that was not a `loop`"));
                }
                self.clone_into_parent(close_frame(frame, Vec::new()));
            }
            OP_BREAK => self.push(IrStmt::Break),
            OP_BREAKC => {
                let value = self.source()?;
                let test = Condition {
                    value,
                    nonzero: token & TEST_NONZERO != 0,
                };
                self.push(IrStmt::If {
                    test,
                    then_body: vec![IrStmt::Break],
                    else_body: Vec::new(),
                });
            }

            OP_SWITCH => {
                let selector = self.source()?;
                self.frames.push(Frame {
                    kind: FrameKind::Switch {
                        selector,
                        arms: Vec::new(),
                        open: None,
                    },
                    then_body: None,
                    body: Vec::new(),
                });
            }
            OP_CASE => {
                let label = self.case_label()?;
                self.open_switch_arm(Some(label))?;
            }
            OP_DEFAULT => {
                // `default` names no label; some assemblers still emit one
                // operand for it, so a longer instruction is drained rather
                // than left to desynchronise the next instruction.
                if length > 1 {
                    drop(self.operand()?);
                }
                self.open_switch_arm(None)?;
            }
            OP_ENDSWITCH => {
                let Some(frame) = self.frames.pop() else {
                    return Err(malformed("`endswitch` without a `switch`"));
                };
                if !matches!(frame.kind, FrameKind::Switch { .. }) {
                    return Err(malformed(
                        "`endswitch` closed a block that was not a `switch`",
                    ));
                }
                self.clone_into_parent(close_frame(frame, Vec::new()));
            }

            OP_HS_DECLS => {
                self.close_hull_phase();
                self.hull_phase = HsPhase::Decls;
            }
            OP_HS_CONTROL_POINT_PHASE => {
                self.close_hull_phase();
                self.hull_phase = HsPhase::ControlPoint;
            }
            OP_HS_FORK_PHASE => {
                self.close_hull_phase();
                self.hull_phase = HsPhase::Fork;
                let instances = self.hull_pending_fork_instances.take().unwrap_or(1);
                self.hull_fork_phases.push((Vec::new(), instances));
            }
            OP_HS_JOIN_PHASE => {
                self.close_hull_phase();
                self.hull_phase = HsPhase::Join;
                self.hull_has_join_phase = true;
            }
            OP_DCL_INPUT_CONTROL_POINT_COUNT => {
                let count = (token & DCL_CONTROL_POINT_COUNT_MASK) >> DCL_CONTROL_POINT_COUNT_SHIFT;
                if self.module.stage == ShaderStage::Domain {
                    self.domain_control_points = count;
                } else {
                    self.hull_input_control_points = count;
                }
            }
            OP_DCL_OUTPUT_CONTROL_POINT_COUNT => {
                self.hull_output_control_points =
                    (token & DCL_CONTROL_POINT_COUNT_MASK) >> DCL_CONTROL_POINT_COUNT_SHIFT;
            }
            OP_DCL_TESS_DOMAIN => {
                let field = (token & DCL_TESS_DOMAIN_MASK) >> DCL_TESS_MODE_SHIFT;
                let Some(domain) = Domain::from_value(field) else {
                    return Err(unsupported(format!(
                        "`dcl_tessellator_domain` value {field}"
                    )));
                };
                if self.module.stage == ShaderStage::Domain {
                    self.domain_tessellation_domain = Some(domain);
                } else {
                    self.hull_domain = Some(domain);
                }
            }
            OP_DCL_TESS_PARTITIONING => {
                let field = (token & DCL_TESS_MODE_MASK) >> DCL_TESS_MODE_SHIFT;
                let Some(partitioning) = Partitioning::from_value(field) else {
                    return Err(unsupported(format!(
                        "`dcl_tessellator_partitioning` value {field}"
                    )));
                };
                self.hull_partitioning = Some(partitioning);
            }
            OP_DCL_TESS_OUTPUT_PRIMITIVE => {
                let field = (token & DCL_TESS_MODE_MASK) >> DCL_TESS_MODE_SHIFT;
                let Some(primitive) = OutputPrimitive::from_value(field) else {
                    return Err(unsupported(format!(
                        "`dcl_tessellator_output_primitive` value {field}"
                    )));
                };
                self.hull_output_primitive = Some(primitive);
            }
            OP_DCL_HS_MAX_TESSFACTOR => {
                // A raw float32 after the opcode token, not an operand.
                self.hull_max_tess_factor = f32::from_bits(self.word()?);
            }
            OP_DCL_HS_FORK_PHASE_INSTANCE_COUNT => {
                let count = self.word()?.max(1);
                match self.hull_fork_phases.last_mut() {
                    Some(last) if self.hull_phase == HsPhase::Fork => last.1 = count,
                    _ => self.hull_pending_fork_instances = Some(count),
                }
            }
            OP_DCL_HS_JOIN_PHASE_INSTANCE_COUNT => {
                // The join phase runs once per patch whatever the declaration
                // says; the count is read to keep the token stream in step.
                let _instances = self.word()?;
            }
            OP_DCL_INDEX_RANGE => {
                // `dcl_indexrange o0.x 3`: the highest register a computed write
                // may reach, which is what sizes the buffer those writes land in.
                let operand = self.operand()?;
                let base = operand
                    .immediate_index(0)
                    .ok_or_else(|| unsupported("a relative `dcl_indexrange` register"))?;
                let count = self.word()?;
                self.hull_output_register_limit = self
                    .hull_output_register_limit
                    .max(base.saturating_add(count));
            }
            OP_DCL_GS_INPUT_PRIMITIVE => {
                let field = (token >> DCL_GS_PRIMITIVE_SHIFT) & DCL_GS_PRIMITIVE_MASK;
                let primitive = match field {
                    // `D3D10_SB_GS_INPUT_PRIMITIVE`.
                    1 => InputPrimitive::Point,
                    2 => InputPrimitive::Line,
                    3 => InputPrimitive::Triangle,
                    6 => InputPrimitive::LineAdjacency,
                    7 => InputPrimitive::TriangleAdjacency,
                    other => {
                        return Err(unsupported(format!(
                            "`dcl_inputprimitive` primitive {other}"
                        )));
                    }
                };
                self.input_primitive = Some(primitive);
            }
            OP_DCL_GS_OUTPUT_TOPOLOGY => {
                let field = (token >> DCL_GS_PRIMITIVE_SHIFT) & DCL_GS_PRIMITIVE_MASK;
                let topology = match field {
                    // `D3D10_SB_PRIMITIVE_TOPOLOGY`: the list values (2, 4)
                    // and the adjacency ones are not legal GS outputs.
                    1 => OutputTopology::PointList,
                    3 => OutputTopology::LineStrip,
                    5 => OutputTopology::TriangleStrip,
                    other => {
                        return Err(unsupported(format!(
                            "`dcl_outputtopology` topology {other}"
                        )));
                    }
                };
                self.output_topology = Some(topology);
            }
            OP_DCL_MAX_OUTPUT_VERTEX_COUNT => {
                // The count is a raw DWORD after the opcode token, not an
                // operand (d3d11TokenizedProgramFormat.hpp).
                if length < 2 {
                    return Err(malformed("`dcl_maxout` without its count"));
                }
                let count = self.word()?;
                if count == 0 {
                    return Err(malformed("`dcl_maxout 0`"));
                }
                self.max_output_vertices = self.max_output_vertices.max(count);
            }
            // `refactoringAllowed`, `enableDoublePrecision`, … are compiler
            // hints; none changes what the lowered program computes.
            OP_DCL_GLOBAL_FLAGS => {}
            OP_DCL_TEMPS => {
                let count = (token & TEMP_COUNT_MASK) >> TEMP_COUNT_SHIFT;
                self.module.temps = self.module.temps.max(count);
            }
            OP_DCL_INDEXABLE_TEMP => {
                let register = self.word()?;
                let rows = self.word()?;
                let first = self.module.indexable_rows;
                let total = first.saturating_add(rows);
                // D3D11 allows a shader 4096 temporary registers of both kinds.
                if rows == 0 || total > 4096 {
                    return Err(malformed("`dcl_indexableTemp` with a bad size"));
                }
                self.indexable.push((register, first, rows));
                self.module.indexable_rows = total;
            }
            OP_DCL_THREAD_GROUP => {
                let packed = self.word()?;
                self.module.thread_group = [
                    (packed & THREAD_GROUP_FIELD).max(1),
                    ((packed >> 10) & THREAD_GROUP_FIELD).max(1),
                    ((packed >> 20) & THREAD_GROUP_FIELD).max(1),
                ];
            }
            OP_DCL_CONSTANT_BUFFER => {
                let register = self.binding_register(&[register::CONSTANT_BUFFER])?;
                if self.module.constant_buffer(register, 0).is_none() {
                    self.module.constant_buffers.push(ConstantBuffer {
                        register,
                        space: 0,
                        registers: 0,
                        name: format!("cb{register}"),
                    });
                }
                // The access pattern in the token (`immediate`, `dynamic`) says
                // how the guest indexes it, not what the shader needs at
                // binding time.
            }
            OP_DCL_SAMPLER => {
                let register = self.binding_register(&[register::SAMPLER])?;
                if !self
                    .module
                    .samplers
                    .iter()
                    .any(|decl| decl.register == register && decl.space == 0)
                {
                    self.module.samplers.push(Sampler {
                        register,
                        space: 0,
                        comparison: false,
                    });
                }
            }
            OP_DCL_RESOURCE => {
                let register = self.binding_register(&[register::RESOURCE])?;
                self.declare_texture(register, extended.dimension);
            }
            OP_DCL_RESOURCE_RAW => {
                let register = self.binding_register(&[register::RESOURCE])?;
                self.declare_uav(register | SRV_BUFFER, UavKind::Raw { stride: 4 });
            }
            OP_DCL_RESOURCE_STRUCTURED => {
                let register = self.binding_register(&[register::RESOURCE])?;
                let stride = self.declared_stride(extended)?;
                self.declare_uav(register | SRV_BUFFER, UavKind::Structured { stride });
            }
            OP_DCL_UAV_TYPED => {
                let register = self.binding_register(&[register::UAV])?;
                let shape = extended
                    .dimension
                    .and_then(super::texture_shape)
                    .unwrap_or(TextureShape::Tex2d);
                self.declare_uav(register, UavKind::Texture(shape));
            }
            OP_DCL_UAV_RAW => {
                let register = self.binding_register(&[register::UAV])?;
                self.declare_uav(
                    register,
                    UavKind::Raw {
                        stride: extended.stride.unwrap_or(4).max(4),
                    },
                );
            }
            OP_DCL_UAV_STRUCTURED => {
                let register = self.binding_register(&[register::UAV])?;
                let stride = self.declared_stride(extended)?;
                self.declare_uav(register, UavKind::Structured { stride });
            }
            OP_DCL_INPUT | OP_DCL_INPUT_SGV | OP_DCL_INPUT_SIV | OP_DCL_INPUT_PS
            | OP_DCL_INPUT_PS_SGV | OP_DCL_INPUT_PS_SIV => {
                if self.module.stage == ShaderStage::Geometry {
                    // `dcl_input v[VertexCount][Register]`: the vertex count is
                    // the first index, which is also how a read names its
                    // vertex.
                    let operand = self.operand()?;
                    if operand.kind == register::INPUT_PRIMITIVE_ID {
                        return Ok(false);
                    }
                    if operand.kind != register::INPUT {
                        return Err(unsupported(format!(
                            "register kind {} where a geometry input declaration was expected",
                            operand.kind
                        )));
                    }
                    let vertices = operand
                        .immediate_index(0)
                        .ok_or_else(|| unsupported("a relative geometry input declaration"))?;
                    let register = operand
                        .immediate_index(1)
                        .ok_or_else(|| unsupported("a relative geometry input register"))?;
                    self.input_vertices = self.input_vertices.max(vertices);
                    self.declared_inputs.push((register, operand.mask));
                    return Ok(false);
                }
                if matches!(self.module.stage, ShaderStage::Hull | ShaderStage::Domain) {
                    // A hull or domain input declaration names one of the
                    // tessellation register files. Only a control point register
                    // is a signature entry; the rest are built-ins the layout
                    // already describes.
                    let operand = self.operand()?;
                    match operand.kind {
                        register::INPUT_CONTROL_POINT | register::INPUT => {
                            let may_be_vertex_first = operand.index1.is_some();
                            let register = if may_be_vertex_first {
                                operand.immediate_index(1)
                            } else {
                                operand.immediate_index(0)
                            };
                            let Some(register) = register else {
                                return Err(unsupported("a relative control point declaration"));
                            };
                            self.declared_inputs.push((register, operand.mask));
                        }
                        register::INPUT_PATCH_CONSTANT
                        | register::INPUT_DOMAIN_POINT
                        | register::OUTPUT_CONTROL_POINT_ID
                        | register::INPUT_FORK_INSTANCE_ID
                        | register::INPUT_JOIN_INSTANCE_ID => {}
                        other => {
                            return Err(unsupported(format!(
                                "register kind {other} in a tessellation input declaration"
                            )));
                        }
                    }
                    return Ok(false);
                }
                // A `dcl_input` operand is an *input* register, which is why it
                // cannot go through `destination`.
                let (register, mask) = self.declared_register(&[register::INPUT])?;
                self.declared_inputs.push((register, mask));
                if opcode == OP_DCL_INPUT_PS
                    && (token >> INTERPOLATION_SHIFT) & INTERPOLATION_FIELD
                        == INTERPOLATION_CONSTANT
                {
                    self.module.flat_inputs |= register_bit(register);
                }
            }
            OP_DCL_OUTPUT_SIV if self.module.stage == ShaderStage::Hull => {
                // `dcl_output_siv o#.mask, <D3D10_SB_NAME>`: in the SM5 token
                // stream a system-value declaration carries one `D3D10_SB_NAME`
                // word whose values 11..=22 identify each individual tess
                // factor edge/inside slot. Map that to `(D3D_NAME, index)` so
                // it matches `PCSG` entries uniformly.
                let (register, mask) = self.declared_register(&[register::OUTPUT])?;
                let sb_name = self.word()?;
                self.declared_outputs.push((register, mask));
                if let Some((system_value, index)) = sb_name_to_tess_factor(sb_name) {
                    self.patch_constants.push(PatchConstant {
                        register,
                        index,
                        system_value,
                        mask,
                    });
                }
            }
            OP_DCL_OUTPUT | OP_DCL_OUTPUT_SGV | OP_DCL_OUTPUT_SIV => {
                let (register, mask) = self.declared_register(&[register::OUTPUT])?;
                self.declared_outputs.push((register, mask));
            }

            OP_LD_UAV_TYPED => self.fetch(true)?,
            OP_STORE_UAV_TYPED => self.store_typed()?,
            OP_LD_RAW => self.buffer_read(true)?,
            OP_LD_STRUCTURED => self.buffer_read(false)?,
            OP_STORE_RAW => self.buffer_store(true)?,
            OP_STORE_STRUCTURED => self.buffer_store(false)?,
            OP_ATOMIC_AND
            | OP_ATOMIC_OR
            | OP_ATOMIC_XOR
            | OP_ATOMIC_CMP_STORE
            | OP_ATOMIC_IADD
            | OP_ATOMIC_IMAX
            | OP_ATOMIC_IMIN
            | OP_ATOMIC_UMAX
            | OP_ATOMIC_UMIN
            | OP_IMM_ATOMIC_IADD
            | OP_IMM_ATOMIC_AND
            | OP_IMM_ATOMIC_OR
            | OP_IMM_ATOMIC_XOR
            | OP_IMM_ATOMIC_EXCH
            | OP_IMM_ATOMIC_CMP_EXCH
            | OP_IMM_ATOMIC_IMAX
            | OP_IMM_ATOMIC_IMIN
            | OP_IMM_ATOMIC_UMAX
            | OP_IMM_ATOMIC_UMIN => self.atomic(opcode)?,
            OP_IMM_ATOMIC_ALLOC | OP_IMM_ATOMIC_CONSUME => {
                // An append/consume counter is state Metal keeps on the
                // buffer's hidden counter, which this front end does not model.
                return Err(unsupported("`imm_atomic_alloc`/`imm_atomic_consume`"));
            }
            // Double precision: every one of these lowers through the soft-float
            // helpers, because Metal has no `f64`.
            OP_DADD => self.double(DoubleOp::Add)?,
            OP_DMAX => self.double(DoubleOp::Max)?,
            OP_DMIN => self.double(DoubleOp::Min)?,
            OP_DMUL => self.double(DoubleOp::Mul)?,
            OP_DEQ => self.double(DoubleOp::Eq)?,
            OP_DGE => self.double(DoubleOp::Ge)?,
            OP_DLT => self.double(DoubleOp::Lt)?,
            OP_DNE => self.double(DoubleOp::Ne)?,
            OP_DMOV => self.double(DoubleOp::Mov)?,
            OP_DMOVC => self.double(DoubleOp::Movc)?,
            OP_DTOF => self.double(DoubleOp::DtoF)?,
            OP_FTOD => self.double(DoubleOp::FtoD)?,
            OP_DDIV => self.double(DoubleOp::Div)?,
            OP_DRCP => self.double(DoubleOp::Rcp)?,
            OP_DTOI => self.double(DoubleOp::DtoI)?,
            OP_DTOU => self.double(DoubleOp::DtoU)?,
            OP_ITOD => self.double(DoubleOp::ItoD)?,
            OP_UTOD => self.double(DoubleOp::UtoD)?,
            OP_DFMA => {
                // A fused multiply-add is one rounding of `a x b + c`. Doing that
                // exactly needs the 106-bit product aligned against the addend in
                // a single accumulator, and the cancellation between them can span
                // more than 160 bits — past the emulation's largest exact frame.
                // Rounding twice would disagree with hardware, so it stays
                // refused rather than approximated.
                return Err(unsupported("`dfma` (a fused double multiply-add)"));
            }
            OP_SYNC => {
                // `sync_uglobal`/`sync_ugroup` order UAV memory; a plain
                // thread-group barrier is what Metal's `threadgroup_barrier`
                // expresses, so only the in-group flag maps onto it.
                self.push(IrStmt::Barrier);
            }
            other => {
                return Err(unsupported(format!("opcode {other}")));
            }
        }
        Ok(false)
    }

    /// A double-precision instruction.
    ///
    /// The operand tokens carry the same component selection as any other
    /// instruction; what a double changes is how it is *read*. A register holds
    /// two doubles — `.xy` and `.zw`, low dword first — so the destination mask
    /// picks which of them the instruction writes and every source's lanes pair
    /// up the same way. A compiler replicates the pair (`.xyxy`, `.zwzw`), which
    /// is what `fxc` emits and what makes an operand's two halves agree.
    ///
    /// `to_naga` lowers the operation twice, once per pair, and composes the two
    /// results into the four lanes the write mask then selects from.
    fn double(&mut self, op: DoubleOp) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let first = self.source()?;
        let second = if op.operands() >= 2 {
            Some(Box::new(self.source()?))
        } else {
            None
        };
        let third = if op.operands() >= 3 {
            Some(Box::new(self.source()?))
        } else {
            None
        };
        self.write(
            dest,
            mask,
            IrExpr::Double {
                op,
                a: Box::new(first),
                b: second,
                c: third,
            },
        );
        Ok(())
    }

    /// The label a `case` names: a 32-bit immediate constant.
    fn case_label(&mut self) -> Result<u32, ShaderError> {
        let operand = self.operand()?;
        if operand.kind != register::IMMEDIATE32 {
            return Err(unsupported(format!(
                "`case` with register kind {} where an immediate label was expected",
                operand.kind
            )));
        }
        operand
            .immediate
            .first()
            .copied()
            .ok_or_else(|| malformed("`case` without a label"))
    }

    /// Open the arm `label` names, closing the one being collected.
    fn open_switch_arm(&mut self, label: Option<u32>) -> Result<(), ShaderError> {
        let Some(frame) = self.frames.last_mut() else {
            return Err(malformed("`case` outside a `switch`"));
        };
        let FrameKind::Switch { arms, open, .. } = &mut frame.kind else {
            return Err(malformed("`case` inside a block that is not a `switch`"));
        };
        if let Some(previous) = open.replace(label) {
            arms.push(SwitchCase {
                value: previous,
                body: std::mem::take(&mut frame.body),
            });
        }
        Ok(())
    }

    /// Move a closed block's statements into the parent frame.
    fn clone_into_parent(&mut self, statements: Vec<IrStmt>) {
        for statement in statements {
            self.push(statement);
        }
    }

    /// `continuec_nz cond`: skip the rest of the loop body when `cond` holds.
    fn continue_if(&mut self) -> Result<(), ShaderError> {
        let value = self.source()?;
        self.push(IrStmt::If {
            test: Condition {
                value,
                nonzero: true,
            },
            then_body: vec![IrStmt::Continue],
            else_body: Vec::new(),
        });
        Ok(())
    }

    /// `discard`, optionally predicated.
    fn discard(&mut self, length: usize, token: u32) -> Result<(), ShaderError> {
        // `discard_z r0.x` and `discard_nz r0.x` carry a condition operand;
        // a bare `discard` does not.
        if length == 1 {
            self.push(IrStmt::Discard);
            return Ok(());
        }
        let value = self.source()?;
        let test = Condition {
            value,
            nonzero: token & TEST_NONZERO != 0,
        };
        self.push(IrStmt::If {
            test,
            then_body: vec![IrStmt::Discard],
            else_body: Vec::new(),
        });
        Ok(())
    }

    /// Record a texture declaration, keeping the shape the `dcl` named.
    fn declare_texture(&mut self, register: u32, dimension: Option<u32>) {
        if self
            .module
            .textures
            .iter()
            .any(|decl| decl.register == register && decl.space == 0)
        {
            return;
        }
        let shape = dimension
            .and_then(super::texture_shape)
            .unwrap_or(TextureShape::Tex2d);
        self.module.textures.push(Texture {
            register,
            space: 0,
            shape,
            arrayed: matches!(dimension, Some(6 | 7 | 9 | 10)),
            depth: false,
        });
    }

    /// The stride a `dcl_*_structured` declares, in bytes: the word after the
    /// register.
    fn declared_stride(&mut self, extended: Extended) -> Result<u32, ShaderError> {
        let stride = if self.position < self.instruction_end {
            self.word()?
        } else {
            extended.stride.unwrap_or(16)
        };
        Ok(stride.max(4))
    }

    /// Record a UAV declaration.
    fn declare_uav(&mut self, register: u32, kind: UavKind) {
        if self
            .module
            .uavs
            .iter()
            .any(|decl| decl.register == register && decl.space == 0)
        {
            return;
        }
        self.module.uavs.push(Uav {
            register,
            space: 0,
            kind,
        });
    }
}

impl Tokenizer {
    /// Record a masked write.
    fn write(&mut self, dest: Option<Dest>, mask: WriteMask, value: IrExpr) {
        let Some(dest) = dest else {
            return;
        };
        if mask == 0 {
            return;
        }
        self.push(IrStmt::Write { dest, mask, value });
    }

    /// `dest = lhs <op> rhs`, with SM4's `_sat` applied to the result.
    fn binary(&mut self, op: BinOp, token: u32) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let lhs = self.source()?;
        let rhs = self.source()?;
        let value = IrExpr::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        };
        let value = self.saturate(token, value);
        self.write(dest, mask, value);
        Ok(())
    }

    /// `imul`/`umul`: the high and the low half of a 64-bit product.
    fn multiply(&mut self) -> Result<(), ShaderError> {
        let (high, _) = self.destination()?;
        if high.is_some() {
            return Err(unsupported("the high half of an integer multiplication"));
        }
        let (dest, mask) = self.destination()?;
        let lhs = self.source()?;
        let rhs = self.source()?;
        self.write(dest, mask, binary(BinOp::IMul, lhs, rhs));
        Ok(())
    }

    /// A shift count or a field width: the low five bits of the operand.
    fn bit_count(&mut self) -> Result<IrExpr, ShaderError> {
        let value = self.source()?;
        Ok(binary(BinOp::And, value, IrExpr::Uint([31; LANES])))
    }

    /// Write the two results of one instruction, both worked out from what the
    /// registers hold before it.
    fn write_both(
        &mut self,
        first: (Option<Dest>, WriteMask),
        first_value: IrExpr,
        second: (Option<Dest>, WriteMask),
        second_value: IrExpr,
    ) {
        if first.0.is_none() || second.0.is_none() {
            self.write(first.0, first.1, first_value);
            self.write(second.0, second.1, second_value);
            return;
        }
        let kept = self.module.temps;
        self.module.temps = kept.saturating_add(1);
        self.write(Some(Dest::Temp(kept)), MASK_ALL, second_value);
        self.write(first.0, first.1, first_value);
        self.write(second.0, second.1, IrExpr::Temp(kept));
    }

    /// `dest = op src`.
    fn unary(&mut self, op: UnOp, token: u32) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let value = self.source()?;
        let value = IrExpr::Unary {
            op,
            value: Box::new(value),
        };
        let value = self.saturate(token, value);
        self.write(dest, mask, value);
        Ok(())
    }

    /// `dest = a <op> b` with three operands (`mad`, `imad`).
    fn ternary(&mut self, op: TerOp, token: u32) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let a = self.source()?;
        let b = self.source()?;
        let c = self.source()?;
        let value = IrExpr::Ternary {
            op,
            a: Box::new(a),
            b: Box::new(b),
            c: Box::new(c),
        };
        let value = self.saturate(token, value);
        self.write(dest, mask, value);
        Ok(())
    }

    /// `dest = dot(lhs, rhs)` over `lanes` components.
    fn dot(&mut self, lanes: u8, token: u32) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let lhs = self.source()?;
        let rhs = self.source()?;
        let value = IrExpr::Dot {
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
            lanes,
        };
        let value = self.saturate(token, value);
        self.write(dest, mask, value);
        Ok(())
    }

    /// `dest = convert(src)`.
    fn convert(&mut self, op: ConvertOp) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let value = self.source()?;
        let value = IrExpr::Convert {
            op,
            value: Box::new(value),
        };
        self.write(dest, mask, value);
        Ok(())
    }

    /// Apply SM4's `_sat` modifier.
    fn saturate(&self, token: u32, value: IrExpr) -> IrExpr {
        if token & INSTRUCTION_SATURATE == 0 {
            return value;
        }
        IrExpr::Unary {
            op: UnOp::Saturate,
            value: Box::new(value),
        }
    }

    /// `sample`, `sample_c`, `sample_c_lz`, `sample_b`.
    fn sample(&mut self, opcode: u32, extended: Extended) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let coord = self.source()?;
        let (resource, lanes) = self.read_binding(&[register::RESOURCE])?;
        let sampler = self.binding_register(&[register::SAMPLER])?;
        let level = match opcode {
            OP_SAMPLE_C_LZ => Level::Zero,
            OP_SAMPLE_B => Level::Bias,
            _ => Level::Implicit,
        };
        let mut lod = None;
        let mut compare = None;
        match opcode {
            OP_SAMPLE_B => lod = Some(Box::new(self.source()?)),
            OP_SAMPLE_C | OP_SAMPLE_C_LZ => {
                compare = Some(Box::new(self.source()?));
                for texture in &mut self.module.textures {
                    texture.depth |= texture.register == resource;
                }
                for declared in &mut self.module.samplers {
                    declared.comparison |= declared.register == sampler;
                }
            }
            _ => {}
        }
        let value = IrExpr::Sample {
            resource,
            sampler,
            coord: Box::new(coord),
            level,
            lod,
            offset: extended.offset,
            compare,
        };
        self.write(dest, mask, swizzle(value, lanes));
        Ok(())
    }

    /// `sample_l`: an explicit mip level.
    fn sample_level(&mut self) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let coord = self.source()?;
        let (resource, lanes) = self.read_binding(&[register::RESOURCE])?;
        let sampler = self.binding_register(&[register::SAMPLER])?;
        let lod = self.source()?;
        let value = IrExpr::Sample {
            resource,
            sampler,
            coord: Box::new(coord),
            level: Level::Exact,
            lod: Some(Box::new(lod)),
            offset: None,
            compare: None,
        };
        self.write(dest, mask, swizzle(value, lanes));
        Ok(())
    }

    /// `ld`: a texel fetch at an integer coordinate, whose last lane is the mip.
    fn fetch(&mut self, uav: bool) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let coord = self.source()?;
        let expected: &[u32] = if uav {
            &[register::UAV]
        } else {
            &[register::RESOURCE]
        };
        let (resource, lanes) = self.read_binding(expected)?;
        let lod = if uav {
            IrExpr::Uint([0; LANES])
        } else {
            swizzle(coord.clone(), [3; LANES])
        };
        let value = IrExpr::Fetch {
            resource,
            coord: Box::new(coord),
            lod: Box::new(lod),
        };
        self.write(dest, mask, swizzle(value, lanes));
        Ok(())
    }

    /// `store_uav_typed`: one texel of a typed UAV.
    ///
    /// The destination operand names the UAV register rather than a temp, so it
    /// is decoded as a binding and the *value* operand carries the write mask.
    fn store_typed(&mut self) -> Result<(), ShaderError> {
        let register = self.binding_register(&[register::UAV])?;
        let coord = self.source()?;
        let value = self.source()?;
        self.push(IrStmt::StoreTexture {
            register,
            coord,
            mask: MASK_ALL,
            value,
        });
        Ok(())
    }

    /// `resinfo`: dimensions in `xyz`, mip count in `w`.
    fn info(&mut self, token: u32) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        // The mip level operand is read for stream alignment; the query itself
        // reports the resource's mip count alongside its dimensions.
        let _level = self.source()?;
        let (resource, lanes) = self.read_binding(&[register::RESOURCE])?;
        // `resinfo_uint` returns the dimensions as integers and plain `resinfo`
        // as floats; the opcode token's return-type field is the difference.
        let integer = (token & RESINFO_RETURN_TYPE_MASK) >> RESINFO_RETURN_TYPE_SHIFT == 2;
        let value = IrExpr::Info {
            resource,
            kind: InfoKind::Dimensions,
            integer,
        };
        self.write(dest, mask, swizzle(value, lanes));
        Ok(())
    }

    /// `ld_raw` (byte addressed) or `ld_structured` (element addressed).
    fn buffer_read(&mut self, raw: bool) -> Result<(), ShaderError> {
        let (dest, mask) = self.destination()?;
        let (element, offset) = if raw {
            let address = self.source()?;
            (address, None)
        } else {
            let element = self.source()?;
            let offset = self.source()?;
            (element, Some(offset))
        };
        let (register, lanes) = self.read_buffer_binding()?;
        let word = self.word_address(register, element, raw, offset)?;
        let value = IrExpr::BufferRead {
            register,
            word: Box::new(word),
        };
        self.write(dest, mask, swizzle(value, lanes));
        Ok(())
    }

    /// `store_raw` (byte addressed) or `store_structured` (element addressed).
    fn buffer_store(&mut self, raw: bool) -> Result<(), ShaderError> {
        let target = self.operand()?;
        if target.kind != register::UAV {
            return Err(unsupported(format!(
                "a store to register kind {}",
                target.kind
            )));
        }
        let register = target
            .register()
            .ok_or_else(|| unsupported("relative resource binding"))?;
        let mask = target.mask;
        let (element, offset) = if raw {
            let address = self.source()?;
            (address, None)
        } else {
            let element = self.source()?;
            let offset = self.source()?;
            (element, Some(offset))
        };
        let value = self.source()?;
        let word = self.word_address(register, element, raw, offset)?;
        if !self
            .module
            .uavs
            .iter()
            .any(|uav| uav.register == register && uav.space == 0)
        {
            // A store to an undeclared UAV still needs a binding; declare it as
            // a 16-byte-stride structured buffer so the address math holds.
            self.module.uavs.push(Uav {
                register,
                space: 0,
                kind: UavKind::Structured { stride: 16 },
            });
        }
        self.push(IrStmt::StoreBuffer {
            register,
            word,
            mask,
            value,
        });
        Ok(())
    }

    /// A UAV read-modify-write: `atomic_*` or `imm_atomic_*`.
    ///
    /// The operand order is the tokenized format's: an optional destination
    /// register that receives the *pre-operation* value, the `u#` register, the
    /// address, the comparison operand for the compare forms, then the value.
    /// `imm_atomic_alloc`/`imm_atomic_consume` are refused by the dispatcher,
    /// because they address a counter rather than an element.
    fn atomic(&mut self, opcode: u32) -> Result<(), ShaderError> {
        let op = match opcode {
            OP_ATOMIC_AND | OP_IMM_ATOMIC_AND => AtomicOp::And,
            OP_ATOMIC_OR | OP_IMM_ATOMIC_OR => AtomicOp::Or,
            OP_ATOMIC_XOR | OP_IMM_ATOMIC_XOR => AtomicOp::Xor,
            OP_ATOMIC_IADD | OP_IMM_ATOMIC_IADD => AtomicOp::Add,
            OP_ATOMIC_IMAX | OP_IMM_ATOMIC_IMAX => AtomicOp::IMax,
            OP_ATOMIC_IMIN | OP_IMM_ATOMIC_IMIN => AtomicOp::IMin,
            OP_ATOMIC_UMAX | OP_IMM_ATOMIC_UMAX => AtomicOp::UMax,
            OP_ATOMIC_UMIN | OP_IMM_ATOMIC_UMIN => AtomicOp::UMin,
            OP_ATOMIC_CMP_STORE | OP_IMM_ATOMIC_CMP_EXCH => AtomicOp::CompareExchange,
            OP_IMM_ATOMIC_EXCH => AtomicOp::Exchange,
            other => return Err(unsupported(format!("atomic opcode {other}"))),
        };
        // Only the `imm_` forms hand back the value from before.
        let (dest, mask) = if opcode >= OP_IMM_ATOMIC_ALLOC {
            self.destination()?
        } else {
            (None, 0)
        };
        let register = self.binding_register(&[register::UAV])?;
        if self.uav_is_typed(register) {
            // A typed UAV is addressed by texel coordinate, and the word
            // arithmetic below would pick a different element.
            return Err(unsupported(format!("an atomic on typed UAV u{register}")));
        }
        let raw = self.uav_is_raw(register);
        let element = self.source()?;
        let compare = if op.takes_compare() {
            Some(self.source()?)
        } else {
            None
        };
        let value = self.source()?;
        let word = self.word_address(register, element, raw, None)?;
        self.declare_buffer_uav(register);
        self.module.note_atomic_uav(register, op.is_signed());
        let result = match dest {
            // `imm_atomic_exch` must name a register: the exchange's whole
            // point is the value it hands back.
            None if op == AtomicOp::Exchange => {
                return Err(unsupported("`imm_atomic_exch` without a destination"));
            }
            None => None,
            Some(dest) => Some((dest, mask)),
        };
        self.push(IrStmt::Atomic {
            register,
            word,
            op,
            value,
            compare,
            result,
        });
        Ok(())
    }

    /// Whether UAV `register` is declared as a raw (byte-addressed) buffer.
    fn uav_is_raw(&self, register: u32) -> bool {
        self.module
            .uavs
            .iter()
            .find(|uav| uav.register == register && uav.space == 0)
            .is_some_and(|uav| matches!(uav.kind, UavKind::Raw { .. }))
    }

    /// Whether UAV `register` is declared as a typed texture view.
    fn uav_is_typed(&self, register: u32) -> bool {
        self.module
            .uavs
            .iter()
            .find(|uav| uav.register == register && uav.space == 0)
            .is_some_and(|uav| matches!(uav.kind, UavKind::Texture(_)))
    }

    /// Declare UAV `register` as a structured buffer when the bytecode uses it
    /// without declaring it, so the binding and the address math still hold.
    fn declare_buffer_uav(&mut self, register: u32) {
        if self
            .module
            .uavs
            .iter()
            .any(|uav| uav.register == register && uav.space == 0)
        {
            return;
        }
        self.module.uavs.push(Uav {
            register,
            space: 0,
            kind: UavKind::Structured { stride: 16 },
        });
    }

    /// Convert a buffer address into a 32-bit word index.
    fn word_address(
        &mut self,
        register: u32,
        element: IrExpr,
        raw: bool,
        offset: Option<IrExpr>,
    ) -> Result<IrExpr, ShaderError> {
        let mut word = if raw {
            // A byte address: the word is the address shifted down by two.
            IrExpr::Binary {
                op: BinOp::ShrU,
                lhs: Box::new(element),
                rhs: Box::new(IrExpr::Uint([2; LANES])),
            }
        } else {
            let stride = self
                .module
                .uavs
                .iter()
                .find(|uav| uav.register == register && uav.space == 0)
                .map(|uav| match uav.kind {
                    UavKind::Structured { stride } | UavKind::Raw { stride } => stride,
                    UavKind::Texture(_) => 4,
                })
                .unwrap_or(16);
            let words_per_element = (stride.max(4) / 4).max(1);
            if words_per_element == 1 {
                element
            } else {
                IrExpr::Binary {
                    op: BinOp::IMul,
                    lhs: Box::new(element),
                    rhs: Box::new(IrExpr::Uint([words_per_element; LANES])),
                }
            }
        };
        if let Some(offset) = offset {
            // The byte offset within the element, in words.
            let words = IrExpr::Binary {
                op: BinOp::ShrU,
                lhs: Box::new(offset),
                rhs: Box::new(IrExpr::Uint([2; LANES])),
            };
            word = IrExpr::Binary {
                op: BinOp::IAdd,
                lhs: Box::new(word),
                rhs: Box::new(words),
            };
        }
        Ok(word)
    }
}

/// Map a `D3D10_SB_NAME` from `dcl_output_siv` (values 11..=22) to the
/// `(D3D_NAME, semantic_index)` pair used by `PCSG` and [`PatchConstant`].
const fn sb_name_to_tess_factor(sb_name: u32) -> Option<(u32, u32)> {
    match sb_name {
        // D3D11_SB_NAME_FINAL_QUAD_{U_EQ_0,V_EQ_0,U_EQ_1,V_EQ_1}_EDGE_TESSFACTOR
        11..=14 => Some((11, sb_name - 11)),
        // D3D11_SB_NAME_FINAL_QUAD_{U,V}_INSIDE_TESSFACTOR
        15..=16 => Some((12, sb_name - 15)),
        // D3D11_SB_NAME_FINAL_TRI_{U,V,W}_EQ_0_EDGE_TESSFACTOR
        17..=19 => Some((13, sb_name - 17)),
        // D3D11_SB_NAME_FINAL_TRI_INSIDE_TESSFACTOR
        20 => Some((14, 0)),
        // D3D11_SB_NAME_FINAL_LINE_DETAIL_TESSFACTOR
        21 => Some((15, 0)),
        // D3D11_SB_NAME_FINAL_LINE_DENSITY_TESSFACTOR
        22 => Some((16, 0)),
        _ => None,
    }
}
