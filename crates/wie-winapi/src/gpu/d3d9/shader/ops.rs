//! Per-opcode WGSL, mirroring `d3d9_render/{vs,ps}.rs` formula for formula.
//!
//! Each instruction is emitted inside its own block so the source locals
//! (`s0`, `s1`, `s2`) can keep their short names, and every formula is written
//! the way the CPU interpreter computes it — including the places where that
//! deviates from the D3D9 documentation, which are called out inline. Domain
//! edges are plain IEEE `f32`: `rcp(0)` is `+inf`, `rsq(x)` uses `|x|`,
//! `log(0)` is `-inf`, `log(negative)` is NaN, exactly as the interpreter's
//! documented contract.

use super::operand::{channel, source_modifier, swizzle};
use super::{ShaderResult, Translator};
use crate::d3d9_shader::{Operand, PS_SAMPLER_COUNT, PsInstruction, PsOp, RegType, ShaderKind};

/// The zero vector, for the operand-less arms.
const ZERO: &str = "vec4<f32>(0.0)";

impl Translator<'_> {
    /// Emit one arithmetic instruction (everything the block walker does not
    /// handle itself).
    pub(super) fn emit_arithmetic(&mut self, instr: &PsInstruction) -> ShaderResult<()> {
        if !instr.predicated {
            return self.emit_operation(instr);
        }
        // A predicated instruction runs only while `p0.x != 0`; the CPU
        // interpreter skips it outright otherwise.
        self.open("if (r.pred.x != 0.0) {");
        let result = self.emit_operation(instr);
        self.close("}");
        result
    }

    fn emit_operation(&mut self, instr: &PsInstruction) -> ShaderResult<()> {
        self.line("{");
        self.depth = self.depth.saturating_add(1);
        let result = self.operation(instr);
        self.depth = self.depth.saturating_sub(1);
        self.line("}");
        result
    }

    fn operation(&mut self, instr: &PsInstruction) -> ShaderResult<()> {
        // `texkill` writes nothing and has no destination.
        if instr.op == PsOp::TexKill {
            if self.parsed.kind != ShaderKind::Pixel {
                return Ok(());
            }
            let source = self.bind_source(instr, 0)?;
            self.line(&format!(
                "if (any(({source}) < vec4<f32>(0.0))) {{ discard; }}"
            ));
            return Ok(());
        }
        let s0 = self.bind_source(instr, 0)?;
        let s1 = self.bind_source(instr, 1)?;
        let s2 = self.bind_source(instr, 2)?;
        let Some(value) = self.value_expr(instr, &s0, &s1, &s2)? else {
            return Ok(());
        };
        self.write_destination(instr, &value);
        Ok(())
    }

    /// Bind one source operand to a local and return the local's name.
    ///
    /// The name is `op<n>`, not `s<n>`: `s0..s3` are the module's sampler
    /// bindings, and a local of the same name would shadow them for the
    /// `textureSampleLevel` a `texld` emits.
    fn bind_source(&mut self, instr: &PsInstruction, index: usize) -> ShaderResult<String> {
        let expression = self.read_source(instr, index)?;
        let name = format!("op{index}");
        self.line(&format!("let {name} = {expression};"));
        Ok(name)
    }

    /// The value an opcode writes, from its bound sources; `None` for the
    /// opcodes that write nothing.
    fn value_expr(
        &self,
        instr: &PsInstruction,
        s0: &str,
        s1: &str,
        s2: &str,
    ) -> ShaderResult<Option<String>> {
        // The vs_2_0-only arithmetic (`mNxM`, `dst`, `lit`, `pow`, `crs`, `sgn`,
        // `abs`, `nrm`, `sincos`, `mova`) cannot appear in valid ps_2_x bytecode;
        // the CPU interpreter parses them and executes nothing, so the pixel
        // stage must write nothing either.
        if self.parsed.kind == ShaderKind::Pixel
            && matches!(
                instr.op,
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
                    | PsOp::Mova
            )
        {
            return Ok(None);
        }
        // `dsx`/`dsy` are fragment-only: a vertex-stage shader that carried
        // them would be invalid bytecode, so nothing is emitted for it.
        if self.parsed.kind == ShaderKind::Vertex
            && matches!(instr.op, PsOp::Dsx | PsOp::Dsy)
        {
            return Ok(None);
        }
        let value = match instr.op {
            // ── the arithmetic core (identical in both stages) ─────────────
            PsOp::Mov => s0.to_string(),
            PsOp::Add => format!("({s0} + {s1})"),
            PsOp::Sub => format!("({s0} - {s1})"),
            PsOp::Mad => format!("(({s0}) * ({s1}) + ({s2}))"),
            PsOp::Mul => format!("({s0} * {s1})"),
            // `rcp dst, s0` reads `.x` only and replicates it.
            PsOp::Rcp => format!("vec4<f32>(1.0 / ({s0}).x)"),
            // `rsq` takes the absolute value of `.x` before the root.
            PsOp::Rsq => format!("vec4<f32>(inverseSqrt(abs(({s0}).x)))"),
            PsOp::Dp3 => format!("vec4<f32>(dot(({s0}).xyz, ({s1}).xyz))"),
            PsOp::Dp4 => format!("vec4<f32>(dot({s0}, {s1}))"),
            PsOp::Min => format!("min({s0}, {s1})"),
            PsOp::Max => format!("max({s0}, {s1})"),
            // `slt`/`sge` pick 1.0/0.0 per component and never propagate NaN.
            PsOp::Slt => format!("select(vec4<f32>(0.0), vec4<f32>(1.0), ({s0} < {s1}))"),
            PsOp::Sge => format!("select(vec4<f32>(0.0), vec4<f32>(1.0), ({s0} >= {s1}))"),
            // `exp`/`log` are the single-component forms: `.x` is transformed and
            // `.yzw` passes through (not the hardware's floor/frac packing).
            PsOp::Exp => format!("vec4<f32>(exp2(({s0}).x), ({s0}).y, ({s0}).z, ({s0}).w)"),
            PsOp::Log => format!("vec4<f32>(log2(({s0}).x), ({s0}).y, ({s0}).z, ({s0}).w)"),
            PsOp::Lrp => format!("(({s0}) * ({s1}) + (vec4<f32>(1.0) - ({s0})) * ({s2}))"),
            PsOp::Frc => format!("fract({s0})"),
            // `cmp dst, s0, s1, s2` is `s0 >= 0 ? s1 : s2` (NaN selects `s2`).
            PsOp::Cmp => format!("select({s2}, {s1}, ({s0} >= vec4<f32>(0.0)))"),
            PsOp::Dp2Add => {
                format!("vec4<f32>(({s0}).x * ({s1}).x + ({s0}).y * ({s1}).y + ({s2}).x)")
            }
            // ── the vs_2_0 additions ──────────────────────────────────────
            PsOp::M4x4 => self.matrix_product(instr, s0, 4, 4)?,
            PsOp::M4x3 => self.matrix_product(instr, s0, 4, 3)?,
            PsOp::M3x4 => self.matrix_product(instr, s0, 3, 4)?,
            PsOp::M3x3 => self.matrix_product(instr, s0, 3, 3)?,
            PsOp::M3x2 => self.matrix_product(instr, s0, 3, 2)?,
            PsOp::Dst => format!("vec4<f32>(1.0, ({s0}).y * ({s1}).y, ({s0}).z, ({s1}).w)"),
            PsOp::Lit => format!(
                "select(vec4<f32>(1.0, 0.0, 0.0, 1.0), \
                 vec4<f32>(1.0, ({s0}).x, pow(({s0}).y, ({s0}).w), 1.0), ({s0}).x > 0.0)"
            ),
            PsOp::Pow => format!("vec4<f32>(pow(({s0}).x, ({s1}).x))"),
            PsOp::Crs => format!(
                "vec4<f32>(({s0}).y * ({s1}).z - ({s0}).z * ({s1}).y, \
                 ({s0}).z * ({s1}).x - ({s0}).x * ({s1}).z, \
                 ({s0}).x * ({s1}).y - ({s0}).y * ({s1}).x, 0.0)"
            ),
            // The tokenizer decodes `sgn` with two sources, so the "+1" operand
            // the CPU reads as `src2` is zero: a positive component writes 0.0,
            // not 1.0. Matching the interpreter, not the hardware.
            PsOp::Sgn => {
                format!("select(vec4<f32>(0.0), vec4<f32>(({s1}).x), {s0} < vec4<f32>(0.0))")
            }
            PsOp::Abs => format!("abs({s0})"),
            // `nrm` normalises `.xyz`, writes `0.0` to `.w`, and divides by zero
            // on a zero-length vector (inf/NaN, like the CPU).
            PsOp::Nrm => format!("nrm_of({s0})"),
            // `sincos` ignores its control bits and the `s1`/`s2` operands in the
            // CPU interpreter: it always writes (cos, sin, 0, 0).
            PsOp::SinCos => format!("sincos_of({s0})"),
            PsOp::Mova => format!("trunc({s0})"),
            PsOp::Setp => {
                let compare = super::compare_vector(s0, s1, instr.control);
                format!("select(vec4<f32>(0.0), vec4<f32>(1.0), {compare})")
            }
            PsOp::Tex | PsOp::TexLdP | PsOp::TexLdB | PsOp::TexLdL => {
                self.sample_expr(instr, s0)
            }
            // `dsx`/`dsy` are the hardware derivatives; for an interpolated
            // register the CPU reference's affine gradient is the same value.
            PsOp::Dsx => format!("dpdx({s0})"),
            PsOp::Dsy => format!("dpdy({s0})"),
            PsOp::Nop
            | PsOp::Def
            | PsOp::DefB
            | PsOp::DefI
            | PsOp::Dcl
            | PsOp::End
            | PsOp::Label => return Ok(None),
            // `Create*Shader` rejects every opcode without an arm above, so a
            // translation never sees one; the arm keeps the match exhaustive.
            other => return Err(other.unsupported_reason()),
        };
        Ok(Some(value))
    }

    /// One `mNxM` matrix product: `rows` source components dotted with each of
    /// the first `cols` matrix registers.
    fn matrix_product(
        &self,
        instr: &PsInstruction,
        vector: &str,
        rows: usize,
        cols: usize,
    ) -> ShaderResult<String> {
        let Some(matrix) = instr.srcs.get(1) else {
            return Err("a matrix instruction without its matrix operand");
        };
        let mut channels = Vec::with_capacity(4);
        for column in 0..4 {
            if column >= cols {
                // The CPU zeroes the components the matrix has no column for.
                channels.push("0.0".to_string());
                continue;
            }
            let row = self.matrix_row(matrix, column)?;
            let mut terms = Vec::with_capacity(rows);
            for component in 0..rows {
                let letter = channel(u8::try_from(component).unwrap_or(0));
                terms.push(format!("({vector}).{letter} * ({row}).{letter}"));
            }
            channels.push(format!("({})", terms.join(" + ")));
        }
        Ok(format!("vec4<f32>({})", channels.join(", ")))
    }

    /// Matrix register `base + column`, with the operand's own swizzle and
    /// source modifier applied to every row (the CPU's `read_operand_row`).
    fn matrix_row(&self, matrix: &Operand, column: usize) -> ShaderResult<String> {
        if matrix.reg_type != RegType::Const {
            return Err("a matrix operand that is not a constant register");
        }
        let base = i32::from(matrix.reg_num).saturating_add(i32::try_from(column).unwrap_or(0));
        let raw = if matrix.relative {
            format!("vs_const({base} + i32(trunc(r.addr.x)))")
        } else {
            format!("vs_const({base})")
        };
        Ok(swizzle(
            &source_modifier(&raw, matrix.src_mod),
            matrix.swizzle,
        ))
    }

    /// One `texld`/`texldp`/`texldb` sample.
    ///
    /// Level 0 with the magnification filter is exactly what the CPU sampler
    /// does (`sample_texture` → `sample_texture_mip(lod = 0.0)`), and
    /// `textureSampleLevel` — unlike `textureSample` — is legal under the
    /// non-uniform control flow a shader's `if`/`loop` produces.
    fn sample_expr(&self, instr: &PsInstruction, coordinates: &str) -> String {
        let slot = instr
            .srcs
            .get(1)
            .filter(|op| op.reg_type == RegType::Sampler)
            .map(|op| usize::from(op.reg_num));
        let Some(slot) = slot.filter(|slot| *slot < PS_SAMPLER_COUNT) else {
            // An unbound or unaddressable sampler reads transparent black.
            return ZERO.to_string();
        };
        let (uv, lod) = match instr.op {
            // `texldp` divides both coordinates by `.w`.
            PsOp::TexLdP => (
                format!(
                    "vec2<f32>(({coordinates}).x / ({coordinates}).w, \
                     ({coordinates}).y / ({coordinates}).w)"
                ),
                "0.0".to_string(),
            ),
            // `texldl` takes the coordinate's `.w` as the explicit level of
            // detail — the level the CPU sampler is handed.
            PsOp::TexLdL => (
                format!("({coordinates}).xy"),
                format!("({coordinates}).w"),
            ),
            // `texldb`'s `.w` bias is a documented no-op on the CPU sampler.
            _ => (format!("({coordinates}).xy"), "0.0".to_string()),
        };
        format!("textureSampleLevel(t{slot}, s{slot}, {uv}, {lod})")
    }
}

/// The emitted `nrm` helper: `sqrt` of the three squared components, then the
/// componentwise divide the CPU does (so a zero-length vector is inf/NaN, not a
/// silent zero).
#[must_use]
pub(super) fn nrm_helper() -> String {
    "fn nrm_of(v: vec4<f32>) -> vec4<f32> {\n\
     \x20   let len = sqrt(dot(v.xyz, v.xyz));\n\
     \x20   return vec4<f32>(v.x / len, v.y / len, v.z / len, 0.0);\n\
     }\n\n"
        .to_string()
}

/// The emitted `sincos` helper.
#[must_use]
pub(super) fn sincos_helper() -> String {
    "fn sincos_of(v: vec4<f32>) -> vec4<f32> {\n\
     \x20   return vec4<f32>(cos(v.x), sin(v.x), 0.0, 0.0);\n\
     }\n\n"
        .to_string()
}

impl PsOp {
    /// Why an opcode has no GPU translation.
    fn unsupported_reason(self) -> &'static str {
        match self {
            PsOp::Unsupported(_) => "a shader opcode the CPU interpreter cannot execute either",
            _ => "a flow-control instruction outside the block structure",
        }
    }
}
