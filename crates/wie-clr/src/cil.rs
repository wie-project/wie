//! The CIL bytecode decoder: method body headers, instructions, and the
//! exception-handling table (ECMA-335 II.25.4).
//!
//! Decoding is exhaustive and bounds-checked: every operand width comes from the
//! opcode table in [`crate::opcodes`], so a truncated body fails at the operand
//! that runs past the end rather than drifting out of sync with the dispatcher.
//! The result is a flat instruction list with absolute CIL offsets, which is
//! what both branch resolution and exception-clause lookup need.

use crate::error::{ClrError, ClrResult};
use crate::opcodes::{Opcode, OperandKind};

/// `CorILMethod_TinyFormat`: the two low bits of a tiny header's first byte.
const TINY_FORMAT: u8 = 0x02;
/// `CorILMethod_FatFormat`: the two low bits of a fat header's first word.
const FAT_FORMAT: u16 = 0x03;
/// `CorILMethod_MoreSects`: another section follows the code.
const FAT_MORE_SECTS: u16 = 0x0008;
/// `CorILMethod_InitLocals`: locals are zero-initialized.
const FAT_INIT_LOCALS: u16 = 0x0010;
/// Smallest legal fat header size, and what its `Size` field must encode.
const FAT_HEADER_MIN_SIZE: usize = 12;
/// `CorILMethod_Sect_EHTable`.
const SECT_KIND_EH_TABLE: u8 = 0x01;
/// `CorILMethod_Sect_FatFormat`.
const SECT_FAT_FORMAT: u8 = 0x40;
/// Size of one small exception clause.
const SMALL_CLAUSE_SIZE: usize = 12;
/// Size of one fat exception clause.
const FAT_CLAUSE_SIZE: usize = 24;

/// One decoded CIL instruction.
#[derive(Debug, Clone, PartialEq)]
pub struct Instruction {
    /// Offset of the instruction from the start of the method's code.
    pub offset: u32,
    /// The opcode.
    pub opcode: Opcode,
    /// The decoded inline operand.
    pub operand: Operand,
}

impl Instruction {
    /// Whether this instruction ends a basic block.
    #[must_use]
    pub fn is_branch(&self) -> bool {
        matches!(self.operand, Operand::I1(_) | Operand::I4(_)) && self.target_opcode()
    }

    fn target_opcode(&self) -> bool {
        matches!(
            self.opcode,
            Opcode::BR_S
                | Opcode::BRFALSE_S
                | Opcode::BRTRUE_S
                | Opcode::BEQ_S
                | Opcode::BGE_S
                | Opcode::BGT_S
                | Opcode::BLE_S
                | Opcode::BLT_S
                | Opcode::BNE_UN_S
                | Opcode::BGE_UN_S
                | Opcode::BGT_UN_S
                | Opcode::BLE_UN_S
                | Opcode::BLT_UN_S
                | Opcode::BR
                | Opcode::BRFALSE
                | Opcode::BRTRUE
                | Opcode::BEQ
                | Opcode::BGE
                | Opcode::BGT
                | Opcode::BLE
                | Opcode::BLT
                | Opcode::BNE_UN
                | Opcode::BGE_UN
                | Opcode::BGT_UN
                | Opcode::BLE_UN
                | Opcode::BLT_UN
                | Opcode::LEAVE
                | Opcode::LEAVE_S
        )
    }

    /// The absolute target offset of a branch or `leave`, if this is one.
    #[must_use]
    pub fn branch_target(&self) -> Option<i64> {
        match self.operand {
            Operand::I1(delta) => {
                let base = i64::from(self.offset) + 2;
                Some(base + i64::from(delta))
            }
            Operand::I4(delta) => {
                let base = i64::from(self.offset) + 5;
                Some(base + i64::from(delta))
            }
            _ => None,
        }
    }
}

/// A decoded inline operand.
#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    /// No operand.
    None,
    /// One signed byte.
    I1(i8),
    /// One unsigned byte.
    U1(u8),
    /// Two unsigned bytes.
    U2(u16),
    /// Four signed bytes.
    I4(i32),
    /// Eight signed bytes.
    I8(i64),
    /// A single-precision float.
    R4(f32),
    /// A double-precision float.
    R8(f64),
    /// A metadata token.
    Token(u32),
    /// A `switch` jump table: one signed displacement per case.
    Switch(Vec<i32>),
}

