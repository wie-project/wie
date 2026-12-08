//! Local/argument access, arithmetic, conversions, and branches.
//!
//! Everything here runs against the frame the [`ClrVm`] loop already selected.
//! Object instructions live in [`crate::objects`], exception dispatch in
//! [`crate::exceptions`].

use crate::cil::Operand;
use crate::error::ClrError;
use crate::types::{ClrType, ClrValue};
use crate::vm::{Arith, CallTarget, ClrVm, Compare, Control, HostBridge};

impl<H: HostBridge> ClrVm<H> {
    // ── load / store ─────────────────────────────────────────────────────────

    pub(crate) fn load_arg(&mut self, index: u32) -> Result<(), Control> {
        let slot = self.slot_index(index, true)?;
        let value = self.slot(slot)?;
        self.push(value)?;
        Ok(())
    }

    pub(crate) fn load_arg_address(&mut self, index: u32) -> Result<(), Control> {
        let slot = self.slot_index(index, true)?;
        let slot = u32::try_from(slot).map_err(|_| Control::stack("slot index overflow"))?;
        self.push(ClrValue::ManagedPtr(slot))?;
        Ok(())
    }

    pub(crate) fn store_arg(&mut self, index: u32) -> Result<(), Control> {
        let slot = self.slot_index(index, true)?;
        let value = self.pop()?;
        self.set_slot(slot, value)?;
        Ok(())
    }

    pub(crate) fn load_local(&mut self, index: u32) -> Result<(), Control> {
        let slot = self.slot_index(index, false)?;
        let value = self.slot(slot)?;
        self.push(value)?;
        Ok(())
    }

    pub(crate) fn load_local_address(&mut self, index: u32) -> Result<(), Control> {
        let slot = self.slot_index(index, false)?;
        let slot = u32::try_from(slot).map_err(|_| Control::stack("slot index overflow"))?;
        self.push(ClrValue::ManagedPtr(slot))?;
        Ok(())
    }

    pub(crate) fn store_local(&mut self, index: u32) -> Result<(), Control> {
        let slot = self.slot_index(index, false)?;
        let value = self.pop()?;
        self.set_slot(slot, value)?;
        Ok(())
    }

    pub(crate) fn duplicate(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        self.push(value.clone())?;
        self.push(value)?;
        Ok(())
    }

    pub(crate) fn discard(&mut self) -> Result<(), Control> {
        drop(self.pop()?);
        Ok(())
    }

    // ── arithmetic ───────────────────────────────────────────────────────────

    pub(crate) fn negate(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        let result = match value {
            ClrValue::R8(value) => ClrValue::R8(-value),
            ClrValue::R4(value) => ClrValue::R4(-value),
            ClrValue::I4(value) => ClrValue::I4(value.wrapping_neg()),
            other => ClrValue::I8(other.to_i8()?.wrapping_neg()),
        };
        self.push(result)?;
        Ok(())
    }

    pub(crate) fn bitwise_not(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        match value {
            ClrValue::I8(value) => self.push(ClrValue::I8(!value))?,
            other => {
                let narrow = i32::try_from(other.to_i8()?).unwrap_or(0);
                self.push(ClrValue::I4(!narrow))?;
            }
        }
        Ok(())
    }

