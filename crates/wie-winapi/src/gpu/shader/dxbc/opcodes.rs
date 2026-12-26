//! The tokenized-format constant tables the SM 4.0–5.1 decoder reads.
//!
//! Opcode numbers are the D3D10/D3D11 tokenized program format's
//! `D3D10_SB_OPCODE_TYPE`, register kinds its `D3D11_SB_OPERAND_TYPE`, and the
//! masks the fields of an opcode token. They are shared by the instruction
//! dispatcher ([`super::stream`]) and the operand decoder ([`super::operand`]).

// Opcode numbers are the D3D10/D3D11 tokenized program format's
// `D3D10_SB_OPCODE_TYPE`. Only the opcodes this front end lowers are named; any
// other value is refused by number.
pub(super) const OP_ADD: u32 = 0;
pub(super) const OP_AND: u32 = 1;
pub(super) const OP_BREAK: u32 = 2;
pub(super) const OP_BREAKC: u32 = 3;
pub(super) const OP_CASE: u32 = 6;
pub(super) const OP_CONTINUE: u32 = 7;
/// `cut`: end the output strip.
pub(super) const OP_CUT: u32 = 9;
pub(super) const OP_CONTINUEC: u32 = 8;
pub(super) const OP_DEFAULT: u32 = 10;
pub(super) const OP_DERIV_RTX: u32 = 11;
pub(super) const OP_DERIV_RTY: u32 = 12;
pub(super) const OP_DERIV_RTX_COARSE: u32 = 122;
pub(super) const OP_DERIV_RTX_FINE: u32 = 123;
pub(super) const OP_DERIV_RTY_COARSE: u32 = 124;
pub(super) const OP_DERIV_RTY_FINE: u32 = 125;
pub(super) const OP_DISCARD: u32 = 13;
pub(super) const OP_DIV: u32 = 14;
pub(super) const OP_DP2: u32 = 15;
pub(super) const OP_DP3: u32 = 16;
pub(super) const OP_DP4: u32 = 17;
pub(super) const OP_ELSE: u32 = 18;
/// `emit`: one output vertex.
pub(super) const OP_EMIT: u32 = 19;
pub(super) const OP_EMIT_THEN_CUT: u32 = 20;
pub(super) const OP_ENDIF: u32 = 21;
pub(super) const OP_ENDLOOP: u32 = 22;
pub(super) const OP_ENDSWITCH: u32 = 23;
pub(super) const OP_EQ: u32 = 24;
pub(super) const OP_EXP: u32 = 25;
pub(super) const OP_FRC: u32 = 26;
pub(super) const OP_FTOI: u32 = 27;
pub(super) const OP_FTOU: u32 = 28;
pub(super) const OP_GE: u32 = 29;
pub(super) const OP_IADD: u32 = 30;
pub(super) const OP_IF: u32 = 31;
pub(super) const OP_IEQ: u32 = 32;
pub(super) const OP_IGE: u32 = 33;
pub(super) const OP_ILT: u32 = 34;
pub(super) const OP_IMAD: u32 = 35;
pub(super) const OP_IMAX: u32 = 36;
pub(super) const OP_IMIN: u32 = 37;
pub(super) const OP_IMUL: u32 = 38;
pub(super) const OP_INE: u32 = 39;
pub(super) const OP_INEG: u32 = 40;
pub(super) const OP_ISHL: u32 = 41;
pub(super) const OP_ISHR: u32 = 42;
pub(super) const OP_ITOF: u32 = 43;
pub(super) const OP_LD: u32 = 45;
pub(super) const OP_LOG: u32 = 47;
pub(super) const OP_LOOP: u32 = 48;
pub(super) const OP_LT: u32 = 49;
pub(super) const OP_MAD: u32 = 50;
pub(super) const OP_MIN: u32 = 51;
pub(super) const OP_MAX: u32 = 52;
pub(super) const OP_CUSTOMDATA: u32 = 53;
pub(super) const OP_MOV: u32 = 54;
pub(super) const OP_MOVC: u32 = 55;
pub(super) const OP_MUL: u32 = 56;
pub(super) const OP_NE: u32 = 57;
pub(super) const OP_NOP: u32 = 58;
pub(super) const OP_NOT: u32 = 59;
pub(super) const OP_OR: u32 = 60;
pub(super) const OP_RESINFO: u32 = 61;
pub(super) const OP_RET: u32 = 62;
pub(super) const OP_RETC: u32 = 63;
pub(super) const OP_ROUND_NE: u32 = 64;
pub(super) const OP_ROUND_NI: u32 = 65;
pub(super) const OP_ROUND_PI: u32 = 66;
pub(super) const OP_ROUND_Z: u32 = 67;
pub(super) const OP_RSQ: u32 = 68;
pub(super) const OP_SAMPLE: u32 = 69;
pub(super) const OP_SAMPLE_C: u32 = 70;
pub(super) const OP_SAMPLE_C_LZ: u32 = 71;
pub(super) const OP_SAMPLE_L: u32 = 72;
pub(super) const OP_SAMPLE_B: u32 = 74;
pub(super) const OP_SQRT: u32 = 75;
pub(super) const OP_SWITCH: u32 = 76;
pub(super) const OP_SINCOS: u32 = 77;
pub(super) const OP_UDIV: u32 = 78;
pub(super) const OP_ULT: u32 = 79;
pub(super) const OP_UGE: u32 = 80;
pub(super) const OP_UMUL: u32 = 81;
pub(super) const OP_UMAD: u32 = 82;
pub(super) const OP_UMAX: u32 = 83;
pub(super) const OP_UMIN: u32 = 84;
pub(super) const OP_USHR: u32 = 85;
pub(super) const OP_UTOF: u32 = 86;
pub(super) const OP_XOR: u32 = 87;
pub(super) const OP_DCL_RESOURCE: u32 = 88;
pub(super) const OP_DCL_CONSTANT_BUFFER: u32 = 89;
pub(super) const OP_DCL_SAMPLER: u32 = 90;
/// `dcl_indexrange`: the range a relative-indexed register may reach.
pub(super) const OP_DCL_INDEX_RANGE: u32 = 91;
pub(super) const OP_DCL_GS_OUTPUT_TOPOLOGY: u32 = 92;
pub(super) const OP_DCL_GS_INPUT_PRIMITIVE: u32 = 93;
pub(super) const OP_DCL_MAX_OUTPUT_VERTEX_COUNT: u32 = 94;
pub(super) const OP_DCL_INPUT: u32 = 95;
pub(super) const OP_DCL_INPUT_SGV: u32 = 96;
pub(super) const OP_DCL_INPUT_SIV: u32 = 97;
pub(super) const OP_DCL_INPUT_PS: u32 = 98;
pub(super) const OP_DCL_INPUT_PS_SGV: u32 = 99;
pub(super) const OP_DCL_INPUT_PS_SIV: u32 = 100;
pub(super) const OP_DCL_OUTPUT: u32 = 101;
pub(super) const OP_DCL_OUTPUT_SGV: u32 = 102;
pub(super) const OP_DCL_OUTPUT_SIV: u32 = 103;
pub(super) const OP_DCL_TEMPS: u32 = 104;
pub(super) const OP_DCL_INDEXABLE_TEMP: u32 = 105;
pub(super) const OP_DCL_GLOBAL_FLAGS: u32 = 106;
pub(super) const OP_RCP: u32 = 129;
pub(super) const OP_F32TOF16: u32 = 130;
pub(super) const OP_F16TOF32: u32 = 131;
pub(super) const OP_COUNTBITS: u32 = 134;
pub(super) const OP_FIRSTBIT_HI: u32 = 135;
pub(super) const OP_FIRSTBIT_LO: u32 = 136;
pub(super) const OP_FIRSTBIT_SHI: u32 = 137;
pub(super) const OP_UBFE: u32 = 138;
pub(super) const OP_IBFE: u32 = 139;
pub(super) const OP_BFI: u32 = 140;
pub(super) const OP_BFREV: u32 = 141;
pub(super) const OP_SWAPC: u32 = 142;
// Hull shader structure: `dcl_tessellator_*` declarations inside `hs_decls`,
// then one body per phase. The numbering continues the opcode table after the
// DX10.1 range (`HS_DECLS` is 113, `HS_CONTROL_POINT_PHASE` 114,
// `HS_FORK_PHASE` 115, `HS_JOIN_PHASE` 116), and the tessellation declarations
// after the function-table ones (`DCL_INPUT_CONTROL_POINT_COUNT` is 147).
pub(super) const OP_HS_DECLS: u32 = 113;
pub(super) const OP_HS_CONTROL_POINT_PHASE: u32 = 114;
pub(super) const OP_HS_FORK_PHASE: u32 = 115;
pub(super) const OP_HS_JOIN_PHASE: u32 = 116;
// Shader Model 5 names the stream in every one of these, also when it has one.
pub(super) const OP_EMIT_STREAM: u32 = 117;
pub(super) const OP_CUT_STREAM: u32 = 118;
pub(super) const OP_EMIT_THEN_CUT_STREAM: u32 = 119;
pub(super) const OP_DCL_STREAM: u32 = 143;
pub(super) const OP_DCL_INPUT_CONTROL_POINT_COUNT: u32 = 147;
pub(super) const OP_DCL_OUTPUT_CONTROL_POINT_COUNT: u32 = 148;
pub(super) const OP_DCL_TESS_DOMAIN: u32 = 149;
pub(super) const OP_DCL_TESS_PARTITIONING: u32 = 150;
pub(super) const OP_DCL_TESS_OUTPUT_PRIMITIVE: u32 = 151;
pub(super) const OP_DCL_HS_MAX_TESSFACTOR: u32 = 152;
pub(super) const OP_DCL_HS_FORK_PHASE_INSTANCE_COUNT: u32 = 153;
pub(super) const OP_DCL_HS_JOIN_PHASE_INSTANCE_COUNT: u32 = 154;
pub(super) const OP_DCL_THREAD_GROUP: u32 = 155;
pub(super) const OP_DCL_UAV_TYPED: u32 = 156;
pub(super) const OP_DCL_UAV_RAW: u32 = 157;
pub(super) const OP_DCL_UAV_STRUCTURED: u32 = 158;
pub(super) const OP_DCL_RESOURCE_RAW: u32 = 161;
pub(super) const OP_DCL_RESOURCE_STRUCTURED: u32 = 162;
pub(super) const OP_LD_UAV_TYPED: u32 = 163;
pub(super) const OP_STORE_UAV_TYPED: u32 = 164;
pub(super) const OP_LD_RAW: u32 = 165;
pub(super) const OP_STORE_RAW: u32 = 166;
pub(super) const OP_LD_STRUCTURED: u32 = 167;
pub(super) const OP_STORE_STRUCTURED: u32 = 168;
pub(super) const OP_ATOMIC_AND: u32 = 169;
pub(super) const OP_ATOMIC_OR: u32 = 170;
pub(super) const OP_ATOMIC_XOR: u32 = 171;
pub(super) const OP_ATOMIC_CMP_STORE: u32 = 172;
pub(super) const OP_ATOMIC_IADD: u32 = 173;
pub(super) const OP_ATOMIC_IMAX: u32 = 174;
pub(super) const OP_ATOMIC_IMIN: u32 = 175;
pub(super) const OP_ATOMIC_UMAX: u32 = 176;
pub(super) const OP_ATOMIC_UMIN: u32 = 177;
pub(super) const OP_IMM_ATOMIC_ALLOC: u32 = 178;
pub(super) const OP_IMM_ATOMIC_CONSUME: u32 = 179;
pub(super) const OP_IMM_ATOMIC_IADD: u32 = 180;
pub(super) const OP_IMM_ATOMIC_AND: u32 = 181;
pub(super) const OP_IMM_ATOMIC_OR: u32 = 182;
pub(super) const OP_IMM_ATOMIC_XOR: u32 = 183;
pub(super) const OP_IMM_ATOMIC_EXCH: u32 = 184;
pub(super) const OP_IMM_ATOMIC_CMP_EXCH: u32 = 185;
pub(super) const OP_IMM_ATOMIC_IMAX: u32 = 186;
pub(super) const OP_IMM_ATOMIC_IMIN: u32 = 187;
pub(super) const OP_IMM_ATOMIC_UMAX: u32 = 188;
pub(super) const OP_IMM_ATOMIC_UMIN: u32 = 189;
pub(super) const OP_SYNC: u32 = 190;

