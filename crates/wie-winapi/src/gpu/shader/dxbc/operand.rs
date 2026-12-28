//! Operand tokens: how the D3D11 tokenized program format names a register, a
//! swizzle and a write mask.
//!
//! A read operand carries a component selection (a mask for a write, a swizzle for
//! a read) and one index per declared index dimension; a relative index is a
//! *nested operand token*, so [`Tokenizer::operand`] recurses.

use super::super::ir::{
    BinOp, ConvertOp, Dest, IrExpr, LANES, MASK_ALL, PRIMITIVE_ID_REGISTER, SRV_BUFFER, TerOp,
    ThreadSpace, UnOp, WriteMask,
};
use super::super::{ShaderError, ShaderStage};
use super::opcodes::{integer_operands, register};
use super::stream::Tokenizer;
use super::{malformed, unsupported};

/// One index of a register operand.
#[derive(Debug, Clone)]
pub(super) enum Index {
    /// A literal: the register number, a cbuffer slot, a cbuffer register.
    Immediate(u32),
    /// A register's value plus a constant offset.
    Relative { offset: i32, base: Box<Operand> },
}

/// One decoded operand token.
#[derive(Debug, Clone)]
pub(super) struct Operand {
    pub(super) kind: u32,
    pub(super) index0: Index,
    pub(super) index1: Option<Index>,
    /// Read swizzle: lane `n` of the value comes from component `swizzle[n]`.
    pub(super) swizzle: [u8; LANES],
    /// Write mask; `MASK_ALL` when the token carried a swizzle instead.
    pub(super) mask: WriteMask,
    /// `IMMEDIATE32` lanes, or the two DWORDs of each `IMMEDIATE64` value.
    pub(super) immediate: [u32; LANES],
    /// The `_abs`/`_neg` modifier an extended operand token carried. Only
    /// meaningful for a source operand; a destination never carries one.
    pub(super) modifier: Modifier,
}

/// The source-operand modifiers an extended operand token carries
/// (`D3D10_SB_OPERAND_MODIFIER`, in the token's bits 6–13).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Modifier {
    /// No modifier.
    #[default]
    None,
    /// `_neg`: the value negated.
    Neg,
    /// `_abs`: the value made absolute.
    Abs,
    /// `_absneg`: absolute first, then negated (`-|x|`).
    AbsNeg,
}

impl Operand {
    /// The register index this operand names, when it is not relative.
    pub(super) fn register(&self) -> Option<u32> {
        match self.index0 {
            Index::Immediate(value) => Some(value),
            Index::Relative { .. } => None,
        }
    }

    /// The literal value of index `dimension`, when it is not relative.
    ///
    /// A geometry shader's input register is two-dimensional (`v[1][0]`), so
    /// its two indices are read separately rather than through
    /// [`Self::register`].
    pub(super) fn immediate_index(&self, dimension: usize) -> Option<u32> {
        match self.index(dimension) {
            Some(Index::Immediate(value)) => Some(*value),
            _ => None,
        }
    }

    /// Index `dimension`, immediate or relative.
    fn index(&self, dimension: usize) -> Option<&Index> {
        if dimension == 0 {
            Some(&self.index0)
        } else {
            self.index1.as_ref()
        }
    }
}

/// The controls the extended opcode tokens carry.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Extended {
    /// `D3D11_SB_EXTENDED_OPCODE_RESOURCE_DIM`'s dimension.
    pub(super) dimension: Option<u32>,
    /// A structured buffer's stride, in bytes.
    pub(super) stride: Option<u32>,
    /// `D3D10_SB_EXTENDED_OPCODE_SAMPLE_CONTROLS`'s texel offset.
    pub(super) offset: Option<[i8; LANES]>,
}

