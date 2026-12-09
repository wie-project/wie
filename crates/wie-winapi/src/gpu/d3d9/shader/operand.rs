//! Operands → WGSL: register fetches, source modifiers, swizzles, and masked
//! writes.
//!
//! The order matches `d3d9_render/operand.rs` exactly, because the CPU
//! interpreter is the reference the GPU output is compared against:
//!
//! * a **read** is `fetch` → source modifier → swizzle, with the modifier
//!   applied to the whole un-swizzled register value;
//! * a **write** applies `_sat` to the whole value first, then merges the
//!   components the write mask selects, leaving the others untouched.
//!
//! Out-of-range register numbers and writes to read-only files are dropped
//! statically (the CPU interpreter drops them at run time), so the emitted
//! module never indexes outside a register file.

use super::{
    PS_TEMP_COUNT, SourcePair, Translator, VS_INPUT_COUNT, VS_RASTOUT_COUNT, VS_TEMP_COUNT,
};
use crate::d3d9_shader::{
    D3DSPDM_SATURATE, D3DSPSM_ABS, D3DSPSM_ABSNEG, D3DSPSM_BIAS, D3DSPSM_BIASNEG, D3DSPSM_COMP,
    D3DSPSM_NEG, D3DSPSM_SIGN, D3DSPSM_SIGNNEG, D3DSPSM_X2, D3DSPSM_X2NEG, Operand, PsInstruction,
    RegType, ShaderKind,
};

/// The zero value of every register file.
const ZERO: &str = "vec4<f32>(0.0)";