// The double-precision opcodes. The tokenized format numbers them after `sync`,
// in the order the header lists them: SM 5.0's twelve, then the SM 5.1 additions
// after the reserved slot.
pub(super) const OP_DADD: u32 = 191;
pub(super) const OP_DMAX: u32 = 192;
pub(super) const OP_DMIN: u32 = 193;
pub(super) const OP_DMUL: u32 = 194;
pub(super) const OP_DEQ: u32 = 195;
pub(super) const OP_DGE: u32 = 196;
pub(super) const OP_DLT: u32 = 197;
pub(super) const OP_DNE: u32 = 198;
pub(super) const OP_DMOV: u32 = 199;
pub(super) const OP_DMOVC: u32 = 200;
pub(super) const OP_DTOF: u32 = 201;
pub(super) const OP_FTOD: u32 = 202;
pub(super) const OP_DDIV: u32 = 210;
pub(super) const OP_DFMA: u32 = 211;
pub(super) const OP_DRCP: u32 = 212;
pub(super) const OP_DTOI: u32 = 214;
pub(super) const OP_DTOU: u32 = 215;
pub(super) const OP_ITOD: u32 = 216;
pub(super) const OP_UTOD: u32 = 217;

/// `D3D10_SB_OPCODE_CUSTOMDATA`'s class for an inline constant buffer.
pub(super) const CUSTOMDATA_DCL_IMMEDIATE_CONSTANT_BUFFER: u32 = 3;