impl Tokenizer {
    /// Decode one operand token.
    pub(super) fn operand(&mut self) -> Result<Operand, ShaderError> {
        let token0 = self.word()?;
        if token0 == 0 {
            return Err(malformed("empty operand token"));
        }
        let components = token0 & 0x3;
        let selection = (token0 >> 2) & 0x3;
        let mut swizzle = [0u8, 1, 2, 3];
        let mut mask = MASK_ALL;
        if components == 2 {
            match selection {
                // Mask mode: bits 4–7 are the lane mask.
                0 => mask = ((token0 & 0xF0) >> 4) as WriteMask,
                // Swizzle mode: four 2-bit lane indices.
                1 => {
                    let field = (token0 >> 4) & 0xFF;
                    for (lane, slot) in swizzle.iter_mut().enumerate() {
                        *slot = ((field >> (lane * 2)) & 3) as u8;
                    }
                }
                // Select-one mode: one lane, replicated.
                2 => {
                    let lane = ((token0 >> 4) & 3) as u8;
                    swizzle = [lane; LANES];
                }
                _ => return Err(malformed("reserved operand component-selection mode")),
            }
        }
        let kind = (token0 >> 12) & 0xFF;
        let dimensions = (token0 >> 20) & 0x3;
        // The extended operand tokens that follow the first carry the
        // `_abs`/`_neg` modifiers (type 1) and the min-precision and
        // `precise` extensions this front end can ignore. Each token's bit 31
        // says whether another one follows.
        let mut modifier = Modifier::None;
        if token0 & 0x8000_0000 != 0 {
            let mut more = true;
            let mut seen = 0;
            while more {
                seen += 1;
                if seen > 8 {
                    return Err(malformed("more than eight chained extended operand tokens"));
                }
                let word = self.word()?;
                match word & 0x3F {
                    // `D3D10_SB_EXTENDED_OPERAND_MODIFIER`: the modifier in
                    // bits 6–13.
                    1 => {
                        modifier = match (word >> 6) & 0xF {
                            0 => Modifier::None,
                            1 => Modifier::Neg,
                            2 => Modifier::Abs,
                            3 => Modifier::AbsNeg,
                            other => {
                                return Err(unsupported(format!("operand modifier {other}")));
                            }
                        };
                    }
                    // Min-precision and other extensions: skipping them does
                    // not change what the operand computes.
                    _ => {}
                }
                more = word & 0x8000_0000 != 0;
            }
        }
        let mut indices = Vec::new();
        for dimension in 0..dimensions {
            let representation = (token0 >> (22 + dimension * 3)) & 0x7;
            match representation {
                // The literal index. Its upper bits hold SM 5's min-precision
                // and non-uniform flags, which only matter for 16-bit operands.
                0 => indices.push(Index::Immediate(self.word()? & 0x7FF)),
                // `D3D10_SB_OPERAND_INDEX_RELATIVE`. 1 and 4 are the 64-bit
                // forms, which no compiler writes.
                2 => {
                    let base = self.operand()?;
                    indices.push(Index::Relative {
                        offset: 0,
                        base: Box::new(base),
                    });
                }
                3 => {
                    let offset = self.word()? as i32;
                    let base = self.operand()?;
                    indices.push(Index::Relative {
                        offset,
                        base: Box::new(base),
                    });
                }
                other => {
                    return Err(unsupported(format!("operand index representation {other}")));
                }
            }
        }
        let literal_lanes = match components {
            0 => 0,
            1 => 1,
            _ => LANES,
        };
        let mut immediate = [0u32; LANES];
        match kind {
            register::IMMEDIATE32 => {
                for slot in immediate.iter_mut().take(literal_lanes) {
                    *slot = self.word()?;
                }
                // A one-component literal is a scalar every lane reads, and the
                // compiler emits it that way: `mov r0.w, l(1.0)`.
                if literal_lanes == 1 {
                    immediate = [immediate[0]; LANES];
                }
            }
            register::IMMEDIATE64 => {
                // A 64-bit immediate is one double (two DWORDs, low first) per
                // component the operand token declares: `components` counts
                // doubles here, not lanes.
                let doubles = literal_lanes;
                for index in 0..doubles {
                    let low = self.word()?;
                    let high = self.word()?;
                    if let Some(slot) = immediate.get_mut(index * 2) {
                        *slot = low;
                    }
                    if let Some(slot) = immediate.get_mut(index * 2 + 1) {
                        *slot = high;
                    }
                }
                if doubles == 1 {
                    let [low, high, ..] = immediate;
                    immediate = [low, high, low, high];
                }
            }
            _ => {}
        }
        let mut index0 = Index::Immediate(0);
        let mut index1 = None;
        let mut drained = indices.into_iter();
        if let Some(first) = drained.next() {
            index0 = first;
        }
        if let Some(second) = drained.next() {
            index1 = Some(second);
        }
        Ok(Operand {
            kind,
            index0,
            index1,
            swizzle,
            mask,
            immediate,
            modifier,
        })
    }