    pub(crate) fn arith(&mut self, operator: Arith) -> Result<(), Control> {
        let right = self.pop()?;
        let left = self.pop()?;

        if matches!(left, ClrValue::R4(_) | ClrValue::R8(_))
            || matches!(right, ClrValue::R4(_) | ClrValue::R8(_))
        {
            let a = left.to_f64()?;
            let b = right.to_f64()?;
            let value = match operator {
                Arith::Add => a + b,
                Arith::Sub => a - b,
                Arith::Mul => a * b,
                Arith::Div => {
                    if b == 0.0 {
                        return Err(self.raise("System.DivideByZeroException", "division by zero"));
                    }
                    a / b
                }
                Arith::Rem => a % b,
                other => {
                    return Err(Control::Error(ClrError::type_error(format!(
                        "{other:?} is not defined for floating-point operands"
                    ))));
                }
            };
            let value = if matches!(left, ClrValue::R4(_)) && matches!(right, ClrValue::R4(_)) {
                ClrValue::R4(value as f32)
            } else {
                ClrValue::R8(value)
            };
            self.push(value)?;
            return Ok(());
        }

        if matches!(left, ClrValue::I8(_)) || matches!(right, ClrValue::I8(_)) {
            let a = left.to_i8()?;
            let b = right.to_i8()?;
            let shift = (b & 63) as u32;
            let value: i64 = match operator {
                Arith::Add => a.wrapping_add(b),
                Arith::Sub => a.wrapping_sub(b),
                Arith::Mul => a.wrapping_mul(b),
                Arith::Div => {
                    if b == 0 {
                        return Err(self.raise("System.DivideByZeroException", "division by zero"));
                    }
                    a.wrapping_div(b)
                }
                Arith::DivUn => {
                    if b == 0 {
                        return Err(self.raise("System.DivideByZeroException", "division by zero"));
                    }
                    ((a as u64) / (b as u64)) as i64
                }
                Arith::Rem => {
                    if b == 0 {
                        return Err(self.raise("System.DivideByZeroException", "division by zero"));
                    }
                    a.wrapping_rem(b)
                }
                Arith::RemUn => {
                    if b == 0 {
                        return Err(self.raise("System.DivideByZeroException", "division by zero"));
                    }
                    ((a as u64) % (b as u64)) as i64
                }
                Arith::And => a & b,
                Arith::Or => a | b,
                Arith::Xor => a ^ b,
                Arith::Shl => a.wrapping_shl(shift),
                Arith::Shr => a.wrapping_shr(shift),
                Arith::ShrUn => ((a as u64) >> shift) as i64,
            };
            self.push(ClrValue::I8(value))?;
            return Ok(());
        }

        let a = i32::try_from(left.to_i8()?).unwrap_or(0);
        let b = i32::try_from(right.to_i8()?).unwrap_or(0);
        let shift = (b as u32) & 31;
        let value: i32 = match operator {
            Arith::Add => a.wrapping_add(b),
            Arith::Sub => a.wrapping_sub(b),
            Arith::Mul => a.wrapping_mul(b),
            Arith::Div => {
                if b == 0 {
                    return Err(self.raise("System.DivideByZeroException", "division by zero"));
                }
                a.wrapping_div(b)
            }
            Arith::DivUn => {
                if b == 0 {
                    return Err(self.raise("System.DivideByZeroException", "division by zero"));
                }
                ((a as u32) / (b as u32)) as i32
            }
            Arith::Rem => {
                if b == 0 {
                    return Err(self.raise("System.DivideByZeroException", "division by zero"));
                }
                a.wrapping_rem(b)
            }
            Arith::RemUn => {
                if b == 0 {
                    return Err(self.raise("System.DivideByZeroException", "division by zero"));
                }
                ((a as u32) % (b as u32)) as i32
            }
            Arith::And => a & b,
            Arith::Or => a | b,
            Arith::Xor => a ^ b,
            Arith::Shl => a.wrapping_shl(shift),
            Arith::Shr => a.wrapping_shr(shift),
            Arith::ShrUn => ((a as u32) >> shift) as i32,
        };
        self.push(ClrValue::I4(value))?;
        Ok(())
    }

    pub(crate) fn compare(&mut self, operator: Compare) -> Result<(), Control> {
        let right = self.pop()?;
        let left = self.pop()?;
        self.push(ClrValue::Bool(compare_values(&left, &right, operator)?))?;
        Ok(())
    }