/// How an exception clause handles its protected region (II.25.4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceptionKind {
    /// `COR_ILEXCEPTION_CLAUSE_EXCEPTION`: typed catch, with the class token.
    Catch(u32),
    /// `COR_ILEXCEPTION_CLAUSE_FILTER`: a filter handler starting at an offset.
    Filter {
        /// Offset of the filter code.
        filter_offset: u32,
    },
    /// `COR_ILEXCEPTION_CLAUSE_FINALLY`.
    Finally,
    /// `COR_ILEXCEPTION_CLAUSE_FAULT`.
    Fault,
}

/// One exception-handling clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExceptionClause {
    /// Start of the protected region.
    pub try_offset: u32,
    /// Length of the protected region.
    pub try_length: u32,
    /// Start of the handler.
    pub handler_offset: u32,
    /// Length of the handler.
    pub handler_length: u32,
    /// What kind of handler this is.
    pub kind: ExceptionKind,
}

impl ExceptionClause {
    /// Whether `offset` lies inside the protected region.
    #[must_use]
    pub fn covers(&self, offset: u32) -> bool {
        offset >= self.try_offset && offset < self.try_offset.saturating_add(self.try_length)
    }

    /// Whether this is a typed catch clause.
    #[must_use]
    pub const fn is_catch(&self) -> bool {
        matches!(self.kind, ExceptionKind::Catch(_))
    }

    /// Whether this clause must run during unwinding (`finally` or `fault`).
    #[must_use]
    pub const fn runs_on_unwind(&self) -> bool {
        matches!(self.kind, ExceptionKind::Finally | ExceptionKind::Fault)
    }
}

/// A decoded CIL method body.
#[derive(Debug, Clone, PartialEq)]
pub struct MethodBody {
    /// Maximum evaluation stack depth the method needs.
    pub max_stack: u16,
    /// Whether locals must be zero-initialized before execution.
    pub init_locals: bool,
    /// `StandAloneSig` token of the local variable signature, when present.
    pub local_var_sig_token: Option<u32>,
    /// The raw code bytes.
    pub code: Vec<u8>,
    /// The decoded instruction stream.
    pub instructions: Vec<Instruction>,
    /// The exception-handling clauses, in declaration order.
    pub clauses: Vec<ExceptionClause>,
}

impl MethodBody {
    /// Decode a method body starting at the beginning of `bytes`.
    ///
    /// `bytes` may extend past the body (it is often the whole image); only the
    /// body's own ranges are read.
    pub fn parse(bytes: &[u8]) -> ClrResult<Self> {
        let header = *bytes
            .first()
            .ok_or_else(|| ClrError::cil("method body header is missing"))?;

        let (flags, code_offset, code_size, local_var_sig_token, max_stack) =
            if header & 0x03 == TINY_FORMAT {
                // Tiny header: one byte carrying the size in the top six bits.
                let size = u32::from(header >> 2);
                (0_u16, 1_usize, size, None, 8_u16)
            } else if header & 0x03 == FAT_FORMAT as u8 {
                // Fat header: two-byte flags+size word, then max stack, code
                // size, and the local variable signature token.
                let raw = read_u16(bytes, 0)?;
                if raw & FAT_FORMAT != FAT_FORMAT {
                    return Err(ClrError::cil(format!(
                        "method body header {raw:#06x} is neither tiny nor fat"
                    )));
                }
                let flags = raw & 0x0FFF;
                let size_in_dwords = usize::from(raw >> 12);
                let header_size = size_in_dwords
                    .checked_mul(4)
                    .filter(|size| *size >= FAT_HEADER_MIN_SIZE)
                    .ok_or_else(|| {
                        ClrError::cil(format!(
                            "fat header size {size_in_dwords} dwords is invalid"
                        ))
                    })?;
                let max_stack = read_u16(bytes, 2)?;
                let code_size = read_u32(bytes, 4)?;
                let local_token = read_u32(bytes, 8)?;
                (
                    flags,
                    header_size,
                    code_size,
                    (local_token != 0).then_some(local_token),
                    max_stack,
                )
            } else {
                return Err(ClrError::cil(format!(
                    "method body header {header:#04x} is neither tiny nor fat"
                )));
            };

        let code_size_usize = usize::try_from(code_size)
            .map_err(|_| ClrError::cil("code size does not fit usize"))?;
        let code_end = code_offset
            .checked_add(code_size_usize)
            .ok_or_else(|| ClrError::cil("code range overflow"))?;
        let code = bytes
            .get(code_offset..code_end)
            .ok_or_else(|| ClrError::cil("method body code runs past the image"))?
            .to_vec();

        let instructions = decode(&code)?;

        let mut clauses = Vec::new();
        if flags & FAT_MORE_SECTS != 0 {
            read_exception_sections(bytes, code_end, &mut clauses)?;
        }

        Ok(Self {
            max_stack,
            init_locals: flags & FAT_INIT_LOCALS != 0,
            local_var_sig_token,
            code,
            instructions,
            clauses,
        })
    }