    /// A source operand as a value.
    pub(super) fn source(&mut self) -> Result<IrExpr, ShaderError> {
        let operand = self.operand()?;
        self.operand_value(&operand)
    }

    /// Reinterpret one operand's register as a value.
    pub(super) fn operand_value(&mut self, operand: &Operand) -> Result<IrExpr, ShaderError> {
        let register = operand.register();
        let value = match operand.kind {
            register::TEMP => {
                let register = register.ok_or_else(|| unsupported("relative temp register"))?;
                self.module.temps = self.module.temps.max(register.saturating_add(1));
                IrExpr::Temp(register)
            }
            register::INDEXABLE_TEMP => IrExpr::IndexableTemp {
                row: Box::new(self.indexable_row(operand)?),
            },
            // A geometry shader's input is two-dimensional: `v[vertex][register]`,
            // in the same order `dcl_input v[count][register]` declares it.
            register::INPUT if self.module.stage == ShaderStage::Geometry => {
                let register = operand
                    .immediate_index(1)
                    .ok_or_else(|| unsupported("a relative geometry-shader input register"))?;
                match operand.immediate_index(0) {
                    Some(vertex) => IrExpr::Input { register, vertex },
                    None => {
                        let vertex = self.index_value(operand.index(0))?;
                        self.input_of_computed_vertex(register, &vertex)
                    }
                }
            }
            register::INPUT_PRIMITIVE_ID if self.module.stage == ShaderStage::Geometry => {
                IrExpr::Input {
                    register: PRIMITIVE_ID_REGISTER,
                    vertex: 0,
                }
            }
            // The hull and domain register files. A control point register is
            // two-dimensional (`vicp[control point][register]`) and either index
            // may be computed, so the control point enters the IR as an
            // expression rather than a literal.
            register::INPUT_CONTROL_POINT | register::INPUT
                if operand.index1.is_some() && self.module.stage != ShaderStage::Geometry =>
            {
                let vertex = self.index_value(operand.index(0))?;
                let register = operand
                    .immediate_index(1)
                    .ok_or_else(|| unsupported("a relative control point register"))?;
                IrExpr::InputControlPoint {
                    vertex: Box::new(vertex),
                    register,
                }
            }
            register::INPUT => IrExpr::Input {
                register: register.unwrap_or(0),
                vertex: 0,
            },
            register::IMMEDIATE32 => IrExpr::Float(operand.immediate.map(f32::from_bits)),
            // A double's bits are not an `f32`, so they enter the IR as the u32
            // pattern `to_naga` reinterprets rather than as a float literal that
            // would have to survive printing.
            register::IMMEDIATE64 => IrExpr::Uint(operand.immediate),
            register::NULL => IrExpr::Float([0.0; LANES]),
            register::CONSTANT_BUFFER => {
                let buffer = register.ok_or_else(|| unsupported("relative cbuffer slot"))?;
                let slot = operand
                    .index1
                    .as_ref()
                    .ok_or_else(|| malformed("cbuffer operand without a register index"))?;
                match slot {
                    Index::Immediate(index) => IrExpr::ConstRegister {
                        buffer,
                        space: 0,
                        index: *index,
                    },
                    Index::Relative { offset, base } => IrExpr::ConstRegisterIndexed {
                        buffer,
                        space: 0,
                        index: Box::new(self.relative_index(base, *offset)?),
                    },
                }
            }
            register::THREAD_ID => {
                self.module.builtins.note(ThreadSpace::ThreadId);
                IrExpr::ThreadId {
                    space: ThreadSpace::ThreadId,
                }
            }
            register::GROUP_ID => {
                self.module.builtins.note(ThreadSpace::GroupId);
                IrExpr::ThreadId {
                    space: ThreadSpace::GroupId,
                }
            }
            register::THREAD_ID_IN_GROUP => {
                self.module.builtins.note(ThreadSpace::ThreadIdInGroup);
                IrExpr::ThreadId {
                    space: ThreadSpace::ThreadIdInGroup,
                }
            }
            register::FLATTENED_THREAD_ID => {
                self.module
                    .builtins
                    .note(ThreadSpace::FlattenedThreadIdInGroup);
                IrExpr::ThreadId {
                    space: ThreadSpace::FlattenedThreadIdInGroup,
                }
            }
            register::OUTPUT_CONTROL_POINT => {
                let vertex = self.index_value(operand.index(0))?;
                let register = operand
                    .immediate_index(1)
                    .ok_or_else(|| unsupported("a relative output control point register"))?;
                IrExpr::OutputControlPoint {
                    vertex: Box::new(vertex),
                    register,
                }
            }
            register::INPUT_PATCH_CONSTANT => IrExpr::PatchConstant {
                register: operand
                    .immediate_index(0)
                    .ok_or_else(|| unsupported("a relative patch constant"))?,
            },
            register::INPUT_DOMAIN_POINT => IrExpr::DomainPoint,
            register::OUTPUT_CONTROL_POINT_ID => IrExpr::ControlPointId,
            register::INPUT_FORK_INSTANCE_ID => IrExpr::PhaseInstance { fork: true },
            register::INPUT_JOIN_INSTANCE_ID => IrExpr::PhaseInstance { fork: false },
            register::IMMEDIATE_CONSTANT_BUFFER => {
                // `icb[r0.x + 1]`: one vec4 of the `dcl_immediateConstantBuffer`
                // payload, at an index that may be computed. The index follows
                // the same bit-pattern rule as a relative cbuffer index.
                let index = self.index_value(operand.index(0))?;
                IrExpr::ImmediateConstantBuffer {
                    index: Box::new(index),
                }
            }
            other => {
                return Err(unsupported(format!(
                    "register kind {other} as a source operand"
                )));
            }
        };
        let value = swizzle(value, operand.swizzle);
        Ok(self.apply_modifier(value, operand.modifier))
    }