impl Translator<'_> {
    /// A source operand as a WGSL `vec4<f32>` expression: fetch → modifier →
    /// swizzle.
    pub(super) fn read_expr(&self, op: &Operand) -> String {
        let base = self.fetch_expr(op);
        let modified = source_modifier(&base, op.src_mod);
        swizzle(&modified, op.swizzle)
    }

    /// Source operand `index`, or the zero vector when the instruction carries
    /// fewer operands than its opcode reads.
    pub(super) fn read_source(
        &self,
        instr: &PsInstruction,
        index: usize,
    ) -> Result<String, &'static str> {
        match instr.srcs.get(index) {
            Some(op) => Ok(self.read_expr(op)),
            None => Ok(ZERO.to_string()),
        }
    }

    /// The first two source operands.
    pub(super) fn read_pair(&self, instr: &PsInstruction) -> Result<SourcePair, &'static str> {
        Ok((self.read_source(instr, 0)?, self.read_source(instr, 1)?))
    }

    /// A source operand's raw integer value, as a WGSL `vec4<i32>` expression.
    ///
    /// Integer registers (`iN`) read their stored ints (swizzled, with no source
    /// modifier — the CPU interpreter's `read_operand_i32`); every other file
    /// truncates the float read.
    pub(super) fn read_source_i32(
        &self,
        instr: &PsInstruction,
        index: usize,
    ) -> Result<String, &'static str> {
        let Some(op) = instr.srcs.get(index) else {
            return Err("a loop without its count operand");
        };
        if op.reg_type != RegType::Loop {
            let value = self.read_expr(op);
            return Ok(format!("vec4<i32>({value})"));
        }
        let raw = match self.parsed.kind {
            ShaderKind::Vertex => {
                let slot = usize::from(op.reg_num);
                if slot < super::VS_LOOP_COUNT {
                    format!("r.counter[{slot}]")
                } else {
                    "vec4<i32>(0)".to_string()
                }
            }
            ShaderKind::Pixel => {
                let slot = usize::from(op.reg_num);
                if slot < super::VS_LOOP_COUNT {
                    format!("r.counter[{slot}]")
                } else {
                    "vec4<i32>(0)".to_string()
                }
            }
        };
        Ok(swizzle_i32(&raw, op.swizzle))
    }

    /// The register file value of an operand, before modifiers and swizzles.
    fn fetch_expr(&self, op: &Operand) -> String {
        match self.parsed.kind {
            ShaderKind::Vertex => self.fetch_vertex(op),
            ShaderKind::Pixel => self.fetch_pixel(op),
        }
    }

    fn fetch_vertex(&self, op: &Operand) -> String {
        match op.reg_type {
            RegType::Temp => element("r.temp", op.reg_num, VS_TEMP_COUNT),
            RegType::Const => {
                // `c[a0.x + n]`: the address register's truncated value offsets
                // the register number (`effective_index`).
                let base = i32::from(op.reg_num);
                if op.relative {
                    format!("vs_const({base} + i32(trunc(r.addr.x)))")
                } else {
                    format!("vs_const({base})")
                }
            }
            RegType::Input => element("v", op.reg_num, VS_INPUT_COUNT),
            // The vertex stage reads the `a0` address register from the shared
            // register-type value 3.
            RegType::Texture => "r.addr".to_string(),
            RegType::RastOut => element("r.rast", op.reg_num, VS_RASTOUT_COUNT),
            RegType::AttrOut => element("r.attr", op.reg_num, super::VS_ATTROUT_COUNT),
            RegType::TexcrdOut => element("r.tcrd", op.reg_num, super::VS_TEXCRDOUT_COUNT),
            // A boolean constant reads 1.0/0.0 (D3D9's boolean→float semantics).
            // A boolean constant reads 1.0/0.0 (D3D9's boolean→float
            // semantics). The register number is a token constant, so the
            // `vs_b` quad and lane stay constant indices.
            RegType::ConstBool => {
                let slot = usize::from(op.reg_num);
                if slot < crate::d3d9_shader::VS_BOOL_CONST_COUNT {
                    format!(
                        "select(vec4<f32>(0.0), vec4<f32>(1.0), u.vs_b[{}][{}] != 0u)",
                        slot / 4,
                        slot % 4
                    )
                } else {
                    ZERO.to_string()
                }
            }
            // `i#` reads its stored ints; `aL` (`D3DSPR_LOOP`) is the same
            // file's first slot, the counter `loop` advances.
            RegType::Loop => {
                let slot = usize::from(op.reg_num);
                if slot < super::VS_LOOP_COUNT {
                    format!("vec4<f32>(r.counter[{slot}])")
                } else {
                    ZERO.to_string()
                }
            }
            RegType::AddrLoop => "vec4<f32>(r.counter[0])".to_string(),
            RegType::Predicate => "r.pred".to_string(),
            RegType::ColorOut
            | RegType::DepthOut
            | RegType::Sampler
            | RegType::Label
            | RegType::Misc
            | RegType::Other(_) => ZERO.to_string(),
        }
    }

    fn fetch_pixel(&self, op: &Operand) -> String {
        match op.reg_type {
            RegType::Temp => element("r.temp", op.reg_num, PS_TEMP_COUNT),
            RegType::Const => format!("ps_const({})", op.reg_num),
            RegType::Input => element("r.input", op.reg_num, super::PS_INPUT_COUNT),
            // `tN` texture coordinates.
            RegType::Texture => element("r.tc", op.reg_num, super::PS_TEXCOORD_COUNT),
            // `i#`/`aL` — the integer file the `loop`/`rep` counters live in.
            RegType::Loop => {
                let slot = usize::from(op.reg_num);
                if slot < super::VS_LOOP_COUNT {
                    format!("vec4<f32>(r.counter[{slot}])")
                } else {
                    ZERO.to_string()
                }
            }
            RegType::AddrLoop => "vec4<f32>(r.counter[0])".to_string(),
            RegType::Predicate => "r.pred".to_string(),
            // `dcl vPos` / `dcl vFace` — the misc fragment inputs.
            RegType::Misc => match op.reg_num {
                crate::d3d9_shader::MISC_VPOS => "r.vpos".to_string(),
                crate::d3d9_shader::MISC_VFACE => "r.vface".to_string(),
                _ => ZERO.to_string(),
            },
            RegType::ColorOut
            | RegType::DepthOut
            | RegType::Sampler
            | RegType::Label
            | RegType::RastOut
            | RegType::AttrOut
            | RegType::TexcrdOut
            | RegType::ConstBool
            | RegType::Other(_) => ZERO.to_string(),
        }
    }

    /// Emit `value` into the instruction's destination with the token's `_sat`
    /// modifier and write mask, if the destination is a writable register.
    pub(super) fn write_destination(&mut self, instr: &PsInstruction, value: &str) {
        let Some(dst) = &instr.dst else {
            return;
        };
        let Some(target) = self.destination(dst) else {
            return;
        };
        let mask = dst.write_mask & 0xF;
        if mask == 0 {
            return;
        }
        let value = if dst.dst_mod == D3DSPDM_SATURATE {
            format!("clamp({value}, vec4<f32>(0.0), vec4<f32>(1.0))")
        } else {
            value.to_string()
        };
        if mask == 0xF {
            self.line(&format!("{target} = {value};"));
            return;
        }
        // A partial mask keeps the components it clears; `select` is the exact
        // equivalent (no float rounding, unlike `mix`).
        self.line(&format!("let written = {value};"));
        let bits: Vec<&str> = (0..4)
            .map(|bit| {
                if mask & (1 << bit) != 0 {
                    "true"
                } else {
                    "false"
                }
            })
            .collect();
        self.line(&format!(
            "{target} = select({target}, written, vec4<bool>({}, {}, {}, {}));",
            bits.first().copied().unwrap_or("false"),
            bits.get(1).copied().unwrap_or("false"),
            bits.get(2).copied().unwrap_or("false"),
            bits.get(3).copied().unwrap_or("false"),
        ));
    }

    /// The WGSL lvalue a destination operand writes, or `None` when the file is
    /// read-only for this stage (the CPU interpreter drops such writes).
    fn destination(&self, dst: &Operand) -> Option<String> {
        let index = usize::from(dst.reg_num);
        match (self.parsed.kind, dst.reg_type) {
            (ShaderKind::Vertex, RegType::Temp) => {
                (index < VS_TEMP_COUNT).then(|| format!("r.temp[{index}]"))
            }
            (ShaderKind::Vertex, RegType::RastOut) => {
                (index < VS_RASTOUT_COUNT).then(|| format!("r.rast[{index}]"))
            }
            (ShaderKind::Vertex, RegType::AttrOut) => {
                (index < super::VS_ATTROUT_COUNT).then(|| format!("r.attr[{index}]"))
            }
            (ShaderKind::Vertex, RegType::TexcrdOut) => {
                (index < super::VS_TEXCRDOUT_COUNT).then(|| format!("r.tcrd[{index}]"))
            }
            (ShaderKind::Vertex, RegType::Texture) => Some("r.addr".to_string()),
            (ShaderKind::Vertex, RegType::Predicate) => Some("r.pred".to_string()),
            (ShaderKind::Pixel, RegType::Temp) => {
                (index < PS_TEMP_COUNT).then(|| format!("r.temp[{index}]"))
            }
            // `oC0` is the output the pipeline reads; `oC1..oC15` are stored
            // nowhere (the device renders one target).
            (ShaderKind::Pixel, RegType::ColorOut) => {
                (index == 0).then(|| "r.out0".to_string())
            }
            (ShaderKind::Pixel, RegType::Predicate) => Some("r.pred".to_string()),
            _ => None,
        }
    }
}

