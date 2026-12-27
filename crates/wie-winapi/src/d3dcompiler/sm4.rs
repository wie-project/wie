//! The SM 4.0–5.0 tokenised program format: opcodes, operands, and the chunk
//! encoder the code generator writes through.
//!
//! # What this is
//!
//! An *assembler* for the token stream [`crate::gpu::shader::dxbc`] decodes: the
//! same opcode and register numbers, the same operand-token layout (component
//! selection mode and mask in bits 2–11, register kind in 12–19, index dimension
//! in 20–21, one index-representation field per dimension above that), and the
//! same instruction-length field in bits 24–30 that makes every instruction
//! self-describing.
//!
//! # Why the encoder refuses what it cannot encode
//!
//! Two of the format's conveniences have no representation here because the
//! decoder refuses them: source-operand modifiers (`_neg`, `_abs`) and immediate
//! constant buffers. Code generation therefore negates through `mul …, -1` and
//! materialises constants as `imm32` operands, which are exactly equivalent and
//! keep a single decoding path in the emulator.

/// The opcode numbers this compiler emits (`D3D10_SB_OPCODE_TYPE`).
pub(crate) mod opcode {
    pub(crate) const ADD: u32 = 0;
    pub(crate) const AND: u32 = 1;
    pub(crate) const BREAK: u32 = 2;
    pub(crate) const BREAKC: u32 = 3;
    pub(crate) const CONTINUE: u32 = 7;
    pub(crate) const DISCARD: u32 = 13;
    pub(crate) const DIV: u32 = 14;
    pub(crate) const DP2: u32 = 15;
    pub(crate) const DP3: u32 = 16;
    pub(crate) const DP4: u32 = 17;
    pub(crate) const ELSE: u32 = 18;
    pub(crate) const ENDIF: u32 = 21;
    pub(crate) const ENDLOOP: u32 = 22;
    pub(crate) const EQ: u32 = 24;
    pub(crate) const EXP: u32 = 25;
    pub(crate) const FRC: u32 = 26;
    pub(crate) const GE: u32 = 29;
    pub(crate) const FTOI: u32 = 27;
    pub(crate) const FTOU: u32 = 28;
    pub(crate) const IADD: u32 = 30;
    pub(crate) const IF: u32 = 31;
    pub(crate) const ITOF: u32 = 43;
    pub(crate) const IMAD: u32 = 35;
    pub(crate) const IMUL: u32 = 38;
    pub(crate) const LD: u32 = 45;
    pub(crate) const LOG: u32 = 47;
    pub(crate) const LOOP: u32 = 48;
    pub(crate) const LT: u32 = 49;
    pub(crate) const MAD: u32 = 50;
    pub(crate) const MIN: u32 = 51;
    pub(crate) const MAX: u32 = 52;
    pub(crate) const MOV: u32 = 54;
    pub(crate) const MOVC: u32 = 55;
    pub(crate) const MUL: u32 = 56;
    pub(crate) const NE: u32 = 57;
    pub(crate) const NOP: u32 = 58;
    pub(crate) const NOT: u32 = 59;
    pub(crate) const OR: u32 = 60;
    pub(crate) const RET: u32 = 62;
    pub(crate) const ROUND_NE: u32 = 64;
    pub(crate) const ROUND_NI: u32 = 65;
    pub(crate) const ROUND_PI: u32 = 66;
    pub(crate) const ROUND_Z: u32 = 67;
    pub(crate) const RSQ: u32 = 68;
    pub(crate) const SAMPLE: u32 = 69;
    pub(crate) const SAMPLE_C_LZ: u32 = 71;
    pub(crate) const SAMPLE_L: u32 = 72;
    pub(crate) const SAMPLE_B: u32 = 74;
    pub(crate) const SQRT: u32 = 75;
    pub(crate) const SINCOS: u32 = 77;
    pub(crate) const UTOF: u32 = 86;
    pub(crate) const USHR: u32 = 85;
    pub(crate) const ISHL: u32 = 41;
    pub(crate) const XOR: u32 = 87;
    pub(crate) const DCL_RESOURCE: u32 = 88;
    pub(crate) const DCL_CONSTANT_BUFFER: u32 = 89;
    pub(crate) const DCL_SAMPLER: u32 = 90;
    pub(crate) const DCL_INPUT: u32 = 95;
    pub(crate) const DCL_INPUT_PS: u32 = 98;
    pub(crate) const DCL_OUTPUT: u32 = 101;
    pub(crate) const DCL_OUTPUT_SIV: u32 = 103;
    pub(crate) const DCL_TEMPS: u32 = 104;
    pub(crate) const DCL_THREAD_GROUP: u32 = 155;
    pub(crate) const DCL_UAV_TYPED: u32 = 156;
    pub(crate) const DCL_UAV_STRUCTURED: u32 = 158;
    pub(crate) const STORE_UAV_TYPED: u32 = 164;
    pub(crate) const SYNC: u32 = 190;
}

