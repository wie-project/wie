//! The interpreter loop: fetch, advance, dispatch, and unwind.
//!
//! Kept apart from [`crate::vm`] so the frame and module bookkeeping there stays
//! readable without a several-hundred-arm `match` in the middle of it.
//!
//! # Prefixes
//!
//! `constrained.`, `tail.`, `volatile.`, `readonly.`, `unaligned.` and `no.` are
//! separate instructions in the stream that modify the next one. Each is recorded
//! on the frame and consumed by the instruction it applies to; every other
//! instruction clears the record, so a stray prefix cannot leak into a later
//! call.

use crate::cil::Operand;
use crate::error::{ClrError, ClrResult};
use crate::opcodes::Opcode;
use crate::types::{ClrType, ClrValue};
use crate::vm::{
    Arith, ClrVm, Compare, Control, HostBridge, control_to_error, i1, i4, i8, r4, r8, u1, u2,
};

/// Whether an opcode is a prefix that modifies the instruction after it.
const fn is_prefix(opcode: Opcode) -> bool {
    matches!(
        opcode.0,
        x if x == Opcode::CONSTRAINED.0
            || x == Opcode::TAIL.0
            || x == Opcode::VOLATILE.0
            || x == Opcode::READONLY.0
            || x == Opcode::UNALIGNED.0
            || x == Opcode::NO.0
    )
}

impl<H: HostBridge> ClrVm<H> {
    // ── the interpreter loop ─────────────────────────────────────────────────

    /// Run until the call stack empties, returning the entry method's result.
    pub(crate) fn run(&mut self) -> ClrResult<ClrValue> {
        self.run_from(0)
    }

    /// Run until the stack shrinks to `base` frames.
    ///
    /// A type's `.cctor` is the reason this exists: it must complete while the
    /// instruction that triggered it is still mid-flight, so it runs as a
    /// bounded nested execution instead of the host recursing.
    ///
    /// `base` is also the frame the nested run's exception search stops at: an
    /// exception that cannot be handled inside the run must not pop the frames
    /// of the execution that started it, or the caller resumes in a stack it no
    /// longer owns. See [`crate::exceptions`].
    pub(crate) fn run_from(&mut self, base: usize) -> ClrResult<ClrValue> {
        let outer_floor = std::mem::replace(&mut self.unwind_floor, base);
        let outcome = self.run_loop(base);
        self.unwind_floor = outer_floor;
        outcome
    }

    /// The instruction loop itself, with the unwind floor already set.
    fn run_loop(&mut self, base: usize) -> ClrResult<ClrValue> {
        loop {
            if self.frames.len() <= base {
                return Ok(self.return_value.take().unwrap_or(ClrValue::Null));
            }
            let (opcode, operand, offset) = {
                let frame = self.frame()?;
                let instruction = frame.body.instructions.get(frame.ip).ok_or_else(|| {
                    ClrError::cil(format!(
                        "instruction pointer {} runs past the method body",
                        frame.ip
                    ))
                })?;
                (
                    instruction.opcode,
                    instruction.operand.clone(),
                    instruction.offset,
                )
            };
            // Advance before dispatch: branching instructions overwrite `ip`.
            {
                let frame = self.frame_mut().map_err(control_to_error)?;
                frame.ip += 1;
                frame.last_offset = offset;
            }
            match self.step(opcode, &operand) {
                Ok(()) => {
                    if !is_prefix(opcode)
                        && let Some(frame) = self.frames.last_mut()
                    {
                        frame.constrained = None;
                        frame.tail = false;
                    }
                }
                Err(Control::Guest(exception)) => self.dispatch_exception(exception)?,
                Err(Control::Error(error)) => return Err(error),
            }
        }
    }

