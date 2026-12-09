//! The D3D9 pixel-shader interpreter (`ps_2_x` and `ps_3_0`).

use super::flow::{BlockState, FlowMap, FlowState, compare};
use super::operand::{
    component, int_component, read_operand, read_operand_i32, read_three, read_two, write_operand,
};
use super::sample::{TextureStage, sample_texture, sample_texture_mip};
use crate::color::unpack_rgba_unit;
use crate::d3d9_shader::{
    D3DDECLUSAGE_COLOR, D3DDECLUSAGE_TEXCOORD, MISC_VFACE, MISC_VPOS, Operand, PS_COLOROUT_COUNT,
    PS_CONST_COUNT, PS_INPUT_COUNT, PS_SAMPLER_COUNT, PS_TEMP_COUNT, PS_TEXCOORD_COUNT, PsInputs,
    PsInstruction, PsOp, RegType, Semantic, VS_INT_CONST_COUNT,
};

// ── PS interpreter (fragment stage) ────────────────────────────────────

/// The screen-space gradients of the interpolated fragment attributes.
///
/// The rasterizer interpolates a fragment's attributes from the triangle's
/// vertices, so each interpolant has a well-defined (affine, barycentric)
/// derivative along x and y — that is what `dsx`/`dsy` report for an operand
/// reading an interpolated register. A value the shader computed into a
/// temporary the shader computed is not tracked (its gradient reads zero); the
/// GPU path reports the true per-pixel derivative for those, and this
/// documented approximation is the software reference's half of that contract.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PsGradients {
    /// `[d/dx, d/dy]` of the diffuse color (`v0`).
    pub color: [[f32; 4]; 2],
    /// `[d/dx, d/dy]` of texture-coordinate set 0 (`t0`).
    pub uv: [[f32; 4]; 2],
}

/// Executable pixel-shader program for one draw: the tokenized instructions
/// plus the constant and sampler state resolved at the draw boundary.
///
/// `constants` is copied per draw (256 float4s); `instructions` and `samplers`
/// borrow the bound shader record and texture records, which outlive the
/// rasterization call.
#[derive(Debug)]
pub struct PsProgram<'a> {
    /// Tokenized instructions (borrowed from the bound shader record).
    pub instructions: &'a [PsInstruction],
    /// Constant registers `c0..c255` (`SetPixelShaderConstantF` + `def`).
    pub constants: [[f32; 4]; PS_CONST_COUNT],
    /// Sampler registers `s0..s3` → the bound texture stage (None = unbound).
    pub samplers: [Option<&'a TextureStage<'a>>; PS_SAMPLER_COUNT],
    /// The `v#` inputs a `ps_3_0` shader declared (empty for `ps_2_x`).
    pub inputs: PsInputs,
}

/// Per-fragment interpolated inputs to the pixel shader.
#[derive(Debug, Clone, Copy)]
pub struct PsFragmentInput {
    /// `v0` in `ps_2_x` — interpolated diffuse color (0..1 per channel, RGBA).
    pub v0: [f32; 4],
    /// `v1` in `ps_2_x` — specular color (unbound in the current FVF pipeline
    /// → 0).
    pub v1: [f32; 4],
    /// `t0` — interpolated texture-coordinate set 0 (`u, v, 0, 1`).
    pub t0: [f32; 4],
    /// `vPos` — the fragment's device-space position (`x, y, z, 1/w`), which a
    /// `ps_3_0` shader reads after `dcl vPos`.
    pub pos: [f32; 4],
    /// `vFace` — +1 for a front-facing fragment, -1 for a back-facing one.
    pub face: f32,
    /// The interpolants' screen-space gradients (`dsx`/`dsy` sources).
    pub gradients: PsGradients,
}

impl PsFragmentInput {
    /// A fragment at the origin of a front-facing triangle with no gradients —
    /// the `ps_2_x` calling convention, where `ps.rs`'s callers supplied
    /// only `v0`/`v1`/`t0`.
    #[must_use]
    pub fn new(v0: [f32; 4], v1: [f32; 4], t0: [f32; 4]) -> Self {
        Self {
            v0,
            v1,
            t0,
            pos: [0.0; 4],
            face: 1.0,
            gradients: PsGradients::default(),
        }
    }
}