/// The register kinds this compiler emits (`D3D11_SB_OPERAND_TYPE`).
pub(crate) mod register {
    pub(crate) const TEMP: u32 = 0;
    pub(crate) const INPUT: u32 = 1;
    pub(crate) const OUTPUT: u32 = 2;
    pub(crate) const IMMEDIATE32: u32 = 4;
    pub(crate) const SAMPLER: u32 = 6;
    pub(crate) const RESOURCE: u32 = 7;
    pub(crate) const CONSTANT_BUFFER: u32 = 8;
    pub(crate) const NULL: u32 = 13;
    pub(crate) const UAV: u32 = 30;
    pub(crate) const THREAD_ID: u32 = 32;
    pub(crate) const GROUP_ID: u32 = 33;
    pub(crate) const THREAD_ID_IN_GROUP: u32 = 34;
    pub(crate) const FLATTENED_THREAD_ID: u32 = 36;
}

/// The identity read swizzle.
pub(crate) const IDENTITY: [u8; 4] = [0, 1, 2, 3];
/// The broadcast swizzle: lane 0 in every lane.
pub(crate) const BROADCAST: [u8; 4] = [0, 0, 0, 0];

/// A register an operand can name.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Reg {
    Temp(u32),
    Input(u32),
    Output(u32),
    /// `cb<buffer>[<register>]`.
    Constant {
        buffer: u32,
        register: u32,
    },
    /// A result nobody wants.
    Null,
    /// A four-lane `imm32` literal.
    Immediate([u32; 4]),
    /// One `imm32` component, which is the shape `dcl_thread_group` takes.
    ImmediateWord(u32),
    Resource(u32),
    Sampler(u32),
    Uav(u32),
    /// `SV_DispatchThreadID`.
    ThreadId,
    /// `SV_GroupID`.
    GroupId,
    /// `SV_GroupThreadID`.
    GroupIdInGroup,
    /// `SV_GroupIndex`.
    GroupIndex,
}

/// One operand: a register, the swizzle a read applies, and the mask a write
/// applies.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Operand {
    pub(crate) reg: Reg,
    pub(crate) swizzle: [u8; 4],
    pub(crate) mask: u8,
}

impl Operand {
    /// A read of all four lanes.
    pub(crate) fn read(reg: Reg) -> Self {
        Self {
            reg,
            swizzle: IDENTITY,
            mask: 0xF,
        }
    }

    /// A read with `swizzle`.
    pub(crate) fn read_swizzled(reg: Reg, swizzle: [u8; 4]) -> Self {
        Self {
            reg,
            swizzle,
            mask: 0xF,
        }
    }

    /// A write to the lanes in `mask`.
    pub(crate) fn write(reg: Reg, mask: u8) -> Self {
        Self {
            reg,
            swizzle: IDENTITY,
            mask,
        }
    }

    /// The operand's token words.
    ///
    /// A read with the identity swizzle is encoded in mask mode with every lane
    /// selected, which is one word shorter than a swizzle token and means the
    /// same thing; every other read uses swizzle mode.
    fn words(&self, destination: bool) -> Vec<u32> {
        if let Reg::Immediate(lanes) = self.reg {
            let mut words = vec![2 | (0xF << 4) | (register::IMMEDIATE32 << 12)];
            words.extend_from_slice(&lanes);
            return words;
        }
        if let Reg::ImmediateWord(value) = self.reg {
            return vec![2 | (1 << 4) | (register::IMMEDIATE32 << 12), value];
        }
        let (kind, dimensions, indices): (u32, u32, Vec<u32>) = match self.reg {
            Reg::Temp(register) => (register::TEMP, 1, vec![register]),
            Reg::Input(register) => (register::INPUT, 1, vec![register]),
            Reg::Output(register) => (register::OUTPUT, 1, vec![register]),
            Reg::Constant { buffer, register } => {
                (register::CONSTANT_BUFFER, 2, vec![buffer, register])
            }
            Reg::Resource(register) => (register::RESOURCE, 1, vec![register]),
            Reg::Sampler(register) => (register::SAMPLER, 1, vec![register]),
            Reg::Uav(register) => (register::UAV, 1, vec![register]),
            Reg::Null => (register::NULL, 0, Vec::new()),
            Reg::ThreadId => (register::THREAD_ID, 0, Vec::new()),
            Reg::GroupId => (register::GROUP_ID, 0, Vec::new()),
            Reg::GroupIdInGroup => (register::THREAD_ID_IN_GROUP, 0, Vec::new()),
            Reg::GroupIndex => (register::FLATTENED_THREAD_ID, 0, Vec::new()),
            Reg::Immediate(_) | Reg::ImmediateWord(_) => (register::IMMEDIATE32, 0, Vec::new()),
        };
        let mut token = 2 | (kind << 12) | (dimensions << 20);
        if destination || self.swizzle == IDENTITY {
            token |= u32::from(self.mask) << 4;
        } else {
            let mut field = 0u32;
            for (lane, source) in self.swizzle.iter().enumerate() {
                field |= u32::from(*source & 3) << (lane * 2);
            }
            token |= 1 << 2;
            token |= field << 4;
        }
        let mut words = Vec::with_capacity(1 + indices.len());
        words.push(token);
        words.extend_from_slice(&indices);
        words
    }
}