    /// Execute one instruction.
    fn step(&mut self, opcode: Opcode, operand: &Operand) -> Result<(), Control> {
        match opcode {
            Opcode::NOP | Opcode::BREAK => Ok(()),

            // ── prefixes ─────────────────────────────────────────────────────
            Opcode::CONSTRAINED => {
                let token = crate::vm::token(operand)?;
                self.frame_mut()?.constrained = Some(token);
                Ok(())
            }
            Opcode::TAIL => {
                self.frame_mut()?.tail = true;
                Ok(())
            }
            Opcode::VOLATILE | Opcode::READONLY | Opcode::UNALIGNED | Opcode::NO => Ok(()),

            // ── arguments and locals ─────────────────────────────────────────
            Opcode::LDARG_0 => self.load_arg(0),
            Opcode::LDARG_1 => self.load_arg(1),
            Opcode::LDARG_2 => self.load_arg(2),
            Opcode::LDARG_3 => self.load_arg(3),
            Opcode::LDARG_S => self.load_arg(u32::from(u1(operand)?)),
            Opcode::LDARG => self.load_arg(u32::from(u2(operand)?)),
            Opcode::LDARGA_S => self.load_arg_address(u32::from(u1(operand)?)),
            Opcode::LDARGA => self.load_arg_address(u32::from(u2(operand)?)),
            Opcode::STARG_S => self.store_arg(u32::from(u1(operand)?)),
            Opcode::STARG => self.store_arg(u32::from(u2(operand)?)),
            Opcode::LDLOC_0 => self.load_local(0),
            Opcode::LDLOC_1 => self.load_local(1),
            Opcode::LDLOC_2 => self.load_local(2),
            Opcode::LDLOC_3 => self.load_local(3),
            Opcode::LDLOC_S => self.load_local(u32::from(u1(operand)?)),
            Opcode::LDLOCA_S => self.load_local_address(u32::from(u1(operand)?)),
            Opcode::STLOC_0 => self.store_local(0),
            Opcode::STLOC_1 => self.store_local(1),
            Opcode::STLOC_2 => self.store_local(2),
            Opcode::STLOC_3 => self.store_local(3),
            Opcode::STLOC_S => self.store_local(u32::from(u1(operand)?)),

            // ── constants ────────────────────────────────────────────────────
            Opcode::LDNULL => self.push_value(ClrValue::Null),
            Opcode::LDC_I4_M1 => self.push_value(ClrValue::I4(-1)),
            Opcode::LDC_I4_0 => self.push_value(ClrValue::I4(0)),
            Opcode::LDC_I4_1 => self.push_value(ClrValue::I4(1)),
            Opcode::LDC_I4_2 => self.push_value(ClrValue::I4(2)),
            Opcode::LDC_I4_3 => self.push_value(ClrValue::I4(3)),
            Opcode::LDC_I4_4 => self.push_value(ClrValue::I4(4)),
            Opcode::LDC_I4_5 => self.push_value(ClrValue::I4(5)),
            Opcode::LDC_I4_6 => self.push_value(ClrValue::I4(6)),
            Opcode::LDC_I4_7 => self.push_value(ClrValue::I4(7)),
            Opcode::LDC_I4_8 => self.push_value(ClrValue::I4(8)),
            Opcode::LDC_I4_S => self.push_value(ClrValue::I4(i32::from(i1(operand)?))),
            Opcode::LDC_I4 => self.push_value(ClrValue::I4(i4(operand)?)),
            Opcode::LDC_I8 => self.push_value(ClrValue::I8(i8(operand)?)),
            Opcode::LDC_R4 => self.push_value(ClrValue::R4(r4(operand)?)),
            Opcode::LDC_R8 => self.push_value(ClrValue::R8(r8(operand)?)),
            Opcode::DUP => self.duplicate(),
            Opcode::POP => self.discard(),

            // ── arithmetic ───────────────────────────────────────────────────
            Opcode::ADD => self.arith(Arith::Add),
            Opcode::ADD_OVF => self.arith(Arith::AddOvf),
            Opcode::ADD_OVF_UN => self.arith(Arith::AddOvfUn),
            Opcode::SUB => self.arith(Arith::Sub),
            Opcode::SUB_OVF => self.arith(Arith::SubOvf),
            Opcode::SUB_OVF_UN => self.arith(Arith::SubOvfUn),
            Opcode::MUL => self.arith(Arith::Mul),
            Opcode::MUL_OVF => self.arith(Arith::MulOvf),
            Opcode::MUL_OVF_UN => self.arith(Arith::MulOvfUn),
            Opcode::DIV => self.arith(Arith::Div),
            Opcode::DIV_UN => self.arith(Arith::DivUn),
            Opcode::REM => self.arith(Arith::Rem),
            Opcode::REM_UN => self.arith(Arith::RemUn),
            Opcode::AND => self.arith(Arith::And),
            Opcode::OR => self.arith(Arith::Or),
            Opcode::XOR => self.arith(Arith::Xor),
            Opcode::SHL => self.arith(Arith::Shl),
            Opcode::SHR => self.arith(Arith::Shr),
            Opcode::SHR_UN => self.arith(Arith::ShrUn),
            Opcode::NEG => self.negate(),
            Opcode::NOT => self.bitwise_not(),
            Opcode::CEQ => self.compare(Compare::Eq),
            Opcode::CGT => self.compare(Compare::Gt),
            Opcode::CGT_UN => self.compare(Compare::GtUn),
            Opcode::CLT => self.compare(Compare::Lt),
            Opcode::CLT_UN => self.compare(Compare::LtUn),

            // ── conversions ──────────────────────────────────────────────────
            Opcode::CONV_I1 => self.convert(ClrType::I1),
            Opcode::CONV_I2 => self.convert(ClrType::I2),
            Opcode::CONV_I4 => self.convert(ClrType::I4),
            Opcode::CONV_I8 => self.convert(ClrType::I8),
            Opcode::CONV_U1 => self.convert(ClrType::U1),
            Opcode::CONV_U2 => self.convert(ClrType::U2),
            Opcode::CONV_U4 => self.convert(ClrType::U4),
            Opcode::CONV_U8 => self.convert(ClrType::U8),
            Opcode::CONV_I => self.convert(ClrType::NativeInt),
            Opcode::CONV_U => self.convert(ClrType::NativeUInt),
            Opcode::CONV_R4 => self.convert(ClrType::R4),
            Opcode::CONV_R8 | Opcode::CONV_R_UN => self.convert(ClrType::R8),
            Opcode::CONV_OVF_I1 => self.convert_ovf(ClrType::I1, false),
            Opcode::CONV_OVF_I1_UN => self.convert_ovf(ClrType::I1, true),
            Opcode::CONV_OVF_U1 => self.convert_ovf(ClrType::U1, false),
            Opcode::CONV_OVF_U1_UN => self.convert_ovf(ClrType::U1, true),
            Opcode::CONV_OVF_I2 => self.convert_ovf(ClrType::I2, false),
            Opcode::CONV_OVF_I2_UN => self.convert_ovf(ClrType::I2, true),
            Opcode::CONV_OVF_U2 => self.convert_ovf(ClrType::U2, false),
            Opcode::CONV_OVF_U2_UN => self.convert_ovf(ClrType::U2, true),
            Opcode::CONV_OVF_I4 => self.convert_ovf(ClrType::I4, false),
            Opcode::CONV_OVF_I4_UN => self.convert_ovf(ClrType::I4, true),
            Opcode::CONV_OVF_U4 => self.convert_ovf(ClrType::U4, false),
            Opcode::CONV_OVF_U4_UN => self.convert_ovf(ClrType::U4, true),
            Opcode::CONV_OVF_I8 => self.convert_ovf(ClrType::I8, false),
            Opcode::CONV_OVF_I8_UN => self.convert_ovf(ClrType::I8, true),
            Opcode::CONV_OVF_U8 => self.convert_ovf(ClrType::U8, false),
            Opcode::CONV_OVF_U8_UN => self.convert_ovf(ClrType::U8, true),
            Opcode::CONV_OVF_I => self.convert_ovf(ClrType::NativeInt, false),
            Opcode::CONV_OVF_I_UN => self.convert_ovf(ClrType::NativeInt, true),
            Opcode::CONV_OVF_U => self.convert_ovf(ClrType::NativeUInt, false),
            Opcode::CONV_OVF_U_UN => self.convert_ovf(ClrType::NativeUInt, true),
            Opcode::CKFINITE => self.check_finite(),

            // ── branches ─────────────────────────────────────────────────────
            Opcode::BR_S | Opcode::BR => self.jump(operand),
            Opcode::BRTRUE_S | Opcode::BRTRUE => self.branch_truthy(operand),
            Opcode::BRFALSE_S | Opcode::BRFALSE => self.branch_falsy(operand),
            Opcode::BEQ_S | Opcode::BEQ => self.branch_compare(operand, Compare::Eq),
            Opcode::BGE_S | Opcode::BGE => self.branch_compare(operand, Compare::GtEq),
            Opcode::BGT_S | Opcode::BGT => self.branch_compare(operand, Compare::Gt),
            Opcode::BLE_S | Opcode::BLE => self.branch_compare(operand, Compare::LtEq),
            Opcode::BLT_S | Opcode::BLT => self.branch_compare(operand, Compare::Lt),
            Opcode::BNE_UN_S | Opcode::BNE_UN => self.branch_compare(operand, Compare::NeUn),
            Opcode::BGE_UN_S | Opcode::BGE_UN => self.branch_compare(operand, Compare::GtEqUn),
            Opcode::BGT_UN_S | Opcode::BGT_UN => self.branch_compare(operand, Compare::GtUn),
            Opcode::BLE_UN_S | Opcode::BLE_UN => self.branch_compare(operand, Compare::LtEqUn),
            Opcode::BLT_UN_S | Opcode::BLT_UN => self.branch_compare(operand, Compare::LtUn),
            Opcode::SWITCH => self.switch(operand),

            // ── calls ────────────────────────────────────────────────────────
            Opcode::CALL | Opcode::CALLVIRT => self.call(opcode, operand),
            Opcode::CALLI => self.call_indirect(operand),
            Opcode::RET => self.ret(),
            Opcode::LDFTN => self.load_function_pointer(operand),
            Opcode::LDVIRTFTN => self.load_virtual_function_pointer(operand),

            // ── objects, arrays, fields, values ──────────────────────────────
            Opcode::LDSTR => self.load_string(operand),
            Opcode::NEWOBJ => self.new_object(operand),
            Opcode::NEWARR => self.new_array(operand),
            Opcode::CASTCLASS => self.cast_class(operand),
            Opcode::ISINST => self.is_instance(operand),
            Opcode::BOX => self.box_value(operand),
            Opcode::UNBOX | Opcode::UNBOX_ANY => self.unbox_value(opcode, operand),
            Opcode::INITOBJ => self.init_object(operand),
            Opcode::SIZEOF => self.size_of(operand),
            Opcode::LDTOKEN => self.load_token(operand),
            Opcode::LDOBJ => self.load_object(operand),
            Opcode::STOBJ => self.store_object(),
            Opcode::CPOBJ => self.copy_object(),
            Opcode::LDFLD => self.load_field(operand),
            Opcode::LDFLDA => self.load_field_address(operand),
            Opcode::STFLD => self.store_field(operand),
            Opcode::LDSFLD => self.load_static_field(operand),
            Opcode::LDSFLDA => self.load_static_field_address(operand),
            Opcode::STFLD_80 => self.store_static_field(operand),
            Opcode::LDLEN => self.load_length(),
            Opcode::LDELEMA => self.load_element_address(operand),
            Opcode::LDELEM
            | Opcode::LDELEM_I1
            | Opcode::LDELEM_U1
            | Opcode::LDELEM_I2
            | Opcode::LDELEM_U2
            | Opcode::LDELEM_I4
            | Opcode::LDELEM_U4
            | Opcode::LDELEM_I8
            | Opcode::LDELEM_I
            | Opcode::LDELEM_R4
            | Opcode::LDELEM_R8
            | Opcode::LDELEM_REF => self.load_element(opcode, operand),
            Opcode::STELEM
            | Opcode::STELEM_I1
            | Opcode::STELEM_I2
            | Opcode::STELEM_I4
            | Opcode::STELEM_I8
            | Opcode::STELEM_I
            | Opcode::STELEM_R4
            | Opcode::STELEM_R8
            | Opcode::STELEM_REF => self.store_element(opcode),
            Opcode::LDIND_I1
            | Opcode::LDIND_U1
            | Opcode::LDIND_I2
            | Opcode::LDIND_U2
            | Opcode::LDIND_I4
            | Opcode::LDIND_U4
            | Opcode::LDIND_I8
            | Opcode::LDIND_I
            | Opcode::LDIND_R4
            | Opcode::LDIND_R8
            | Opcode::LDIND_REF => self.load_indirect(opcode),
            Opcode::STIND_I1
            | Opcode::STIND_I2
            | Opcode::STIND_I4
            | Opcode::STIND_I8
            | Opcode::STIND_I
            | Opcode::STIND_R4
            | Opcode::STIND_R8
            | Opcode::STIND_REF => self.store_indirect(opcode),

            // ── exceptions ───────────────────────────────────────────────────
            Opcode::THROW => self.throw(operand),
            Opcode::RETHROW => self.rethrow(),
            Opcode::LEAVE | Opcode::LEAVE_S => self.leave(operand),
            Opcode::ENDFINALLY => self.end_finally(),
            Opcode::ENDFILTER => self.end_filter(),

            // ── blocks, function pointers, typed references ──────────────────
            Opcode::CPBLK => self.copy_block(),
            Opcode::INITBLK => self.init_block(),
            Opcode::LOCALLOC => self.local_alloc(),
            Opcode::JMP => self.jump_to_method(operand),
            Opcode::MKREFANY => self.make_typed_reference(operand),
            Opcode::REFANYVAL => self.typed_reference_value(operand),
            Opcode::REFANYTYPE => self.typed_reference_type(),
            Opcode::ARGLIST => Err(Control::Error(ClrError::unsupported(
                "arglist: varargs needs call-site signatures, which this reader does not model",
            ))),

            other => Err(Control::Error(ClrError::unsupported(format!(
                "opcode {} ({:#06x})",
                other.name(),
                other.0
            )))),
        }
    }

    /// `ckfinite`: reject NaN and the infinities.
    fn check_finite(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        let number = value.to_f64()?;
        if !number.is_finite() {
            return Err(self.raise(
                "System.ArithmeticException",
                "the value is not a finite number",
            ));
        }
        self.push(value)?;
        Ok(())
    }

    /// Push a stack value, mapping the error into [`Control`].
    fn push_value(&mut self, value: ClrValue) -> Result<(), Control> {
        self.push(value)?;
        Ok(())
    }
}