/// The `ps_3_0` per-fragment register file.
struct PsRegisters {
    temp: [[f32; 4]; PS_TEMP_COUNT],
    constants: [[f32; 4]; PS_CONST_COUNT],
    /// `v0..v15` — the registers the shader's `dcl` declarations filled.
    input: [[f32; 4]; PS_INPUT_COUNT],
    /// The declarations that chose each `v#`'s interpolant (`dsx`/`dsy` read
    /// the same mapping to find a source's gradient).
    inputs: PsInputs,
    /// `t0..t7` (only `t0` is interpolated; the rest read `(0,0,0,1)`).
    texcoord: [[f32; 4]; PS_TEXCOORD_COUNT],
    /// `oC0..oC15` — the fragment outputs (only `oC0` feeds the pipeline).
    color_out: [[f32; 4]; PS_COLOROUT_COUNT],
    /// `i0..i15`/`aL` — the integer file the `loop`/`rep` counters live in.
    int_regs: [[i32; 4]; VS_INT_CONST_COUNT],
    /// `p0` — predicate register (`setp` / predication / `breakp`).
    pred: [f32; 4],
    /// `vPos` — the fragment's device-space position.
    v_pos: [f32; 4],
    /// `vFace` — +1 front-facing, -1 back-facing.
    v_face: f32,
    /// The interpolants' gradients (`dsx`/`dsy`).
    gradients: PsGradients,
}

/// The register-file mapping: which `RegType` reads/writes which storage. The
/// operand readers/writers live in [`super::operand`] and are generic over
/// this trait; this impl is the pixel stage's only operand code.
impl super::operand::ShaderRegisters for PsRegisters {
    fn fetch(&self, reg_type: RegType, index: usize) -> [f32; 4] {
        match reg_type {
            RegType::Temp => self.temp.get(index).copied().unwrap_or([0.0; 4]),
            RegType::Const => self.constants.get(index).copied().unwrap_or([0.0; 4]),
            RegType::Input => self.input.get(index).copied().unwrap_or([0.0; 4]),
            RegType::Texture => self.texcoord.get(index).copied().unwrap_or([0.0; 4]),
            // `i#` reads its stored int4 as floats (D3D9's int→float source
            // conversion); `aL` is the same file's first slot.
            RegType::Loop | RegType::AddrLoop => {
                let ints = self.int_regs.get(index).copied().unwrap_or([0; 4]);
                [
                    ints[0] as f32,
                    ints[1] as f32,
                    ints[2] as f32,
                    ints[3] as f32,
                ]
            }
            RegType::Predicate => self.pred,
            // `dcl vPos` / `dcl vFace` — the misc fragment inputs.
            RegType::Misc => match index {
                i if i == usize::from(MISC_VPOS) => self.v_pos,
                i if i == usize::from(MISC_VFACE) => [self.v_face; 4],
                _ => [0.0; 4],
            },
            // ColorOut / Sampler / Other as a source is not valid ps bytecode.
            _ => [0.0; 4],
        }
    }

    fn fetch_i32(&self, index: usize) -> [i32; 4] {
        self.int_regs.get(index).copied().unwrap_or([0; 4])
    }

    fn effective_index(&self, op: &Operand) -> usize {
        // ps_2_x and ps_3_0 have no relative addressing of the register files
        // the interpreter models (the address register is vs-only here).
        usize::from(op.reg_num)
    }

    fn slot(&mut self, reg_type: RegType, index: usize) -> Option<&mut [f32; 4]> {
        match reg_type {
            RegType::Temp => self.temp.get_mut(index),
            // `oDepth` writes are stored nowhere — the fragment depth is still
            // the interpolated z (documented; the depth output is deferred).
            RegType::ColorOut => self.color_out.get_mut(index),
            RegType::Predicate => Some(&mut self.pred),
            _ => None,
        }
    }
}
/// Convert a `0xAARRGGBB` texel to the shader's `[r, g, b, a]` 0..1 float4.
#[must_use]
pub(super) fn texel_to_float4(texel: u32) -> [f32; 4] {
    unpack_rgba_unit(texel)
}
/// Convert a `0xAARRGGBB` diffuse color to the shader's `[r, g, b, a]` float4.
#[must_use]
pub(super) fn color_to_float4(color: u32) -> [f32; 4] {
    texel_to_float4(color)
}