    /// The instruction index for a CIL offset, if an instruction starts there.
    #[must_use]
    pub fn instruction_index(&self, offset: u32) -> Option<usize> {
        let index = self
            .instructions
            .partition_point(|instruction| instruction.offset < offset);
        self.instructions
            .get(index)
            .filter(|instruction| instruction.offset == offset)
            .map(|_| index)
    }
}

/// Decode an instruction stream (II.25.4.1).
pub fn decode(code: &[u8]) -> ClrResult<Vec<Instruction>> {
    let mut instructions = Vec::new();
    let mut pos = 0_usize;

    while pos < code.len() {
        let offset =
            u32::try_from(pos).map_err(|_| ClrError::cil("instruction offset does not fit u32"))?;
        let first = *code
            .get(pos)
            .ok_or_else(|| ClrError::cil("instruction byte went missing"))?;
        let (opcode, mut cursor) = if first == 0xFE {
            let second = *code
                .get(pos + 1)
                .ok_or_else(|| ClrError::cil("0xFE prefix is missing its opcode byte"))?;
            (Opcode::from_parts(0xFE, second), pos + 2)
        } else {
            (Opcode(first.into()), pos + 1)
        };

        if !opcode.is_known() {
            return Err(ClrError::cil(format!(
                "unknown opcode {:#06x} at offset {offset}",
                opcode.0
            )));
        }

        let operand = read_operand(code, &mut cursor, opcode, offset)?;
        instructions.push(Instruction {
            offset,
            opcode,
            operand,
        });
        pos = cursor;
    }

    Ok(instructions)
}

/// Read one instruction's inline operand, advancing `cursor` past it.
fn read_operand(
    code: &[u8],
    cursor: &mut usize,
    opcode: Opcode,
    offset: u32,
) -> ClrResult<Operand> {
    match opcode.operand_kind() {
        OperandKind::None => Ok(Operand::None),
        OperandKind::I1 => {
            let value = i8::from_ne_bytes([take(code, cursor, 1, offset)?[0]]);
            Ok(Operand::I1(value))
        }
        OperandKind::U1 => Ok(Operand::U1(take(code, cursor, 1, offset)?[0])),
        OperandKind::U2 => {
            let bytes = take(code, cursor, 2, offset)?;
            Ok(Operand::U2(u16::from_le_bytes([bytes[0], bytes[1]])))
        }
        OperandKind::I4 => {
            let bytes = take(code, cursor, 4, offset)?;
            Ok(Operand::I4(i32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])))
        }
        OperandKind::I8 => {
            let bytes = take(code, cursor, 8, offset)?;
            let mut raw = [0_u8; 8];
            raw.copy_from_slice(bytes);
            Ok(Operand::I8(i64::from_le_bytes(raw)))
        }
        OperandKind::R4 => {
            let bytes = take(code, cursor, 4, offset)?;
            Ok(Operand::R4(f32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])))
        }
        OperandKind::R8 => {
            let bytes = take(code, cursor, 8, offset)?;
            let mut raw = [0_u8; 8];
            raw.copy_from_slice(bytes);
            Ok(Operand::R8(f64::from_le_bytes(raw)))
        }
        OperandKind::Token => {
            let bytes = take(code, cursor, 4, offset)?;
            Ok(Operand::Token(u32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])))
        }
        OperandKind::Switch => {
            let bytes = take(code, cursor, 4, offset)?;
            let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let count = usize::try_from(count)
                .map_err(|_| ClrError::cil("switch case count does not fit usize"))?;
            let mut targets = Vec::with_capacity(count);
            for _ in 0..count {
                let bytes = take(code, cursor, 4, offset)?;
                targets.push(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            }
            Ok(Operand::Switch(targets))
        }
    }
}

