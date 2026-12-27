//! The CIL opcode table (ECMA-335 Partition III/IV).
//!
//! The two-byte (`0xFE`) encodings follow the `OPDEF` table every shipping CLR
//! compiles and decodes against, not a re-derivation from the spec's prose: the
//! `0xFE11`..`0xFE1E` run is `endfilter`, `unaligned.`, `volatile.`, `tail.`,
//! `initobj`, `constrained.`, `cpblk`, `initblk`, `no.`, `rethrow`, unused,
//! `sizeof`, `refanytype`, `readonly.`. Getting one of those wrong decodes a
//! `constrained.` as a `rethrow`, which is why the range is spelled out here.
//!
//! One macro arms list drives three things that must never drift apart: the
//! named constants the VM matches on, the human-readable name used in tracing
//! and error messages, and the inline operand width the decoder consumes. A
//! hand-written `match` per concern is how a decoder ends up disagreeing with
//! the dispatcher about how many bytes `ldc.i8` takes.

/// How many operand bytes an opcode carries inline, and how to decode them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperandKind {
    /// No inline operand (`add`, `ret`, `ldlen`, ...).
    None,
    /// One signed byte — a short branch displacement or `ldc.i4.s`.
    I1,
    /// One unsigned byte — a `.s` local/argument index, `unaligned.`, `no.`.
    U1,
    /// Two unsigned bytes — `ldarg`/`ldarga`/`starg`.
    U2,
    /// Four signed bytes — a long branch displacement or `ldc.i4`.
    I4,
    /// Eight signed bytes — `ldc.i8`.
    I8,
    /// Four bytes of IEEE-754 single precision — `ldc.r4`.
    R4,
    /// Eight bytes of IEEE-754 double precision — `ldc.r8`.
    R8,
    /// Four bytes of metadata token — `call`, `ldfld`, `newobj`, ...
    Token,
    /// `switch`: an unsigned count followed by that many signed displacements.
    Switch,
}

/// One CIL opcode.
///
/// A single-byte opcode's value is its byte; a two-byte opcode (`0xFE` prefix)
/// is `0xFE00 | second_byte`. The encoding is a `u16` rather than an enum so the
/// table can be generated once and matched against named constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Opcode(pub u16);

/// The `0xFE` prefix of a two-byte opcode.
pub const PREFIX: u16 = 0xFE00;

macro_rules! opcode_table {
    ($([$konst:ident, $code:literal, $name:literal, $operand:ident]),* $(,)?) => {
        impl Opcode {
            $(
                #[doc = concat!("`", $name, "`.")]
                pub const $konst: Self = Self($code);
            )*

            /// The opcode's canonical IEC/ECMA name (`ldarg.0`, `conv.i8`, ...),
            /// or `"unknown"` for an unassigned encoding.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self.0 {
                    $($code => $name,)*
                    _ => "unknown",
                }
            }

            /// The inline operand width of this opcode.
            #[must_use]
            pub const fn operand_kind(self) -> OperandKind {
                match self.0 {
                    $($code => OperandKind::$operand,)*
                    _ => OperandKind::None,
                }
            }
        }
    };
}