/// The value a declared `v#` register carries.
///
/// A `ps_3_0` shader names the interpolant it wants with `dcl_<usage><index>`;
/// the pipeline carries one diffuse color and one texture-coordinate set, so
/// `COLOR0` is the diffuse, `TEXCOORD0` the coordinate set, and every other
/// semantic (or a higher index) reads its D3D9 default — the GPU path feeds
/// the same declaration set from its varyings.
#[must_use]
fn declared_input(semantic: Option<Semantic>, input: &PsFragmentInput) -> [f32; 4] {
    match semantic {
        Some(Semantic {
            usage: D3DDECLUSAGE_TEXCOORD,
            usage_index: 0,
        }) => input.t0,
        // Only one texture-coordinate set is interpolated; a higher index
        // reads D3D9's default coordinate.
        Some(Semantic {
            usage: D3DDECLUSAGE_TEXCOORD,
            ..
        }) => [0.0, 0.0, 0.0, 1.0],
        Some(Semantic {
            usage: D3DDECLUSAGE_COLOR,
            usage_index: 0,
        }) => input.v0,
        // The specular (COLOR1) output is unbound in this pipeline.
        Some(Semantic {
            usage: D3DDECLUSAGE_COLOR,
            ..
        }) => [0.0; 4],
        _ => [0.0; 4],
    }
}

/// The `v0..v15` register file for one fragment.
///
/// A shader-model-3 pixel shader reads only the registers it declared; a
/// shader-model-2 shader declares no `v#` at all and keeps the historical
/// mapping (`v0` = diffuse, `v1` = specular).
#[must_use]
fn pixel_inputs(inputs: &PsInputs, input: &PsFragmentInput) -> [[f32; 4]; PS_INPUT_COUNT] {
    let mut registers = [[0.0; 4]; PS_INPUT_COUNT];
    if inputs.semantics.iter().all(Option::is_none) {
        if let Some(slot) = registers.first_mut() {
            *slot = input.v0;
        }
        if let Some(slot) = registers.get_mut(1) {
            *slot = input.v1;
        }
        return registers;
    }
    for (index, slot) in registers.iter_mut().enumerate() {
        *slot = declared_input(inputs.semantic(index), input);
    }
    registers
}

/// The `t0..t7` register file: `t0` is the interpolated set, the rest read
/// `(0, 0, 0, 1)` (D3D9's default for an undeclared coordinate set).
#[must_use]
fn pixel_texcoords(input: &PsFragmentInput) -> [[f32; 4]; PS_TEXCOORD_COUNT] {
    let mut registers = [[0.0, 0.0, 0.0, 1.0]; PS_TEXCOORD_COUNT];
    if let Some(slot) = registers.first_mut() {
        *slot = input.t0;
    }
    registers
}

/// The screen-space gradient (`axis` 0 = x, 1 = y) of a source operand, from
/// the interpolants' gradients.
///
/// A source that reads an interpolated register reports that interpolant's
/// gradient, swizzled the way the operand reads it; anything else (a temporary
/// the shader computed, a constant, `vPos`) has no tracked gradient and reads
/// zero — see [`PsGradients`].
#[must_use]
fn operand_gradient(regs: &PsRegisters, op: &Operand, axis: usize) -> [f32; 4] {
    let gradient = match op.reg_type {
        RegType::Texture if op.reg_num == 0 => regs.gradients.uv,
        RegType::Input => {
            match regs
                .inputs
                .semantic(usize::from(op.reg_num))
                .map(|s| s.usage)
            {
                Some(D3DDECLUSAGE_TEXCOORD) => regs.gradients.uv,
                Some(D3DDECLUSAGE_COLOR) => regs.gradients.color,
                _ => [[0.0; 4]; 2],
            }
        }
        _ => [[0.0; 4]; 2],
    };
    let value = gradient.get(axis).copied().unwrap_or([0.0; 4]);
    super::operand::apply_swizzle(value, op.swizzle)
}