/// Borrow `len` bytes at `cursor`, advancing it, with a CIL-shaped error.
fn take<'a>(code: &'a [u8], cursor: &mut usize, len: usize, offset: u32) -> ClrResult<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| ClrError::cil("operand range overflow"))?;
    let bytes = code.get(*cursor..end).ok_or_else(|| {
        ClrError::cil(format!(
            "operand at offset {offset} needs {len} bytes but the code ends"
        ))
    })?;
    *cursor = end;
    Ok(bytes)
}

/// Walk the exception-handling sections that follow a fat method body.
fn read_exception_sections(
    bytes: &[u8],
    code_end: usize,
    clauses: &mut Vec<ExceptionClause>,
) -> ClrResult<()> {
    // Sections are 4-byte aligned from the start of the method body, which is
    // itself 4-byte aligned, so aligning the absolute offset is equivalent.
    let mut pos = code_end.next_multiple_of(4);

    loop {
        let kind_byte = *bytes
            .get(pos)
            .ok_or_else(|| ClrError::cil("exception section header is missing"))?;
        let fat = kind_byte & SECT_FAT_FORMAT != 0;
        let kind = kind_byte & 0x3F;
        let data_size = if fat {
            let size_bytes = bytes
                .get(pos + 1..pos + 4)
                .ok_or_else(|| ClrError::cil("fat exception section size is truncated"))?;
            usize::from(size_bytes[0])
                | (usize::from(size_bytes[1]) << 8)
                | (usize::from(size_bytes[2]) << 16)
        } else {
            usize::from(
                *bytes
                    .get(pos + 1)
                    .ok_or_else(|| ClrError::cil("small exception section size is missing"))?,
            )
        };
        // Both the small and fat section headers are 4 bytes: a kind byte plus
        // a 1-byte (small) or 3-byte (fat) data size.
        let header_size = 4;
        let body_end = pos
            .checked_add(data_size)
            .ok_or_else(|| ClrError::cil("exception section range overflow"))?;

        if kind == SECT_KIND_EH_TABLE {
            let clause_size = if fat {
                FAT_CLAUSE_SIZE
            } else {
                SMALL_CLAUSE_SIZE
            };
            let body_start = pos + header_size;
            let mut clause_start = body_start;
            while clause_start + clause_size <= body_end {
                let clause = read_clause(bytes, clause_start, fat)?;
                clauses.push(clause);
                clause_start += clause_size;
            }
        }

        if kind_byte & 0x80 == 0 {
            return Ok(());
        }
        pos = body_end.next_multiple_of(4);
    }
}