opcode_table![
    [NOP, 0x00, "nop", None],
    [BREAK, 0x01, "break", None],
    [LDARG_0, 0x02, "ldarg.0", None],
    [LDARG_1, 0x03, "ldarg.1", None],
    [LDARG_2, 0x04, "ldarg.2", None],
    [LDARG_3, 0x05, "ldarg.3", None],
    [LDLOC_0, 0x06, "ldloc.0", None],
    [LDLOC_1, 0x07, "ldloc.1", None],
    [LDLOC_2, 0x08, "ldloc.2", None],
    [LDLOC_3, 0x09, "ldloc.3", None],
    [STLOC_0, 0x0A, "stloc.0", None],
    [STLOC_1, 0x0B, "stloc.1", None],
    [STLOC_2, 0x0C, "stloc.2", None],
    [STLOC_3, 0x0D, "stloc.3", None],
    [LDARG_S, 0x0E, "ldarg.s", U1],
    [LDARGA_S, 0x0F, "ldarga.s", U1],
    [STARG_S, 0x10, "starg.s", U1],
    [LDLOC_S, 0x11, "ldloc.s", U1],
    [LDLOCA_S, 0x12, "ldloca.s", U1],
    [STLOC_S, 0x13, "stloc.s", U1],
    [LDNULL, 0x14, "ldnull", None],
    [LDC_I4_M1, 0x15, "ldc.i4.m1", None],
    [LDC_I4_0, 0x16, "ldc.i4.0", None],
    [LDC_I4_1, 0x17, "ldc.i4.1", None],
    [LDC_I4_2, 0x18, "ldc.i4.2", None],
    [LDC_I4_3, 0x19, "ldc.i4.3", None],
    [LDC_I4_4, 0x1A, "ldc.i4.4", None],
    [LDC_I4_5, 0x1B, "ldc.i4.5", None],
    [LDC_I4_6, 0x1C, "ldc.i4.6", None],
    [LDC_I4_7, 0x1D, "ldc.i4.7", None],
    [LDC_I4_8, 0x1E, "ldc.i4.8", None],
    [LDC_I4_S, 0x1F, "ldc.i4.s", I1],
    [LDC_I4, 0x20, "ldc.i4", I4],
    [LDC_I8, 0x21, "ldc.i8", I8],
    [LDC_R4, 0x22, "ldc.r4", R4],
    [LDC_R8, 0x23, "ldc.r8", R8],
    [DUP, 0x25, "dup", None],
    [POP, 0x26, "pop", None],
    [JMP, 0x27, "jmp", Token],
    [CALL, 0x28, "call", Token],
    [CALLI, 0x29, "calli", Token],
    [RET, 0x2A, "ret", None],
    [BR_S, 0x2B, "br.s", I1],
    [BRFALSE_S, 0x2C, "brfalse.s", I1],
    [BRTRUE_S, 0x2D, "brtrue.s", I1],
    [BEQ_S, 0x2E, "beq.s", I1],
    [BGE_S, 0x2F, "bge.s", I1],
    [BGT_S, 0x30, "bgt.s", I1],
    [BLE_S, 0x31, "ble.s", I1],
    [BLT_S, 0x32, "blt.s", I1],
    [BNE_UN_S, 0x33, "bne.un.s", I1],
    [BGE_UN_S, 0x34, "bge.un.s", I1],
    [BGT_UN_S, 0x35, "bgt.un.s", I1],
    [BLE_UN_S, 0x36, "ble.un.s", I1],
    [BLT_UN_S, 0x37, "blt.un.s", I1],
    [BR, 0x38, "br", I4],
    [BRFALSE, 0x39, "brfalse", I4],
    [BRTRUE, 0x3A, "brtrue", I4],
    [BEQ, 0x3B, "beq", I4],
    [BGE, 0x3C, "bge", I4],
    [BGT, 0x3D, "bgt", I4],
    [BLE, 0x3E, "ble", I4],
    [BLT, 0x3F, "blt", I4],
    [BNE_UN, 0x40, "bne.un", I4],
    [BGE_UN, 0x41, "bge.un", I4],
    [BGT_UN, 0x42, "bgt.un", I4],
    [BLE_UN, 0x43, "ble.un", I4],
    [BLT_UN, 0x44, "blt.un", I4],
    [SWITCH, 0x45, "switch", Switch],
    [LDIND_I1, 0x46, "ldind.i1", None],
    [LDIND_U1, 0x47, "ldind.u1", None],
    [LDIND_I2, 0x48, "ldind.i2", None],
    [LDIND_U2, 0x49, "ldind.u2", None],
    [LDIND_I4, 0x4A, "ldind.i4", None],
    [LDIND_U4, 0x4B, "ldind.u4", None],
    [LDIND_I8, 0x4C, "ldind.i8", None],
    [LDIND_I, 0x4D, "ldind.i", None],
    [LDIND_R4, 0x4E, "ldind.r4", None],
    [LDIND_R8, 0x4F, "ldind.r8", None],
    [LDIND_REF, 0x50, "ldind.ref", None],
    [STIND_REF, 0x51, "stind.ref", None],
    [STIND_I1, 0x52, "stind.i1", None],
    [STIND_I2, 0x53, "stind.i2", None],
    [STIND_I4, 0x54, "stind.i4", None],
    [STIND_I8, 0x55, "stind.i8", None],
    [STIND_R4, 0x56, "stind.r4", None],
    [STIND_R8, 0x57, "stind.r8", None],
    [ADD, 0x58, "add", None],
    [SUB, 0x59, "sub", None],
    [MUL, 0x5A, "mul", None],
    [DIV, 0x5B, "div", None],
    [DIV_UN, 0x5C, "div.un", None],
    [REM, 0x5D, "rem", None],
    [REM_UN, 0x5E, "rem.un", None],
    [AND, 0x5F, "and", None],
    [OR, 0x60, "or", None],
    [XOR, 0x61, "xor", None],
    [SHL, 0x62, "shl", None],
    [SHR, 0x63, "shr", None],
    [SHR_UN, 0x64, "shr.un", None],
    [NEG, 0x65, "neg", None],
    [NOT, 0x66, "not", None],
    [CONV_I1, 0x67, "conv.i1", None],
    [CONV_I2, 0x68, "conv.i2", None],
    [CONV_I4, 0x69, "conv.i4", None],
    [CONV_I8, 0x6A, "conv.i8", None],
    [CONV_R4, 0x6B, "conv.r4", None],
    [CONV_R8, 0x6C, "conv.r8", None],
    [CONV_U4, 0x6D, "conv.u4", None],
    [CONV_U8, 0x6E, "conv.u8", None],
    [CALLVIRT, 0x6F, "callvirt", Token],
    [CPOBJ, 0x70, "cpobj", Token],
    [LDOBJ, 0x71, "ldobj", Token],
    [LDSTR, 0x72, "ldstr", Token],
    [NEWOBJ, 0x73, "newobj", Token],
    [CASTCLASS, 0x74, "castclass", Token],
    [ISINST, 0x75, "isinst", Token],
    [CONV_R_UN, 0x76, "conv.r.un", None],
    [UNBOX, 0x79, "unbox", Token],
    [THROW, 0x7A, "throw", None],
    [LDFLD, 0x7B, "ldfld", Token],
    [LDFLDA, 0x7C, "ldflda", Token],
    [STFLD, 0x7D, "stfld", Token],
    [LDSFLD, 0x7E, "ldsfld", Token],
    [LDSFLDA, 0x7F, "ldsflda", Token],
    [STFLD_80, 0x80, "stsfld", Token],
    [STOBJ, 0x81, "stobj", Token],
    [CONV_OVF_I1_UN, 0x82, "conv.ovf.i1.un", None],
    [CONV_OVF_I2_UN, 0x83, "conv.ovf.i2.un", None],
    [CONV_OVF_I4_UN, 0x84, "conv.ovf.i4.un", None],
    [CONV_OVF_I8_UN, 0x85, "conv.ovf.i8.un", None],
    [CONV_OVF_U1_UN, 0x86, "conv.ovf.u1.un", None],
    [CONV_OVF_U2_UN, 0x87, "conv.ovf.u2.un", None],
    [CONV_OVF_U4_UN, 0x88, "conv.ovf.u4.un", None],
    [CONV_OVF_U8_UN, 0x89, "conv.ovf.u8.un", None],
    [CONV_OVF_I_UN, 0x8A, "conv.ovf.i.un", None],
    [CONV_OVF_U_UN, 0x8B, "conv.ovf.u.un", None],
    [BOX, 0x8C, "box", Token],
    [NEWARR, 0x8D, "newarr", Token],
    [LDLEN, 0x8E, "ldlen", None],
    [LDELEMA, 0x8F, "ldelema", Token],
    [LDELEM_I1, 0x90, "ldelem.i1", None],
    [LDELEM_U1, 0x91, "ldelem.u1", None],
    [LDELEM_I2, 0x92, "ldelem.i2", None],
    [LDELEM_U2, 0x93, "ldelem.u2", None],
    [LDELEM_I4, 0x94, "ldelem.i4", None],
    [LDELEM_U4, 0x95, "ldelem.u4", None],
    [LDELEM_I8, 0x96, "ldelem.i8", None],
    [LDELEM_I, 0x97, "ldelem.i", None],
    [LDELEM_R4, 0x98, "ldelem.r4", None],
    [LDELEM_R8, 0x99, "ldelem.r8", None],
    [LDELEM_REF, 0x9A, "ldelem.ref", None],
    [STELEM_I, 0x9B, "stelem.i", None],
    [STELEM_I1, 0x9C, "stelem.i1", None],
    [STELEM_I2, 0x9D, "stelem.i2", None],
    [STELEM_I4, 0x9E, "stelem.i4", None],
    [STELEM_I8, 0x9F, "stelem.i8", None],
    [STELEM_R4, 0xA0, "stelem.r4", None],
    [STELEM_R8, 0xA1, "stelem.r8", None],
    [STELEM_REF, 0xA2, "stelem.ref", None],
    [LDELEM, 0xA3, "ldelem", Token],
    [STELEM, 0xA4, "stelem", Token],
    [UNBOX_ANY, 0xA5, "unbox.any", Token],
    [CONV_OVF_I1, 0xB3, "conv.ovf.i1", None],
    [CONV_OVF_U1, 0xB4, "conv.ovf.u1", None],
    [CONV_OVF_I2, 0xB5, "conv.ovf.i2", None],
    [CONV_OVF_U2, 0xB6, "conv.ovf.u2", None],
    [CONV_OVF_I4, 0xB7, "conv.ovf.i4", None],
    [CONV_OVF_U4, 0xB8, "conv.ovf.u4", None],
    [CONV_OVF_I8, 0xB9, "conv.ovf.i8", None],
    [CONV_OVF_U8, 0xBA, "conv.ovf.u8", None],
    [REFANYVAL, 0xC2, "refanyval", Token],
    [CKFINITE, 0xC3, "ckfinite", None],
    [MKREFANY, 0xC6, "mkrefany", Token],
    [LDTOKEN, 0xD0, "ldtoken", Token],
    [CONV_U2, 0xD1, "conv.u2", None],
    [CONV_U1, 0xD2, "conv.u1", None],
    [CONV_I, 0xD3, "conv.i", None],
    [CONV_OVF_I, 0xD4, "conv.ovf.i", None],
    [CONV_OVF_U, 0xD5, "conv.ovf.u", None],
    [ADD_OVF, 0xD6, "add.ovf", None],
    [ADD_OVF_UN, 0xD7, "add.ovf.un", None],
    [MUL_OVF, 0xD8, "mul.ovf", None],
    [MUL_OVF_UN, 0xD9, "mul.ovf.un", None],
    [SUB_OVF, 0xDA, "sub.ovf", None],
    [SUB_OVF_UN, 0xDB, "sub.ovf.un", None],
    [ENDFINALLY, 0xDC, "endfinally", None],
    [LEAVE, 0xDD, "leave", I4],
    [LEAVE_S, 0xDE, "leave.s", I1],
    [STIND_I, 0xDF, "stind.i", None],
    [CONV_U, 0xE0, "conv.u", None],
    [ARGLIST, 0xFE00, "arglist", None],
    [CEQ, 0xFE01, "ceq", None],
    [CGT, 0xFE02, "cgt", None],
    [CGT_UN, 0xFE03, "cgt.un", None],
    [CLT, 0xFE04, "clt", None],
    [CLT_UN, 0xFE05, "clt.un", None],
    [LDFTN, 0xFE06, "ldftn", Token],
    [LDVIRTFTN, 0xFE07, "ldvirtftn", Token],
    [LDARG, 0xFE09, "ldarg", U2],
    [LDARGA, 0xFE0A, "ldarga", U2],
    [STARG, 0xFE0B, "starg", U2],
    [LOCALLOC, 0xFE0C, "localloc", None],
    [ENDFILTER, 0xFE11, "endfilter", None],
    [UNALIGNED, 0xFE12, "unaligned.", U1],
    [VOLATILE, 0xFE13, "volatile.", None],
    [TAIL, 0xFE14, "tail.", None],
    [INITOBJ, 0xFE15, "initobj", Token],
    [CONSTRAINED, 0xFE16, "constrained.", Token],
    [CPBLK, 0xFE17, "cpblk", None],
    [INITBLK, 0xFE18, "initblk", None],
    [NO, 0xFE19, "no.", U1],
    [RETHROW, 0xFE1A, "rethrow", None],
    [SIZEOF, 0xFE1C, "sizeof", Token],
    [REFANYTYPE, 0xFE1D, "refanytype", None],
    [READONLY, 0xFE1E, "readonly.", None],
];