/// Execute a pixel shader for one fragment; `None` = `texkill` discarded it.
///
/// The register files are the Shader Model 3.0 ones (`r0..r31`,
/// `c0..c255`, `v0..v15`, `t0..t7`, `i0..i15`/`aL`, `p0`, `vPos`, `vFace`,
/// `oC0..oC15`); a ps_2_x shader simply reaches fewer of them. The `v#`
/// registers are filled from the shader's `dcl` declarations
/// ([`PsInputs`]), so `dcl_texcoord0 v0` reads the interpolated coordinate set
/// and `dcl_color0 v1` the diffuse color — an undeclared register reads zero.
///
/// Semantics follow the ps_2_0 spec (op operand order: `slt dst, a, b` is
/// `(a < b)`, `sge` is `(a >= b)`, `lrp dst, a, b, c` is `a*b + (1-a)*c`,
/// `cmp dst, a, b, c` is `(a >= 0) ? b : c`; `rcp`/`rsq`/`dp3`/`dp4` replicate
/// their scalar result to all four channels; `exp`/`log` compute only the x
/// channel and copy yzw). Domain edges use plain IEEE f32 arithmetic, which
/// matches the hardware contract: `rcp(0) = +inf`, `rsq(0) = +inf`,
/// `rsq(x<0) = 1/sqrt(|x|)`, `log2(0) = -inf`, `log2(x<0) = NaN`. The
/// ps_2_a/b additions run too: `texldp` divides the uv by the coordinate's w
/// before sampling, `texldb` passes the w as a mip bias (a no-op on the
/// single-level point sampler, documented), `dp2add`, and the block flow
/// control (`if`/`ifc`/`else`/`endif`, `rep`/`endrep`, `break`/`breakc`,
/// `loop`/`endloop`, `setp` + predication).
#[must_use]
pub fn run_pixel_shader(program: &PsProgram<'_>, input: &PsFragmentInput) -> Option<[f32; 4]> {
    let mut regs = PsRegisters {
        temp: [[0.0; 4]; PS_TEMP_COUNT],
        constants: program.constants,
        input: pixel_inputs(&program.inputs, input),
        inputs: program.inputs,
        texcoord: pixel_texcoords(input),
        color_out: [[0.0; 4]; PS_COLOROUT_COUNT],
        int_regs: [[0; 4]; VS_INT_CONST_COUNT],
        pred: [0.0; 4],
        // `dcl vPos` / `dcl vFace` gate the misc inputs: D3D9 requires the
        // declaration, and an undeclared register reads zero.
        v_pos: if program.inputs.v_pos {
            input.pos
        } else {
            [0.0; 4]
        },
        v_face: if program.inputs.v_face {
            input.face
        } else {
            0.0
        },
        gradients: input.gradients,
    };
    let flow = FlowMap::build(program.instructions);
    let mut state = FlowState::default();
    let mut pc: usize = 0;

    while let Some(instr) = program.instructions.get(pc) {
        state.steps = state.steps.saturating_add(1);
        if state.steps > super::flow::MAX_SHADER_STEPS {
            break;
        }
        // Predication: the instruction runs only while p0.x != 0.
        if instr.predicated && component(regs.pred, 0) == 0.0 {
            pc = pc.saturating_add(1);
            continue;
        }
        // `texkill` discards the fragment; every other arm falls through or
        // jumps (Some(target) from a flow-control arm).
        let mut discard = false;
        let jump = match instr.op {
            PsOp::End => break,
            PsOp::Nop | PsOp::Def | PsOp::Dcl | PsOp::DefB | PsOp::DefI | PsOp::Label => None,
            PsOp::Mov => {
                if let Some(dst) = &instr.dst
                    && let Some(src) = instr.srcs.first()
                {
                    let value = read_operand(&regs, src);
                    write_operand(&mut regs, dst, value);
                }
                None
            }
            PsOp::Add => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]],
                    );
                }
                None
            }
            PsOp::Sub => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]],
                    );
                }
                None
            }
            PsOp::Mad => {
                if let Some(dst) = &instr.dst {
                    let [a, b, c] = read_three(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [
                            a[0] * b[0] + c[0],
                            a[1] * b[1] + c[1],
                            a[2] * b[2] + c[2],
                            a[3] * b[3] + c[3],
                        ],
                    );
                }
                None
            }
            PsOp::Mul => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [a[0] * b[0], a[1] * b[1], a[2] * b[2], a[3] * b[3]],
                    );
                }
                None
            }
            PsOp::Rcp => {
                if let Some(dst) = &instr.dst
                    && let Some(src) = instr.srcs.first()
                {
                    let reciprocal = 1.0 / component(read_operand(&regs, src), 0);
                    write_operand(
                        &mut regs,
                        dst,
                        [reciprocal, reciprocal, reciprocal, reciprocal],
                    );
                }
                None
            }
            PsOp::Rsq => {
                if let Some(dst) = &instr.dst
                    && let Some(src) = instr.srcs.first()
                {
                    let reciprocal = 1.0 / component(read_operand(&regs, src), 0).abs().sqrt();
                    write_operand(
                        &mut regs,
                        dst,
                        [reciprocal, reciprocal, reciprocal, reciprocal],
                    );
                }
                None
            }
            PsOp::Dp3 => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
                    write_operand(&mut regs, dst, [dot, dot, dot, dot]);
                }
                None
            }
            PsOp::Dp4 => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
                    write_operand(&mut regs, dst, [dot, dot, dot, dot]);
                }
                None
            }
            PsOp::Min => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [
                            a[0].min(b[0]),
                            a[1].min(b[1]),
                            a[2].min(b[2]),
                            a[3].min(b[3]),
                        ],
                    );
                }
                None
            }
            PsOp::Max => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [
                            a[0].max(b[0]),
                            a[1].max(b[1]),
                            a[2].max(b[2]),
                            a[3].max(b[3]),
                        ],
                    );
                }
                None
            }
            PsOp::Slt => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [
                            if a[0] < b[0] { 1.0 } else { 0.0 },
                            if a[1] < b[1] { 1.0 } else { 0.0 },
                            if a[2] < b[2] { 1.0 } else { 0.0 },
                            if a[3] < b[3] { 1.0 } else { 0.0 },
                        ],
                    );
                }
                None
            }
            PsOp::Sge => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [
                            if a[0] >= b[0] { 1.0 } else { 0.0 },
                            if a[1] >= b[1] { 1.0 } else { 0.0 },
                            if a[2] >= b[2] { 1.0 } else { 0.0 },
                            if a[3] >= b[3] { 1.0 } else { 0.0 },
                        ],
                    );
                }
                None
            }
            PsOp::Exp => {
                if let Some(dst) = &instr.dst
                    && let Some(src) = instr.srcs.first()
                {
                    let [sx, sy, sz, sw] = read_operand(&regs, src);
                    write_operand(&mut regs, dst, [2.0_f32.powf(sx), sy, sz, sw]);
                }
                None
            }
            PsOp::Log => {
                if let Some(dst) = &instr.dst
                    && let Some(src) = instr.srcs.first()
                {
                    let [sx, sy, sz, sw] = read_operand(&regs, src);
                    write_operand(&mut regs, dst, [sx.log2(), sy, sz, sw]);
                }
                None
            }
            PsOp::Lrp => {
                if let Some(dst) = &instr.dst {
                    let [a, b, c] = read_three(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [
                            a[0] * b[0] + (1.0 - a[0]) * c[0],
                            a[1] * b[1] + (1.0 - a[1]) * c[1],
                            a[2] * b[2] + (1.0 - a[2]) * c[2],
                            a[3] * b[3] + (1.0 - a[3]) * c[3],
                        ],
                    );
                }
                None
            }
            PsOp::Frc => {
                if let Some(dst) = &instr.dst
                    && let Some(src) = instr.srcs.first()
                {
                    let [x, y, z, w] = read_operand(&regs, src);
                    write_operand(
                        &mut regs,
                        dst,
                        [x - x.floor(), y - y.floor(), z - z.floor(), w - w.floor()],
                    );
                }
                None
            }
            PsOp::Cmp => {
                if let Some(dst) = &instr.dst {
                    let [a, b, c] = read_three(&regs, &instr.srcs);
                    write_operand(
                        &mut regs,
                        dst,
                        [
                            if a[0] >= 0.0 { b[0] } else { c[0] },
                            if a[1] >= 0.0 { b[1] } else { c[1] },
                            if a[2] >= 0.0 { b[2] } else { c[2] },
                            if a[3] >= 0.0 { b[3] } else { c[3] },
                        ],
                    );
                }
                None
            }
            PsOp::Dp2Add => {
                if let Some(dst) = &instr.dst {
                    let [a, b, c] = read_three(&regs, &instr.srcs);
                    let dot = a[0] * b[0] + a[1] * b[1] + component(c, 0);
                    write_operand(&mut regs, dst, [dot, dot, dot, dot]);
                }
                None
            }
            PsOp::Tex => {
                // texld rD, tN, sM — sample sampler sM at (tN.x, tN.y).
                if let Some(dst) = &instr.dst
                    && let Some(uv_src) = instr.srcs.first()
                {
                    let [u, v, _, _] = read_operand(&regs, uv_src);
                    let texel = instr
                        .srcs
                        .get(1)
                        .and_then(|sampler| program.samplers.get(usize::from(sampler.reg_num)))
                        .and_then(|stage| *stage)
                        .map_or(0, |stage| sample_texture(stage, u, v));
                    write_operand(&mut regs, dst, texel_to_float4(texel));
                }
                None
            }
            PsOp::TexLdP => {
                // texldp (project): sample at (tN.x / tN.w, tN.y / tN.w).
                if let Some(dst) = &instr.dst
                    && let Some(uv_src) = instr.srcs.first()
                {
                    let [u, v, _, w] = read_operand(&regs, uv_src);
                    let texel = instr
                        .srcs
                        .get(1)
                        .and_then(|sampler| program.samplers.get(usize::from(sampler.reg_num)))
                        .and_then(|stage| *stage)
                        .map_or(0, |stage| sample_texture(stage, u / w, v / w));
                    write_operand(&mut regs, dst, texel_to_float4(texel));
                }
                None
            }
            PsOp::TexLdB => {
                // texldb (bias): the w component biases the mip selection —
                // a no-op on the single-level point sampler (documented).
                if let Some(dst) = &instr.dst
                    && let Some(uv_src) = instr.srcs.first()
                {
                    let [u, v, _, _] = read_operand(&regs, uv_src);
                    let texel = instr
                        .srcs
                        .get(1)
                        .and_then(|sampler| program.samplers.get(usize::from(sampler.reg_num)))
                        .and_then(|stage| *stage)
                        .map_or(0, |stage| sample_texture(stage, u, v));
                    write_operand(&mut regs, dst, texel_to_float4(texel));
                }
                None
            }
            PsOp::TexKill => {
                if let Some(src) = instr.srcs.first() {
                    let [x, y, z, w] = read_operand(&regs, src);
                    if x < 0.0 || y < 0.0 || z < 0.0 || w < 0.0 {
                        discard = true;
                    }
                }
                None
            }
            PsOp::TexLdL => {
                // texldl dst, s0, s1 — sample with the coordinate's w as the
                // explicit level of detail (ps_3_0's texture-fetch form).
                if let Some(dst) = &instr.dst
                    && let Some(coord) = instr.srcs.first()
                {
                    let [u, v, _, lod] = read_operand(&regs, coord);
                    let texel = instr
                        .srcs
                        .get(1)
                        .and_then(|sampler| program.samplers.get(usize::from(sampler.reg_num)))
                        .and_then(|stage| *stage)
                        .map_or(0, |stage| sample_texture_mip(stage, u, v, lod));
                    write_operand(&mut regs, dst, texel_to_float4(texel));
                }
                None
            }
            // ── ps_3_0 screen-space derivatives ────────────────────────────
            PsOp::Dsx => {
                if let (Some(dst), Some(src)) = (&instr.dst, instr.srcs.first()) {
                    let value = operand_gradient(&regs, src, 0);
                    write_operand(&mut regs, dst, value);
                }
                None
            }
            PsOp::Dsy => {
                if let (Some(dst), Some(src)) = (&instr.dst, instr.srcs.first()) {
                    let value = operand_gradient(&regs, src, 1);
                    write_operand(&mut regs, dst, value);
                }
                None
            }
            // ── ps_2_a/b flow control (the shared block engine) ─────────
            PsOp::If => {
                let cond = instr
                    .dst
                    .as_ref()
                    .is_some_and(|op| component(read_operand(&regs, op), 0) != 0.0);
                if cond { None } else { flow.branch_target(pc) }
            }
            PsOp::Ifc => {
                let [a, b] = read_two(&regs, &instr.srcs);
                if compare(component(a, 0), component(b, 0), instr.control) {
                    None
                } else {
                    flow.branch_target(pc)
                }
            }
            PsOp::Else => flow.else_target(pc),
            PsOp::EndIf => None,
            PsOp::Loop => {
                if let (Some(dst), Some(src)) = (&instr.dst, instr.srcs.first())
                    && let Some(end) = flow.loop_end(pc)
                {
                    let spec = read_operand_i32(&regs, src);
                    let initial_value = int_component(spec, 0);
                    let iteration_count = int_component(spec, 1).max(1);
                    let loop_step = int_component(spec, 2);
                    if let Some(counter) = regs.int_regs.get_mut(usize::from(dst.reg_num)) {
                        counter[0] = initial_value;
                    }
                    state.blocks.push(BlockState::Loop {
                        reg: dst.reg_num,
                        value: initial_value,
                        remaining: iteration_count,
                        step: loop_step,
                        start: pc,
                        end,
                    });
                }
                None
            }
            PsOp::EndLoop => {
                let Some(BlockState::Loop {
                    reg,
                    value,
                    remaining,
                    step,
                    start,
                    end: _,
                }) = state.blocks.last_mut()
                else {
                    return None;
                };
                *value = value.saturating_add(*step);
                *remaining = remaining.saturating_sub(1);
                if let Some(counter) = regs.int_regs.get_mut(usize::from(*reg)) {
                    counter[0] = *value;
                }
                if *remaining > 0 {
                    Some(start.saturating_add(1))
                } else {
                    state.blocks.pop();
                    None
                }
            }
            PsOp::Rep => {
                if let (Some(dst), Some(src)) = (&instr.dst, instr.srcs.first())
                    && let Some(end) = flow.rep_end(pc)
                {
                    let count = int_component(read_operand_i32(&regs, src), 0).max(1);
                    if let Some(counter) = regs.int_regs.get_mut(usize::from(dst.reg_num)) {
                        counter[0] = count;
                    }
                    state.blocks.push(BlockState::Rep {
                        remaining: count,
                        start: pc,
                        end,
                    });
                }
                None
            }
            PsOp::EndRep => {
                let Some(BlockState::Rep {
                    remaining,
                    start,
                    end: _,
                }) = state.blocks.last_mut()
                else {
                    return None;
                };
                *remaining = remaining.saturating_sub(1);
                if *remaining > 0 {
                    Some(start.saturating_add(1))
                } else {
                    state.blocks.pop();
                    None
                }
            }
            PsOp::Break => break_from(&mut state.blocks),
            PsOp::BreakC => {
                let [a, b] = read_two(&regs, &instr.srcs);
                if compare(component(a, 0), component(b, 0), instr.control) {
                    break_from(&mut state.blocks)
                } else {
                    None
                }
            }
            PsOp::BreakP => {
                let pred = instr
                    .srcs
                    .first()
                    .map_or(0.0, |op| component(read_operand(&regs, op), 0));
                if pred != 0.0 {
                    break_from(&mut state.blocks)
                } else {
                    None
                }
            }
            PsOp::Call => {
                let label = instr
                    .srcs
                    .first()
                    .or(instr.dst.as_ref())
                    .map_or(0, |op| op.reg_num);
                if state.call_stack.len() >= super::flow::CALL_DEPTH_LIMIT {
                    None
                } else {
                    state.call_stack.push(pc.saturating_add(1));
                    flow.label(label)
                }
            }
            PsOp::CallNz => {
                let should_call = instr
                    .srcs
                    .get(1)
                    .is_some_and(|op| component(read_operand(&regs, op), 0) != 0.0);
                if should_call {
                    let label = instr
                        .srcs
                        .first()
                        .or(instr.dst.as_ref())
                        .map_or(0, |op| op.reg_num);
                    if state.call_stack.len() >= super::flow::CALL_DEPTH_LIMIT {
                        None
                    } else {
                        state.call_stack.push(pc.saturating_add(1));
                        flow.label(label)
                    }
                } else {
                    None
                }
            }
            PsOp::Ret => state.call_stack.pop(),
            PsOp::Setp => {
                if let Some(dst) = &instr.dst {
                    let [a, b] = read_two(&regs, &instr.srcs);
                    let result = [
                        if compare(component(a, 0), component(b, 0), instr.control) {
                            1.0
                        } else {
                            0.0
                        },
                        if compare(component(a, 1), component(b, 1), instr.control) {
                            1.0
                        } else {
                            0.0
                        },
                        if compare(component(a, 2), component(b, 2), instr.control) {
                            1.0
                        } else {
                            0.0
                        },
                        if compare(component(a, 3), component(b, 3), instr.control) {
                            1.0
                        } else {
                            0.0
                        },
                    ];
                    write_operand(&mut regs, dst, result);
                }
                None
            }
            // The vs-only arithmetic ops (mNxM, dst, lit, pow, crs, sgn, abs,
            // nrm, sincos, mova) cannot appear in valid ps_2_x bytecode —
            // they parse but never execute here.
            PsOp::M4x4
            | PsOp::M4x3
            | PsOp::M3x4
            | PsOp::M3x3
            | PsOp::M3x2
            | PsOp::Dst
            | PsOp::Lit
            | PsOp::Pow
            | PsOp::Crs
            | PsOp::Sgn
            | PsOp::Abs
            | PsOp::Nrm
            | PsOp::SinCos
            | PsOp::Mova => None,
            PsOp::Unsupported(_) => return None, // unreachable: Create rejects these
        };
        if discard {
            return None;
        }
        match jump {
            Some(target) => pc = target,
            None => pc = pc.saturating_add(1),
        }
    }
    Some(regs.color_out.first().copied().unwrap_or([0.0; 4]))
}
/// Pop the innermost `loop`/`rep` block and return its break target.
fn break_from(blocks: &mut Vec<BlockState>) -> Option<usize> {
    blocks.pop().map(|block| match block {
        BlockState::Loop { end, .. } | BlockState::Rep { end, .. } => end.saturating_add(1),
    })
}
/// Convert the shader's `oC0` float4 to an `0RGB` backbuffer color
/// (`round(v * 255)` per channel, clamped to 0..255).
#[must_use]
pub fn pixel_shader_color_to_0rgb(oc0: [f32; 4]) -> u32 {
    let channel = |v: f32| {
        let rounded = (v * 255.0).round().clamp(0.0, 255.0);
        rounded as u32
    };
    (channel(component(oc0, 0)) << 16)
        | (channel(component(oc0, 1)) << 8)
        | channel(component(oc0, 2))
}
/// Convert the shader's `oC0` alpha (0..1) to the blend-stage alpha byte.
#[must_use]
pub fn pixel_shader_alpha_to_u8(oc0: [f32; 4]) -> u8 {
    let a = (component(oc0, 3) * 255.0).round().clamp(0.0, 255.0);
    a as u8
}