/// Decode one exception clause.
fn read_clause(bytes: &[u8], start: usize, fat: bool) -> ClrResult<ExceptionClause> {
    let flags = u32::from(read_u16(bytes, start)?);
    let (try_offset, try_length, handler_offset, handler_length, extra) = if fat {
        (
            read_u32(bytes, start + 4)?,
            read_u32(bytes, start + 8)?,
            read_u32(bytes, start + 12)?,
            read_u32(bytes, start + 16)?,
            read_u32(bytes, start + 20)?,
        )
    } else {
        (
            u32::from(read_u16(bytes, start + 2)?),
            u32::from(read_u8(bytes, start + 4)?),
            u32::from(read_u16(bytes, start + 5)?),
            u32::from(read_u8(bytes, start + 7)?),
            read_u32(bytes, start + 8)?,
        )
    };

    // The low three bits are the clause kind; 0x1000/0x2000 are debug flags.
    let kind = match flags & 0x7 {
        0x0000 => ExceptionKind::Catch(extra),
        0x0001 => ExceptionKind::Filter {
            filter_offset: extra,
        },
        0x0002 => ExceptionKind::Finally,
        0x0004 => ExceptionKind::Fault,
        other => {
            return Err(ClrError::cil(format!(
                "unknown exception clause kind {other:#x}"
            )));
        }
    };

    Ok(ExceptionClause {
        try_offset,
        try_length,
        handler_offset,
        handler_length,
        kind,
    })
}

fn read_u8(bytes: &[u8], offset: usize) -> ClrResult<u8> {
    bytes
        .get(offset)
        .copied()
        .ok_or_else(|| ClrError::cil(format!("read at {offset} is past the end")))
}

fn read_u16(bytes: &[u8], offset: usize) -> ClrResult<u16> {
    let low = read_u8(bytes, offset)?;
    let high = read_u8(bytes, offset + 1)?;
    Ok(u16::from_le_bytes([low, high]))
}