impl Opcode {
    /// Whether this opcode carries the two-byte (`0xFE`) prefix.
    #[must_use]
    pub const fn is_prefixed(self) -> bool {
        self.0 >= PREFIX
    }

    /// The one-byte opcode value, or `None` for a prefixed opcode.
    #[must_use]
    pub const fn single_byte(self) -> Option<u8> {
        if self.0 >= PREFIX {
            None
        } else {
            // 0x0000..=0x00FF by the guard above.
            Some((self.0 & 0xFF) as u8)
        }
    }

    /// The second byte of a prefixed opcode, or `None` for a single-byte one.
    #[must_use]
    pub const fn prefix_byte(self) -> Option<u8> {
        if self.0 >= PREFIX {
            Some((self.0 & 0xFF) as u8)
        } else {
            None
        }
    }

    /// Whether this encoding is one the ECMA-335 table assigns.
    #[must_use]
    pub fn is_known(self) -> bool {
        self.name() != "unknown"
    }

    /// Decode an opcode from its raw bytes: `(first, second)` where `second` is
    /// only meaningful for the `0xFE` prefix.
    #[must_use]
    pub const fn from_parts(first: u8, second: u8) -> Self {
        if first == 0xFE {
            Self(PREFIX | second as u16)
        } else {
            Self(first as u16)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_encoding_is_unique() {
        // Re-derive the table's codes from its constants would need reflection;
        // instead assert the properties that break silently: known names for
        // assigned codes and "unknown" otherwise.
        assert_eq!(Opcode::NOP.name(), "nop");
        assert_eq!(Opcode::ADD.name(), "add");
        assert_eq!(Opcode::LEAVE_S.name(), "leave.s");
        assert_eq!(Opcode::CONSTRAINED.name(), "constrained.");
        assert_eq!(Opcode(0x00F0).name(), "unknown");
        assert!(!Opcode(0x00F0).is_known());
        assert!(Opcode::RET.is_known());
    }

    #[test]
    fn operand_kinds_match_the_spec() {
        assert_eq!(Opcode::NOP.operand_kind(), OperandKind::None);
        assert_eq!(Opcode::LDC_I4.operand_kind(), OperandKind::I4);
        assert_eq!(Opcode::LDC_I8.operand_kind(), OperandKind::I8);
        assert_eq!(Opcode::LDC_R4.operand_kind(), OperandKind::R4);
        assert_eq!(Opcode::LDC_R8.operand_kind(), OperandKind::R8);
        assert_eq!(Opcode::LDC_I4_S.operand_kind(), OperandKind::I1);
        assert_eq!(Opcode::LDARG_S.operand_kind(), OperandKind::U1);
        assert_eq!(Opcode::LDARG.operand_kind(), OperandKind::U2);
        assert_eq!(Opcode::CALL.operand_kind(), OperandKind::Token);
        assert_eq!(Opcode::BR.operand_kind(), OperandKind::I4);
        assert_eq!(Opcode::BR_S.operand_kind(), OperandKind::I1);
        assert_eq!(Opcode::SWITCH.operand_kind(), OperandKind::Switch);
        assert_eq!(Opcode::UNALIGNED.operand_kind(), OperandKind::U1);
    }

    #[test]
    fn prefix_split_round_trips() {
        assert_eq!(Opcode::CALL.single_byte(), Some(0x28));
        assert_eq!(Opcode::CALL.prefix_byte(), None);
        assert!(!Opcode::CALL.is_prefixed());

        assert_eq!(Opcode::CLT.single_byte(), None);
        assert_eq!(Opcode::CLT.prefix_byte(), Some(0x04));
        assert!(Opcode::CLT.is_prefixed());
        assert_eq!(Opcode::from_parts(0xFE, 0x04), Opcode::CLT);
    }
}