/// `name[index]` when the index is inside the register file, else the zero
/// vector (the CPU interpreter's bounded `fetch`).
fn element(name: &str, index: u16, count: usize) -> String {
    if usize::from(index) < count {
        format!("{name}[{index}]")
    } else {
        ZERO.to_string()
    }
}

/// Apply a `D3DSPSM_*` source modifier component-wise.
///
/// `DZ`, `DW` and `NOT` are identity: the CPU interpreter does not model them
/// (they do not occur in the ps_2_x / vs_2_x subsets it executes).
pub(super) fn source_modifier(value: &str, modifier: u8) -> String {
    match modifier {
        D3DSPSM_NEG => format!("(-({value}))"),
        D3DSPSM_BIAS => format!("(({value}) - vec4<f32>(0.5))"),
        D3DSPSM_BIASNEG => format!("(vec4<f32>(0.5) - ({value}))"),
        D3DSPSM_SIGN => {
            format!("select(vec4<f32>(-1.0), vec4<f32>(1.0), ({value}) >= vec4<f32>(0.0))")
        }
        D3DSPSM_SIGNNEG => {
            format!("select(vec4<f32>(1.0), vec4<f32>(-1.0), ({value}) >= vec4<f32>(0.0))")
        }
        D3DSPSM_COMP => format!("(vec4<f32>(1.0) - ({value}))"),
        D3DSPSM_X2 => format!("(({value}) * 2.0)"),
        D3DSPSM_X2NEG => format!("(-(({value}) * 2.0))"),
        D3DSPSM_ABS => format!("abs({value})"),
        D3DSPSM_ABSNEG => format!("(-abs({value}))"),
        // NONE, DZ, DW, NOT and anything unmodeled pass the value through.
        _ => value.to_string(),
    }
}

/// Reorder a value by the operand's per-component swizzle.
pub(super) fn swizzle(value: &str, order: [u8; 4]) -> String {
    if order == [0, 1, 2, 3] {
        return value.to_string();
    }
    let letters: String = order.iter().map(|slot| channel(*slot)).collect();
    format!("({value}).{letters}")
}

/// Reorder an integer value by the operand's swizzle.
pub(super) fn swizzle_i32(value: &str, order: [u8; 4]) -> String {
    swizzle(value, order)
}

/// The WGSL channel letter for a source component.
pub(super) fn channel(slot: u8) -> char {
    match slot {
        0 => 'x',
        1 => 'y',
        2 => 'z',
        _ => 'w',
    }
}