    /// Fold an operand's modifier into its value.
    ///
    /// `_neg` follows the instruction that consumes the operand: an integer
    /// instruction negates in two's complement (on the bit pattern), a float
    /// one flips the sign bit. `_abs` makes the value absolute, and `_absneg`
    /// applies absolute first — `-|x|`, not `|-x|`.
    fn apply_modifier(&self, value: IrExpr, modifier: Modifier) -> IrExpr {
        match modifier {
            Modifier::None => value,
            Modifier::Neg => self.negate(value),
            Modifier::Abs => self.absolute(value),
            Modifier::AbsNeg => self.negate(self.absolute(value)),
        }
    }

    /// The negation an operand modifier asks for.
    fn negate(&self, value: IrExpr) -> IrExpr {
        if integer_operands(self.opcode) {
            // Two's complement: `0 - x` on the bit pattern, as `ineg` lowers.
            let bits = IrExpr::Convert {
                op: ConvertOp::Bitcast,
                value: Box::new(value),
            };
            return IrExpr::Binary {
                op: BinOp::ISub,
                lhs: Box::new(IrExpr::Uint([0; LANES])),
                rhs: Box::new(bits),
            };
        }
        IrExpr::Unary {
            op: UnOp::Negate,
            value: Box::new(value),
        }
    }