/// Whether an instruction's source operands are read as integers, which is
/// what decides an operand modifier's `_neg`: an integer negate is two's
/// complement, a float one flips the sign bit.
pub(super) const fn integer_operands(opcode: u32) -> bool {
    matches!(
        opcode,
        OP_IADD
            | OP_IEQ
            | OP_IGE
            | OP_ILT
            | OP_IMAD
            | OP_IMAX
            | OP_IMIN
            | OP_IMUL
            | OP_INE
            | OP_INEG
            | OP_ISHL
            | OP_ISHR
            | OP_ITOF
            | OP_UDIV
            | OP_COUNTBITS
            | OP_FIRSTBIT_HI
            | OP_FIRSTBIT_LO
            | OP_FIRSTBIT_SHI
            | OP_UBFE
            | OP_IBFE
            | OP_BFI
            | OP_BFREV
            | OP_ULT
            | OP_UGE
            | OP_UMUL
            | OP_UMAD
            | OP_UMAX
            | OP_UMIN
            | OP_USHR
            | OP_AND
            | OP_NOT
            | OP_OR
            | OP_XOR
            // The whole atomic family operates on 32-bit words.
            | OP_ATOMIC_AND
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
            | OP_IMM_ATOMIC_UMIN
    )
}

/// `dcl_input_control_point_count` / `dcl_output_control_point_count`: the
/// control point count, as the six-bit field the token carries at bit 11.
pub(super) const DCL_CONTROL_POINT_COUNT_MASK: u32 = 0x0001_F800;
pub(super) const DCL_CONTROL_POINT_COUNT_SHIFT: u32 = 11;
/// `dcl_tessellator_domain`: two bits at 11.
pub(super) const DCL_TESS_DOMAIN_MASK: u32 = 0x0000_1800;
/// `dcl_tessellator_partitioning` / `dcl_tessellator_output_primitive`: three
/// bits at 11.
pub(super) const DCL_TESS_MODE_MASK: u32 = 0x0000_3800;
pub(super) const DCL_TESS_MODE_SHIFT: u32 = 11;