    pub(crate) fn convert(&mut self, target: ClrType) -> Result<(), Control> {
        let value = self.pop()?;
        let converted = match target {
            ClrType::I1 => ClrValue::I4(i32::from(value.to_i8()? as i8)),
            ClrType::U1 => ClrValue::I4(i32::from(value.to_i8()? as u8)),
            ClrType::I2 => ClrValue::I4(i32::from(value.to_i8()? as i16)),
            ClrType::U2 => ClrValue::I4(i32::from(value.to_i8()? as u16)),
            ClrType::I4 => ClrValue::I4(value.to_i8()? as i32),
            ClrType::U4 => ClrValue::I4((value.to_i8()? as u32) as i32),
            ClrType::U8 => ClrValue::I8(value.to_i8()? as u64 as i64),
            ClrType::I8 | ClrType::NativeInt => ClrValue::I8(value.to_i8()?),
            ClrType::NativeUInt => ClrValue::I8(value.to_i8()? as u64 as i64),
            ClrType::R4 => ClrValue::R4(value.to_f64()? as f32),
            ClrType::R8 => ClrValue::R8(value.to_f64()?),
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "conv to {} is not supported",
                    other.name()
                ))));
            }
        };
        self.push(converted)?;
        Ok(())
    }

    // ── branches ─────────────────────────────────────────────────────────────

    /// The absolute offset a branch operand points at: the end of the branch
    /// instruction plus its displacement.
    pub(crate) fn branch_target(&self, operand: &Operand) -> Result<i64, Control> {
        let offset = i64::from(self.frame()?.last_offset);
        match operand {
            Operand::I1(delta) => Ok(offset + 2 + i64::from(*delta)),
            Operand::I4(delta) => Ok(offset + 5 + i64::from(*delta)),
            other => Err(Control::Error(ClrError::cil(format!(
                "expected a branch operand, got {other:?}"
            )))),
        }
    }

    fn jump_to(&mut self, target: i64) -> Result<(), Control> {
        let target = u32::try_from(target)
            .map_err(|_| Control::Error(ClrError::cil("branch target is negative")))?;
        let frame = self.frame_mut()?;
        let index = frame.body.instruction_index(target).ok_or_else(|| {
            Control::Error(ClrError::cil(format!(
                "branch target {target:#x} is not an instruction boundary"
            )))
        })?;
        frame.ip = index;
        Ok(())
    }

    pub(crate) fn jump(&mut self, operand: &Operand) -> Result<(), Control> {
        let target = self.branch_target(operand)?;
        self.jump_to(target)
    }

    pub(crate) fn branch_truthy(&mut self, operand: &Operand) -> Result<(), Control> {
        let target = self.branch_target(operand)?;
        let value = self.pop()?;
        if truthy(&value)? {
            self.jump_to(target)?;
        }
        Ok(())
    }

    pub(crate) fn branch_falsy(&mut self, operand: &Operand) -> Result<(), Control> {
        let target = self.branch_target(operand)?;
        let value = self.pop()?;
        if !truthy(&value)? {
            self.jump_to(target)?;
        }
        Ok(())
    }

    pub(crate) fn branch_compare(
        &mut self,
        operand: &Operand,
        operator: Compare,
    ) -> Result<(), Control> {
        let target = self.branch_target(operand)?;
        let right = self.pop()?;
        let left = self.pop()?;
        if compare_values(&left, &right, operator)? {
            self.jump_to(target)?;
        }
        Ok(())
    }

    pub(crate) fn switch(&mut self, operand: &Operand) -> Result<(), Control> {
        let Operand::Switch(targets) = operand else {
            return Err(Control::Error(ClrError::cil("switch without a jump table")));
        };
        let value = self.pop()?.to_i8()?;
        let index = usize::try_from(value).ok();
        let table_len = i64::try_from(targets.len()).unwrap_or(0);
        // The table follows the opcode byte and its 4-byte case count.
        let base = i64::from(self.frame()?.last_offset) + 1 + 4 + 4 * table_len;
        if let Some(delta) = index.and_then(|index| targets.get(index).copied()) {
            self.jump_to(base + i64::from(delta))?;
        }
        Ok(())
    }

    // ── calls ────────────────────────────────────────────────────────────────

    pub(crate) fn call(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let target = self.resolve_target(module, token_value)?;
        match target {
            CallTarget::Method { handle, signature } => {
                let args = self.pop_args(&signature)?;
                self.push_frame(handle, signature, args)?;
                Ok(())
            }
            CallTarget::PInvoke {
                dll,
                func,
                signature,
            } => {
                let args = self.pop_args(&signature)?;
                let value = self.host.invoke_pinvoke(&dll, &func, &args)?;
                if signature.ret != ClrType::Void {
                    self.push(value)?;
                }
                Ok(())
            }
            CallTarget::Intrinsic {
                type_name,
                method,
                signature,
            } => {
                let args = self.pop_args(&signature)?;
                let value = crate::intrinsics::dispatch(self, &type_name, &method, &args)?;
                match value {
                    Some(value) => {
                        if signature.ret != ClrType::Void {
                            self.push(value)?;
                        }
                    }
                    None => {
                        return Err(Control::Error(ClrError::not_found(format!(
                            "no intrinsic for {type_name}::{method}"
                        ))));
                    }
                }
                Ok(())
            }
        }
    }

    pub(crate) fn ret(&mut self) -> Result<(), Control> {
        let frame = self
            .pop_frame()
            .ok_or_else(|| Control::stack("ret with no frame"))?;
        let value = if frame.returns_void {
            ClrValue::Null
        } else {
            frame.stack.last().cloned().unwrap_or(ClrValue::Null)
        };
        if frame.discard_return {
            return Ok(());
        }
        match self.frames.last_mut() {
            Some(caller) => caller.stack.push(value),
            None => self.return_value = Some(value),
        }
        Ok(())
    }
}