    /// The absolute value an operand modifier asks for.
    fn absolute(&self, value: IrExpr) -> IrExpr {
        if integer_operands(self.opcode) {
            // Integer absolute: the bits where they are non-negative, their
            // two's-complement negate where the sign bit is set.
            let bits = IrExpr::Convert {
                op: ConvertOp::Bitcast,
                value: Box::new(value),
            };
            let negative = IrExpr::Binary {
                op: BinOp::ILt,
                lhs: Box::new(bits.clone()),
                rhs: Box::new(IrExpr::Uint([0; LANES])),
            };
            let negated = IrExpr::Binary {
                op: BinOp::ISub,
                lhs: Box::new(IrExpr::Uint([0; LANES])),
                rhs: Box::new(bits.clone()),
            };
            return IrExpr::Ternary {
                op: TerOp::Select,
                a: Box::new(negative),
                b: Box::new(negated),
                c: Box::new(bits),
            };
        }
        IrExpr::Unary {
            op: UnOp::Abs,
            value: Box::new(value),
        }
    }

    /// One register index as an integer expression: its literal value, or the
    /// computed one a relative index carries.
    pub(super) fn index_value(&mut self, index: Option<&Index>) -> Result<IrExpr, ShaderError> {
        match index {
            Some(Index::Immediate(value)) => Ok(IrExpr::Uint([*value; LANES])),
            Some(Index::Relative { offset, base }) => self.relative_index(base, *offset),
            None => Err(super::malformed("a register operand without its index")),
        }
    }

    /// The row of the shared array that `x#[index]` names. An index past the end
    /// of its `x#` is undefined in D3D; here it reads the last row.
    fn indexable_row(&mut self, operand: &Operand) -> Result<IrExpr, ShaderError> {
        let (_, first, rows) = operand
            .register()
            .and_then(|register| self.indexable.iter().find(|x| x.0 == register))
            .copied()
            .ok_or_else(|| malformed("an `x#` register that is not declared"))?;
        let index = self.index_value(operand.index(1))?;
        Ok(IrExpr::Binary {
            op: BinOp::IAdd,
            lhs: Box::new(IrExpr::Uint([first; LANES])),
            rhs: Box::new(IrExpr::Binary {
                op: BinOp::UMin,
                lhs: Box::new(index),
                rhs: Box::new(IrExpr::Uint([rows.saturating_sub(1); LANES])),
            }),
        })
    }

    /// `v[expression][register]`: a choice between the vertices there are.
    fn input_of_computed_vertex(&self, register: u32, vertex: &IrExpr) -> IrExpr {
        let last = self.input_vertices.saturating_sub(1);
        let input = |vertex| IrExpr::Input { register, vertex };
        (0..last)
            .rev()
            .fold(input(last), |others, index| IrExpr::Ternary {
                op: TerOp::Select,
                a: Box::new(IrExpr::Binary {
                    op: BinOp::IEq,
                    lhs: Box::new(vertex.clone()),
                    rhs: Box::new(IrExpr::Uint([index; LANES])),
                }),
                b: Box::new(input(index)),
                c: Box::new(others),
            })
    }

    /// The stream operand of a geometry instruction. There is one stream here.
    pub(super) fn first_stream(&mut self) -> Result<(), ShaderError> {
        match self.operand()?.immediate_index(0) {
            Some(0) => Ok(()),
            _ => Err(unsupported("a second geometry output stream")),
        }
    }

    /// `base.x + offset`, as an integer index expression.
    pub(super) fn relative_index(
        &mut self,
        base: &Operand,
        offset: i32,
    ) -> Result<IrExpr, ShaderError> {
        let value = self.operand_value(base)?;
        let index = IrExpr::Convert {
            op: ConvertOp::Bitcast,
            value: Box::new(IrExpr::Swizzle {
                value: Box::new(value),
                lanes: [0; LANES],
            }),
        };
        if offset == 0 {
            return Ok(index);
        }
        Ok(IrExpr::Binary {
            op: BinOp::IAdd,
            lhs: Box::new(index),
            rhs: Box::new(IrExpr::Uint([offset as u32; LANES])),
        })
    }

    /// A destination operand: the register plus its write mask, or `None` for
    /// D3D's null sink.
    pub(super) fn destination(&mut self) -> Result<(Option<Dest>, WriteMask), ShaderError> {
        let operand = self.operand()?;
        self.operand_destination(&operand)
    }