/// Bits of an opcode token: instruction length, extended-token flag, saturate,
/// the `_z`/`_nz` test, and `resinfo`'s return type.
pub(super) const INSTRUCTION_LENGTH_MASK: u32 = 0x7F00_0000;
pub(super) const INSTRUCTION_LENGTH_SHIFT: u32 = 24;
pub(super) const OPCODE_EXTENDED: u32 = 0x8000_0000;
pub(super) const INSTRUCTION_SATURATE: u32 = 0x0000_2000;
pub(super) const TEST_NONZERO: u32 = 0x0004_0000;
/// `dcl_gs_input_primitive` / `dcl_gs_output_primitive_topology`: the declared
/// primitive, as the six-bit field `D3D10_SB_PRIMITIVE_MASK` (`0x0001_F800`)
/// of the opcode token.
pub(super) const DCL_GS_PRIMITIVE_SHIFT: u32 = 11;
pub(super) const DCL_GS_PRIMITIVE_MASK: u32 = 0x3F;
pub(super) const RESINFO_RETURN_TYPE_MASK: u32 = 0x0000_1800;
pub(super) const RESINFO_RETURN_TYPE_SHIFT: u32 = 11;

/// Register kinds, decoded from the operand token's type field (bits 12–19).
///
/// The values are the D3D11 tokenized program format's
/// `D3D11_SB_OPERAND_TYPE`; only the kinds this front end lowers are named.
pub(super) mod register {
    pub(in super::super) const TEMP: u32 = 0;
    pub(in super::super) const INPUT: u32 = 1;
    pub(in super::super) const OUTPUT: u32 = 2;
    pub(in super::super) const INDEXABLE_TEMP: u32 = 3;
    pub(in super::super) const IMMEDIATE32: u32 = 4;
    pub(in super::super) const IMMEDIATE64: u32 = 5;
    pub(in super::super) const SAMPLER: u32 = 6;
    pub(in super::super) const RESOURCE: u32 = 7;
    pub(in super::super) const CONSTANT_BUFFER: u32 = 8;
    pub(in super::super) const IMMEDIATE_CONSTANT_BUFFER: u32 = 9;
    /// `vPrim`: the number of the primitive.
    pub(in super::super) const INPUT_PRIMITIVE_ID: u32 = 11;
    pub(in super::super) const OUTPUT_DEPTH: u32 = 12;
    /// `vOutputControlPointID`: which control point the hull phase writes.
    pub(in super::super) const OUTPUT_CONTROL_POINT_ID: u32 = 22;
    /// `vForkInstanceID`.
    pub(in super::super) const INPUT_FORK_INSTANCE_ID: u32 = 23;
    /// `vJoinInstanceID`.
    pub(in super::super) const INPUT_JOIN_INSTANCE_ID: u32 = 24;
    /// `vicp[control point][register]`, also the hull control point phase's `v#`.
    pub(in super::super) const INPUT_CONTROL_POINT: u32 = 25;
    /// `vocp[control point][register]`.
    pub(in super::super) const OUTPUT_CONTROL_POINT: u32 = 26;
    /// `vpc[register]`.
    pub(in super::super) const INPUT_PATCH_CONSTANT: u32 = 27;
    /// `vDomain`.
    pub(in super::super) const INPUT_DOMAIN_POINT: u32 = 28;
    /// The sink a masked-out write targets.
    pub(in super::super) const NULL: u32 = 13;
    pub(in super::super) const UAV: u32 = 30;
    pub(in super::super) const THREAD_ID: u32 = 32;
    pub(in super::super) const GROUP_ID: u32 = 33;
    pub(in super::super) const THREAD_ID_IN_GROUP: u32 = 34;
    pub(in super::super) const FLATTENED_THREAD_ID: u32 = 36;
}