fn read_u32(bytes: &[u8], offset: usize) -> ClrResult<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| ClrError::cil("u32 read overflow"))?;
    let raw = bytes
        .get(offset..end)
        .ok_or_else(|| ClrError::cil(format!("read at {offset} is past the end")))?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::testing::{Clause, Code, fat_body, tiny_body};

    #[test]
    fn parses_a_tiny_header() {
        let body = tiny_body(&[0x17, 0x2A]); // ldc.i4.1; ret
        let parsed = MethodBody::parse(&body).expect("tiny body parses");

        assert_eq!(parsed.instructions.len(), 2);
        assert_eq!(parsed.instructions[0].opcode, Opcode::LDC_I4_1);
        assert_eq!(parsed.instructions[0].offset, 0);
        assert_eq!(parsed.instructions[1].opcode, Opcode::RET);
        assert_eq!(parsed.instructions[1].offset, 1);
        assert_eq!(parsed.max_stack, 8);
        assert!(!parsed.init_locals);
        assert_eq!(parsed.local_var_sig_token, None);
        assert!(parsed.clauses.is_empty());
    }

    #[test]
    fn decodes_every_operand_width() {
        let mut code = Vec::new();
        code.push(0x20); // ldc.i4
        code.extend_from_slice(&(-7_i32).to_le_bytes());
        code.push(0x21); // ldc.i8
        code.extend_from_slice(&(1_i64 << 40).to_le_bytes());
        code.push(0x22); // ldc.r4
        code.extend_from_slice(&1.5_f32.to_le_bytes());
        code.push(0x23); // ldc.r8
        code.extend_from_slice(&2.25_f64.to_le_bytes());
        code.push(0x28); // call
        code.extend_from_slice(&0x0600_0002_u32.to_le_bytes());
        code.extend_from_slice(&[0xFE, 0x09]); // ldarg (2-byte index)
        code.extend_from_slice(&3_u16.to_le_bytes());
        code.push(0x1F); // ldc.i4.s
        code.push(0xFF);

        let instructions = decode(&code).expect("decode");
        assert_eq!(instructions[0].operand, Operand::I4(-7));
        assert_eq!(instructions[1].operand, Operand::I8(1 << 40));
        assert_eq!(instructions[2].operand, Operand::R4(1.5));
        assert_eq!(instructions[3].operand, Operand::R8(2.25));
        assert_eq!(instructions[4].operand, Operand::Token(0x0600_0002));
        assert_eq!(instructions[5].opcode, Opcode::LDARG);
        assert_eq!(instructions[5].operand, Operand::U2(3));
        assert_eq!(instructions[6].operand, Operand::I1(-1));
    }

    #[test]
    fn decodes_switch_tables() {
        // A `switch` carries its own 4-byte case count, then one displacement
        // per case.
        let mut code = Code::new();
        code.op(Opcode::SWITCH);
        code.bytes.extend_from_slice(&2_u32.to_le_bytes());
        code.bytes.extend_from_slice(&10_i32.to_le_bytes());
        code.bytes.extend_from_slice(&(-20_i32).to_le_bytes());

        let instructions = decode(&code.finish()).expect("decode");
        assert_eq!(instructions.len(), 1);
        assert_eq!(instructions[0].operand, Operand::Switch(vec![10, -20]));
    }

    #[test]
    fn computes_absolute_branch_targets() {
        let mut code = Code::new();
        code.br_s(Opcode::BR_S, 5); // offset 0, 2 bytes: target = 0 + 2 + 5
        code.op(Opcode::BR).i4(-3); // offset 2, 5 bytes: target = 2 + 5 - 3

        let instructions = decode(&code.finish()).expect("decode");
        assert_eq!(instructions[0].branch_target(), Some(7));
        assert_eq!(instructions[1].branch_target(), Some(4));
        assert!(instructions[0].is_branch());
        assert!(instructions[1].is_branch());
        assert_eq!(decode(&[0x17]).expect("decode")[0].branch_target(), None);
    }

    #[test]
    fn parses_a_fat_header_with_locals_and_clauses() {
        let mut code = Code::new();
        code.ldc_i4(1);
        code.op(Opcode::STLOC_0);
        code.op(Opcode::LEAVE_S).i1(0);
        let clauses = [
            Clause {
                flags: 0,
                try_offset: 0,
                try_length: 4,
                handler_offset: 4,
                handler_length: 6,
                extra: 0x0200_0001,
            },
            Clause {
                flags: 2,
                try_offset: 0,
                try_length: 4,
                handler_offset: 10,
                handler_length: 2,
                extra: 0,
            },
        ];
        let body = fat_body(&code.finish(), 4, 0x1100_0001, &clauses);
        let parsed = MethodBody::parse(&body).expect("fat body parses");

        assert!(parsed.init_locals);
        assert_eq!(parsed.max_stack, 4);
        assert_eq!(parsed.local_var_sig_token, Some(0x1100_0001));
        assert_eq!(parsed.clauses.len(), 2);
        assert_eq!(parsed.clauses[0].kind, ExceptionKind::Catch(0x0200_0001));
        assert!(parsed.clauses[0].is_catch());
        assert_eq!(parsed.clauses[1].kind, ExceptionKind::Finally);
        assert!(parsed.clauses[1].runs_on_unwind());
        assert!(parsed.clauses[0].covers(0));
        assert!(parsed.clauses[0].covers(3));
        assert!(!parsed.clauses[0].covers(4));
    }

    #[test]
    fn instruction_index_finds_boundaries() {
        let body = tiny_body(&[0x16, 0x26, 0x2A]); // ldc.i4.0; pop; ret
        let parsed = MethodBody::parse(&body).expect("parse");

        assert_eq!(parsed.instruction_index(0), Some(0));
        assert_eq!(parsed.instruction_index(1), Some(1));
        assert_eq!(parsed.instruction_index(2), Some(2));
        assert_eq!(
            parsed.instruction_index(3),
            None,
            "past the last instruction"
        );
    }

    #[test]
    fn rejects_malformed_bodies() {
        assert!(MethodBody::parse(&[]).is_err(), "no header");
        // A tiny body that claims more code than it carries.
        assert!(MethodBody::parse(&[0x0E, 0x2A]).is_err());
        // 0x24 is not an assigned opcode.
        assert!(decode(&[0x24]).is_err());
        // A `call` whose token is truncated.
        assert!(decode(&[0x28, 0x01, 0x02]).is_err());
        // A lone 0xFE prefix.
        assert!(decode(&[0xFE]).is_err());
        // A fat header whose size field is zero dwords.
        let mut fat = vec![0x03, 0x00, 0x08, 0x00];
        fat.extend_from_slice(&1_u32.to_le_bytes());
        fat.extend_from_slice(&0_u32.to_le_bytes());
        fat.push(0x2A);
        assert!(
            MethodBody::parse(&fat).is_err(),
            "fat header size must be >= 3 dwords"
        );
    }
}