/// One program under construction: the instruction words of a shader.
#[derive(Clone, Debug, Default)]
pub(crate) struct Asm {
    words: Vec<u32>,
}

impl Asm {
    /// Append one ALU instruction: `operands[0]` is the destination.
    ///
    /// `extra` carries the opcode token's non-length bits: the `_sat` modifier,
    /// and `if_nz`'s test.
    pub(crate) fn instruction(&mut self, opcode: u32, extra: u32, operands: &[Operand]) {
        let mut encoded: Vec<Vec<u32>> = Vec::with_capacity(operands.len());
        for (index, operand) in operands.iter().enumerate() {
            encoded.push(operand.words(index == 0));
        }
        self.push_instruction(opcode, extra, &encoded);
    }

    /// Append a declaration, whose operands are all reads.
    pub(crate) fn declaration(&mut self, opcode: u32, extra: u32, operands: &[Operand]) {
        let encoded: Vec<Vec<u32>> = operands
            .iter()
            .map(|operand| operand.words(false))
            .collect();
        self.push_instruction(opcode, extra, &encoded);
    }

    /// Append a declaration carrying chained extended tokens.
    ///
    /// `extended` are the raw words between the opcode token and the operands:
    /// a `dcl_resource`'s `D3D11_SB_EXTENDED_OPCODE_RESOURCE_DIM`, which is how
    /// a texture's dimension is declared.
    pub(crate) fn extended_declaration(
        &mut self,
        opcode: u32,
        extended: &[u32],
        extra: u32,
        operands: &[Operand],
    ) {
        let mut length = 1usize.saturating_add(extended.len());
        let mut encoded: Vec<Vec<u32>> = Vec::with_capacity(operands.len());
        for operand in operands {
            let words = operand.words(false);
            length = length.saturating_add(words.len());
            encoded.push(words);
        }
        let length_field = u32::try_from(length).unwrap_or(0) & 0x7F;
        self.words
            .push(opcode | extra | EXTENDED | (length_field << 24));
        self.words.extend_from_slice(extended);
        for words in encoded {
            self.words.extend_from_slice(&words);
        }
    }

    /// Append an instruction whose operands are already encoded.
    fn push_instruction(&mut self, opcode: u32, extra: u32, encoded: &[Vec<u32>]) {
        let length: usize = 1 + encoded.iter().map(Vec::len).sum::<usize>();
        let length_field = u32::try_from(length).unwrap_or(0) & 0x7F;
        self.words.push(opcode | extra | (length_field << 24));
        for words in encoded {
            self.words.extend_from_slice(words);
        }
    }

    /// Append raw words: the chained extended token of a `dcl_*`, and the
    /// `dcl_thread_group` operand.
    pub(crate) fn push_words(&mut self, words: &[u32]) {
        self.words.extend_from_slice(words);
    }

    /// The instruction words.
    pub(crate) fn words(&self) -> &[u32] {
        &self.words
    }

    /// The instruction words, consumed.
    pub(crate) fn into_words(self) -> Vec<u32> {
        self.words
    }
}

/// `D3D10_SB_INSTRUCTION_SATURATE`.
pub(crate) const SATURATE: u32 = 0x0000_2000;
/// `D3D10_SB_INSTRUCTION_TEST_NONZERO`.
pub(crate) const TEST_NONZERO: u32 = 0x0004_0000;
/// `D3D11_SB_INSTRUCTION_EXTENDED_OPCODE`.
pub(crate) const EXTENDED: u32 = 0x8000_0000;