/// Whether a stack value is truthy (`brtrue`/`brfalse`).
fn truthy(value: &ClrValue) -> Result<bool, Control> {
    Ok(match value {
        ClrValue::Bool(value) => *value,
        ClrValue::I4(value) => *value != 0,
        ClrValue::I8(value) => *value != 0,
        ClrValue::ObjectRef(_) => true,
        ClrValue::Null => false,
        other => {
            return Err(Control::Error(ClrError::type_error(format!(
                "{} has no truth value",
                other.type_name()
            ))));
        }
    })
}

/// Compare two stack values.
fn compare_values(left: &ClrValue, right: &ClrValue, operator: Compare) -> Result<bool, Control> {
    if left.is_reference() || right.is_reference() {
        let equal = match (left.as_object(), right.as_object()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => true, // both null
            _ => false,
        };
        return match operator {
            Compare::Eq => Ok(equal),
            Compare::NeUn => Ok(!equal),
            _ => Err(Control::Error(ClrError::type_error(
                "ordering comparison of object references",
            ))),
        };
    }

    let floating = matches!(left, ClrValue::R4(_) | ClrValue::R8(_))
        || matches!(right, ClrValue::R4(_) | ClrValue::R8(_));
    if floating {
        let a = left.to_f64()?;
        let b = right.to_f64()?;
        return Ok(match operator {
            Compare::Eq => a == b,
            Compare::NeUn | Compare::GtUn | Compare::GtEqUn | Compare::LtUn | Compare::LtEqUn => {
                // The unsigned variants are unordered-aware only for integers;
                // for floats they compare the same way.
                match operator {
                    Compare::NeUn => a != b,
                    Compare::GtUn => a > b,
                    Compare::GtEqUn => a >= b,
                    Compare::LtUn => a < b,
                    _ => a <= b,
                }
            }
            Compare::Gt => a > b,
            Compare::GtEq => a >= b,
            Compare::Lt => a < b,
            Compare::LtEq => a <= b,
        });
    }

    let a = left.to_i8()?;
    let b = right.to_i8()?;
    Ok(match operator {
        Compare::Eq => a == b,
        Compare::NeUn => a != b,
        Compare::Gt => a > b,
        Compare::GtUn => (a as u64) > (b as u64),
        Compare::GtEq => a >= b,
        Compare::GtEqUn => (a as u64) >= (b as u64),
        Compare::Lt => a < b,
        Compare::LtUn => (a as u64) < (b as u64),
        Compare::LtEq => a <= b,
        Compare::LtEqUn => (a as u64) <= (b as u64),
    })
}