    /// The destination an already-decoded operand token names.
    ///
    /// Split out for the instructions whose first operand is a destination but
    /// whose later operands are not — a UAV atomic takes an optional temp for
    /// the pre-operation value and then a binding, which the uniform
    /// `destination` path cannot express.
    pub(super) fn operand_destination(
        &mut self,
        operand: &Operand,
    ) -> Result<(Option<Dest>, WriteMask), ShaderError> {
        let register = operand
            .register()
            .ok_or_else(|| unsupported("relative destination register"))?;
        let dest = match operand.kind {
            register::TEMP => {
                self.module.temps = self.module.temps.max(register.saturating_add(1));
                Some(Dest::Temp(register))
            }
            register::INDEXABLE_TEMP => Some(Dest::IndexableTemp {
                row: Box::new(self.indexable_row(operand)?),
            }),
            // `o[r0.y + 0]`: a patch-constant phase that computes which factor
            // it writes. The relative index carries the register offset, so the
            // base stays zero.
            register::OUTPUT if !matches!(operand.index(0), Some(Index::Immediate(_))) => {
                Some(Dest::OutputIndexed {
                    base: 0,
                    index: Box::new(self.index_value(operand.index(0))?),
                })
            }
            register::OUTPUT_CONTROL_POINT => {
                return Err(unsupported("`vocp[...]` as a destination"));
            }
            register::OUTPUT | register::OUTPUT_DEPTH => Some(Dest::Output(register)),
            register::NULL => None,
            register::IMMEDIATE_CONSTANT_BUFFER => return Err(unsupported("`icb` destinations")),
            other => {
                return Err(unsupported(format!(
                    "register kind {other} as a destination"
                )));
            }
        };
        Ok((dest, operand.mask))
    }

    /// A declared register (`v#`/`o#`) and its mask.
    pub(super) fn declared_register(
        &mut self,
        expected: &[u32],
    ) -> Result<(u32, WriteMask), ShaderError> {
        let operand = self.operand()?;
        if !expected.contains(&operand.kind) {
            return Err(unsupported(format!(
                "register kind {} where a declared register was expected",
                operand.kind
            )));
        }
        let register = operand
            .register()
            .ok_or_else(|| unsupported("relative declared register"))?;
        Ok((register, operand.mask))
    }

    /// A resource (`t#`), UAV (`u#`) or sampler (`s#`) register number.
    pub(super) fn binding_register(&mut self, expected: &[u32]) -> Result<u32, ShaderError> {
        Ok(self.read_binding(expected)?.0)
    }

    /// The buffer `ld_raw`/`ld_structured` reads: `u#`, or `t#` as
    /// [`SRV_BUFFER`] marks it.
    pub(super) fn read_buffer_binding(&mut self) -> Result<(u32, [u8; LANES]), ShaderError> {
        let operand = self.operand()?;
        let space = match operand.kind {
            register::UAV => 0,
            register::RESOURCE => SRV_BUFFER,
            other => {
                return Err(unsupported(format!(
                    "register kind {other} where a buffer was expected"
                )));
            }
        };
        let register = operand
            .register()
            .ok_or_else(|| unsupported("relative resource binding"))?;
        Ok((register | space, operand.swizzle))
    }

    /// A binding an instruction reads through: its register, and the swizzle
    /// that instruction applies to what it read (`sample r0.y, v0, t0.yxzw`).
    pub(super) fn read_binding(
        &mut self,
        expected: &[u32],
    ) -> Result<(u32, [u8; LANES]), ShaderError> {
        let operand = self.operand()?;
        if !expected.contains(&operand.kind) {
            return Err(unsupported(format!(
                "register kind {} where a resource binding was expected",
                operand.kind
            )));
        }
        let register = operand
            .register()
            .ok_or_else(|| unsupported("relative resource binding"))?;
        Ok((register, operand.swizzle))
    }
}

/// Apply a read swizzle, dropping the identity one.
pub(super) fn swizzle(value: IrExpr, lanes: [u8; LANES]) -> IrExpr {
    if lanes == [0, 1, 2, 3] {
        return value;
    }
    IrExpr::Swizzle {
        value: Box::new(value),
        lanes,
    }
}
