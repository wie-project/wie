//! Local/argument access, arithmetic, conversions, branches, and calls.
//!
//! Everything here runs against the frame the [`ClrVm`] loop already selected.
//! Object instructions live in [`crate::objects`], exception dispatch in
//! [`crate::exceptions`].
//!
//! # Calls
//!
//! [`ClrVm::enter_call`] is the one place a call becomes a frame, and it owns
//! the four things a call can mean: a static or direct call, a virtual call
//! resolved through the runtime type's vtable, a call on a value type under a
//! `constrained.` prefix (which must *not* box), and a `tail.` call that replaces
//! the current frame instead of stacking on it — the last one being why F#
//! tail-recursive loops run here instead of overflowing the frame limit.

use crate::cil::Operand;
use crate::error::{ClrError, ClrResult};
use crate::opcodes::Opcode;
use crate::types::{Addr, ClrType, ClrValue, TypeId};
use crate::typesystem::method_key;
use crate::vm::{Arith, CallSite, CallTarget, ClrVm, Compare, Control, HostBridge};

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
        let handle = self.address(Addr::Slot(slot))?;
        self.push(ClrValue::ManagedPtr(handle))?;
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
        let handle = self.address(Addr::Slot(slot))?;
        self.push(ClrValue::ManagedPtr(handle))?;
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

    /// Whether an operator is one of the overflow-checking forms.
    pub(crate) fn arith(&mut self, operator: Arith) -> Result<(), Control> {
        let right = self.pop()?;
        let left = self.pop()?;

        if matches!(
            operator,
            Arith::AddOvf
                | Arith::AddOvfUn
                | Arith::SubOvf
                | Arith::SubOvfUn
                | Arith::MulOvf
                | Arith::MulOvfUn
        ) {
            return self.arith_overflow(operator, left, right);
        }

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
                _ => return Err(Control::Error(ClrError::type_error("bad operator"))),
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
            _ => return Err(Control::Error(ClrError::type_error("bad operator"))),
        };
        self.push(ClrValue::I4(value))?;
        Ok(())
    }

    /// The `add.ovf`/`sub.ovf`/`mul.ovf` family (II.3.2, II.3.79).
    fn arith_overflow(
        &mut self,
        operator: Arith,
        left: ClrValue,
        right: ClrValue,
    ) -> Result<(), Control> {
        let unsigned = matches!(
            operator,
            Arith::AddOvfUn | Arith::SubOvfUn | Arith::MulOvfUn
        );
        let wide = matches!(left, ClrValue::I8(_)) || matches!(right, ClrValue::I8(_));
        let mut overflow = || {
            Control::Guest(
                self.allocate_exception("System.OverflowException", "arithmetic overflow"),
            )
        };
        if wide {
            let a = left.to_i8()?;
            let b = right.to_i8()?;
            let result = if unsigned {
                let (x, y) = (a as u64, b as u64);
                match operator {
                    Arith::AddOvfUn | Arith::AddOvf => x.checked_add(y).map(|value| value as i64),
                    Arith::SubOvfUn | Arith::SubOvf => x.checked_sub(y).map(|value| value as i64),
                    _ => x.checked_mul(y).map(|value| value as i64),
                }
            } else {
                match operator {
                    Arith::AddOvfUn | Arith::AddOvf => a.checked_add(b),
                    Arith::SubOvfUn | Arith::SubOvf => a.checked_sub(b),
                    _ => a.checked_mul(b),
                }
            };
            let Some(result) = result else {
                return Err(overflow());
            };
            self.push(ClrValue::I8(result))?;
            return Ok(());
        }
        let a = i32::try_from(left.to_i8()?).unwrap_or(0);
        let b = i32::try_from(right.to_i8()?).unwrap_or(0);
        let result = if unsigned {
            let (x, y) = (a as u32, b as u32);
            match operator {
                Arith::AddOvfUn | Arith::AddOvf => x.checked_add(y).map(|value| value as i32),
                Arith::SubOvfUn | Arith::SubOvf => x.checked_sub(y).map(|value| value as i32),
                _ => x.checked_mul(y).map(|value| value as i32),
            }
        } else {
            match operator {
                Arith::AddOvfUn | Arith::AddOvf => a.checked_add(b),
                Arith::SubOvfUn | Arith::SubOvf => a.checked_sub(b),
                _ => a.checked_mul(b),
            }
        };
        let Some(result) = result else {
            return Err(overflow());
        };
        self.push(ClrValue::I4(result))?;
        Ok(())
    }

    pub(crate) fn compare(&mut self, operator: Compare) -> Result<(), Control> {
        let right = self.pop()?;
        let left = self.pop()?;
        self.push(ClrValue::Bool(compare_values(&left, &right, operator)?))?;
        Ok(())
    }

    /// `conv.*`: the truncating conversions.
    pub(crate) fn convert(&mut self, target: ClrType) -> Result<(), Control> {
        let value = self.pop()?;
        let converted = match target {
            ClrType::I1 => ClrValue::I4(i32::from(value.to_i8()? as i8)),
            ClrType::U1 => ClrValue::I4(i32::from(value.to_i8()? as u8)),
            ClrType::I2 => ClrValue::I4(i32::from(value.to_i8()? as i16)),
            ClrType::U2 => ClrValue::I4(i32::from(value.to_i8()? as u16)),
            ClrType::I4 => ClrValue::I4(value.to_i8()? as i32),
            ClrType::U4 => ClrValue::I4(value.to_i8()? as u32 as i32),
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

    /// `conv.ovf.*`: the range-checked conversions.
    ///
    /// The source's signedness is not carried by a stack value, so an `.un`
    /// operator reads the operand as unsigned and the plain form as signed — the
    /// reading that makes `conv.ovf.i1.un` reject 200 rather than 56.
    pub(crate) fn convert_ovf(
        &mut self,
        target: ClrType,
        unsigned_source: bool,
    ) -> Result<(), Control> {
        let value = self.pop()?;
        let integral = value.to_i8()?;
        let as_unsigned = if matches!(value, ClrValue::I8(_)) {
            integral as u64
        } else {
            u64::from(integral as u32)
        };
        let overflow = |vm: &mut Self| -> Control {
            Control::Guest(vm.allocate_exception("System.OverflowException", "conversion overflow"))
        };
        let converted = match target {
            ClrType::I1
            | ClrType::U1
            | ClrType::I2
            | ClrType::U2
            | ClrType::I4
            | ClrType::U4
            | ClrType::I8
            | ClrType::U8
            | ClrType::NativeInt
            | ClrType::NativeUInt => {
                let (min, max) = integer_range(&target);
                let candidate = if unsigned_source {
                    i128::from(as_unsigned)
                } else {
                    i128::from(integral)
                };
                if candidate < min || candidate > max {
                    return Err(overflow(self));
                }
                match &target {
                    ClrType::I8 | ClrType::U8 | ClrType::NativeInt | ClrType::NativeUInt => {
                        ClrValue::I8(candidate as i64)
                    }
                    _ => ClrValue::I4(candidate as i32),
                }
            }
            ClrType::R4 => ClrValue::R4(value.to_f64()? as f32),
            ClrType::R8 => ClrValue::R8(value.to_f64()?),
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "conv.ovf to {} is not supported",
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

    pub(crate) fn jump_to(&mut self, target: i64) -> Result<(), Control> {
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

    pub(crate) fn call(&mut self, opcode: Opcode, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let target = self.resolve_call(module, token_value)?;
        let (constrained, tail) = {
            let frame = self.frame()?;
            (frame.constrained, frame.tail)
        };
        self.enter_call(target, opcode == Opcode::CALLVIRT, constrained, tail)
    }

    /// `jmp`: hand control to another method whose signature matches.
    ///
    /// ECMA-335 III.4.21 makes this a tail transfer, not a call: the arguments
    /// already on the evaluation stack are the callee's, and the current frame
    /// is replaced rather than stacked under a new one.
    pub(crate) fn jump_to_method(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let target = self.resolve_call(module, token_value)?;
        self.enter_call(target, false, None, true)
    }

    /// Execute one resolved call.
    pub(crate) fn enter_call(
        &mut self,
        target: CallTarget,
        virtual_call: bool,
        constrained: Option<u32>,
        tail: bool,
    ) -> Result<(), Control> {
        let static_site = target.site().clone();
        let args = self.pop_args(&static_site.signature)?;
        let target = if virtual_call || constrained.is_some() {
            self.virtualise(target, constrained, &args)?
        } else {
            target
        };
        match target {
            CallTarget::Method(site) => {
                if tail {
                    self.tail_enter(site, args)
                } else {
                    self.push_frame(site, args, false)?;
                    Ok(())
                }
            }
            CallTarget::PInvoke { dll, func, .. } => {
                let value = self.host.invoke_pinvoke(&dll, &func, &args)?;
                if static_site.returns_value() {
                    self.push(value)?;
                }
                Ok(())
            }
            CallTarget::Intrinsic(site) => {
                let returns = site.returns_value();
                let outcome = crate::intrinsics::dispatch(self, &site, &args);
                // An intrinsic signals a managed failure by parking an exception
                // instead of returning a `Control`, which it has no way to
                // build. Draining it before the result is inspected is what
                // makes those exceptions catchable, and it wins over an error
                // the intrinsic hit on the way out.
                if let Some(exception) = self.take_pending_exception() {
                    return Err(Control::Guest(exception));
                }
                let value = outcome?.ok_or_else(|| {
                    Control::Error(ClrError::not_found(format!(
                        "no intrinsic for {}::{}",
                        site.type_name, site.method
                    )))
                })?;
                if returns {
                    self.push(value)?;
                }
                Ok(())
            }
        }
    }

    /// Replace the current frame with the callee's (`tail.`).
    fn tail_enter(&mut self, site: CallSite, args: Vec<ClrValue>) -> Result<(), Control> {
        let discard = self.frame()?.discard_return;
        self.pop_frame()
            .ok_or_else(|| Control::stack("tail call with no frame"))?;
        self.push_frame(site, args, discard)?;
        Ok(())
    }

    /// Resolve a `callvirt`/`constrained.` call to the method the runtime type
    /// actually provides.
    fn virtualise(
        &mut self,
        target: CallTarget,
        constrained: Option<u32>,
        args: &[ClrValue],
    ) -> ClrResult<CallTarget> {
        let site = target.site().clone();
        // A static method has no `this` to dispatch on.
        if !site.signature.has_this {
            return Ok(target);
        }
        let key = method_key(&site.method, &site.signature);
        let declaring = site.type_id;

        if let Some(token) = constrained {
            let (type_args, method_args) = self.frame_generic_args()?;
            let constrained_id =
                self.resolve_type_token(site_module(&site, self), token, &type_args, &method_args)?;
            let info = self.type_info(constrained_id)?;
            if info.kind.is_value() {
                // A value type under `constrained.` is called in place: no box.
                if let Some(declaring) = declaring
                    && self
                        .type_info(declaring)
                        .map(|info| info.kind == crate::typesystem::TypeKind::Interface)
                        .unwrap_or(false)
                    && let Some(handle) = self.interface_target(constrained_id, declaring, &key)?
                {
                    return self
                        .site_for_override(handle, constrained_id, site.method_args.clone())
                        .map(CallTarget::Method);
                }
                if let Some(handle) = self.virtual_target(constrained_id, &key)? {
                    return self
                        .site_for_override(handle, constrained_id, site.method_args.clone())
                        .map(CallTarget::Method);
                }
                return Ok(target);
            }
            // A reference type: dereference and dispatch normally.
            if let Some(ClrValue::ManagedPtr(handle)) = args.first()
                && let Some(value) = self.deref_for_dispatch(*handle)?
            {
                return self.virtualise_by_value(target, &value, &key, declaring);
            }
        }

        let Some(receiver) = args.first() else {
            return Ok(target);
        };
        match receiver {
            ClrValue::ObjectRef(_) | ClrValue::Null => {
                self.virtualise_by_value(target, receiver, &key, declaring)
            }
            ClrValue::ManagedPtr(handle) => {
                let handle = *handle;
                match self.deref_for_dispatch(handle)? {
                    Some(value) => self.virtualise_by_value(target, &value, &key, declaring),
                    None => Ok(target),
                }
            }
            _ => Ok(target),
        }
    }

    /// Dispatch on a value's runtime type.
    fn virtualise_by_value(
        &mut self,
        target: CallTarget,
        receiver: &ClrValue,
        key: &str,
        declaring: Option<TypeId>,
    ) -> ClrResult<CallTarget> {
        let site = target.site().clone();
        let runtime = match receiver {
            ClrValue::ObjectRef(id) => self.object_type_id(*id)?,
            ClrValue::Null => {
                return Err(ClrError::Host("callvirt on a null reference".to_owned()));
            }
            ClrValue::Struct { type_id, .. } => *type_id,
            _ => return Ok(target),
        };
        let is_interface = declaring
            .map(|id| {
                self.type_info(id)
                    .map(|info| info.kind == crate::typesystem::TypeKind::Interface)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let handle = if let Some(declaring) = declaring.filter(|_| is_interface) {
            self.interface_target(runtime, declaring, key)?
                .or(self.virtual_target(runtime, key)?)
        } else {
            self.virtual_target(runtime, key)?
        };
        match handle {
            Some(handle) => {
                let site = self.site_for_override(handle, runtime, site.method_args.clone())?;
                Ok(CallTarget::Method(site))
            }
            // No override: keep what the token named (an intrinsic `object`
            // member on a boxed value, for instance).
            None => Ok(target),
        }
    }

    /// The value behind a managed pointer, for dispatch purposes.
    fn deref_for_dispatch(&mut self, handle: u32) -> ClrResult<Option<ClrValue>> {
        match self.resolve_address(handle)? {
            Addr::Slot(_) | Addr::Static(_) | Addr::Boxed(_) | Addr::Nested { .. } => {
                Ok(Some(self.read_address(handle)?))
            }
            Addr::Field { object, .. } => {
                let is_instance = self
                    .heap
                    .get(object)
                    .map(|found| found.kind_name() == "Instance")
                    .unwrap_or(false);
                Ok(is_instance.then_some(ClrValue::ObjectRef(object)))
            }
            Addr::Element { array, .. } => Ok(Some(ClrValue::ObjectRef(array))),
        }
    }

    /// `calli`: a call through a function pointer.
    pub(crate) fn call_indirect(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let signature = {
            let metadata = self.metadata(module)?;
            if token_value >> 24 != u32::from(crate::metadata::table::STAND_ALONE_SIG) {
                return Err(Control::Error(ClrError::cil(format!(
                    "calli token {token_value:#010x} is not a StandAloneSig"
                ))));
            }
            let row = metadata.stand_alone_sig(token_value & 0x00FF_FFFF)?;
            crate::types::MethodSignature::parse(row.signature, &metadata)?
        };
        let value = self.pop()?;
        let ClrValue::MethodPtr { module: owner, row } = value else {
            return Err(Control::Error(ClrError::type_error(format!(
                "calli needs a function pointer, got {}",
                value.type_name()
            ))));
        };
        let args = self.pop_args(&signature)?;
        let handle = crate::vm::MethodHandle {
            module: usize::try_from(owner).unwrap_or(module),
            row,
        };
        let target = self.resolve_method_def(handle.module, handle.row, None, Vec::new())?;
        match target {
            CallTarget::Method(site) => {
                let returns = site.returns_value();
                self.push_frame(site, args, false)?;
                let _ = returns;
                Ok(())
            }
            other => {
                let site = other.site().clone();
                let returns = site.returns_value();
                let outcome = self.invoke_leaf(other, args);
                if let Some(exception) = self.take_pending_exception() {
                    return Err(Control::Guest(exception));
                }
                let value = outcome?;
                if returns {
                    self.push(value)?;
                }
                Ok(())
            }
        }
    }

    /// The executing frame's reified generic arguments, as `ClrType`s.
    pub(crate) fn frame_generic_args(&self) -> ClrResult<(Vec<ClrType>, Vec<ClrType>)> {
        let frame = self.frame()?;
        Ok((
            self.types.clr_types(&frame.type_args),
            self.types.clr_types(&frame.method_args),
        ))
    }

    pub(crate) fn ret(&mut self) -> Result<(), Control> {
        let frame = self
            .pop_frame()
            .ok_or_else(|| Control::stack("ret with no frame"))?;
        let value = match frame.on_return {
            // A struct's `newobj` owns the result slot: the constructor wrote
            // into it, so the value is read back rather than returned.
            Some(crate::vm::ReturnAction::CopySlot(slot)) => self.slot(slot)?,
            Some(crate::vm::ReturnAction::Capture) => {
                self.return_value = Some(if frame.returns_void {
                    ClrValue::Null
                } else {
                    frame.stack.last().cloned().unwrap_or(ClrValue::Null)
                });
                return Ok(());
            }
            None => {
                if frame.returns_void {
                    ClrValue::Null
                } else {
                    frame.stack.last().cloned().unwrap_or(ClrValue::Null)
                }
            }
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

/// The module a call site's tokens belong to.
fn site_module<H: HostBridge>(site: &CallSite, vm: &ClrVm<H>) -> usize {
    site.handle.map_or_else(
        || vm.frames.last().map_or(0, |frame| frame.method.module),
        |handle| handle.module,
    )
}

/// The inclusive integer range a conversion target admits.
fn integer_range(target: &ClrType) -> (i128, i128) {
    match target {
        ClrType::I1 => (i128::from(i8::MIN), i128::from(i8::MAX)),
        ClrType::U1 => (0, i128::from(u8::MAX)),
        ClrType::I2 => (i128::from(i16::MIN), i128::from(i16::MAX)),
        ClrType::U2 => (0, i128::from(u16::MAX)),
        ClrType::I4 => (i128::from(i32::MIN), i128::from(i32::MAX)),
        ClrType::U4 => (0, i128::from(u32::MAX)),
        ClrType::I8 | ClrType::NativeInt => (i128::from(i64::MIN), i128::from(i64::MAX)),
        _ => (0, i128::from(u64::MAX)),
    }
}

/// Whether a stack value is truthy (`brtrue`/`brfalse`).
fn truthy(value: &ClrValue) -> Result<bool, Control> {
    Ok(match value {
        ClrValue::Bool(value) => *value,
        ClrValue::I4(value) => *value != 0,
        ClrValue::I8(value) => *value != 0,
        ClrValue::R4(value) => *value != 0.0,
        ClrValue::R8(value) => *value != 0.0,
        ClrValue::Char(value) => *value != '\0',
        ClrValue::ObjectRef(_) | ClrValue::ManagedPtr(_) | ClrValue::MethodPtr { .. } => true,
        ClrValue::TypeHandle(_) | ClrValue::FieldHandle { .. } | ClrValue::TypedRef { .. } => true,
        ClrValue::Struct { .. } | ClrValue::ValueType(_) => {
            return Err(Control::Error(ClrError::type_error(
                "a struct has no truth value",
            )));
        }
        ClrValue::Null => false,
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
    // Managed pointers compare by identity, which the address table interns.
    if let (ClrValue::ManagedPtr(a), ClrValue::ManagedPtr(b)) = (left, right) {
        return match operator {
            Compare::Eq => Ok(a == b),
            Compare::NeUn => Ok(a != b),
            _ => Err(Control::Error(ClrError::type_error(
                "ordering comparison of managed pointers",
            ))),
        };
    }
    if let (
        ClrValue::MethodPtr {
            module: am,
            row: ar,
        },
        ClrValue::MethodPtr {
            module: bm,
            row: br,
        },
    ) = (left, right)
    {
        let equal = am == bm && ar == br;
        return match operator {
            Compare::Eq => Ok(equal),
            Compare::NeUn => Ok(!equal),
            _ => Err(Control::Error(ClrError::type_error(
                "ordering comparison of function pointers",
            ))),
        };
    }
    if let (ClrValue::TypeHandle(a), ClrValue::TypeHandle(b)) = (left, right) {
        let equal = a == b;
        return match operator {
            Compare::Eq => Ok(equal),
            Compare::NeUn => Ok(!equal),
            _ => Err(Control::Error(ClrError::type_error(
                "ordering comparison of type handles",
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
            Compare::NeUn => a != b,
            Compare::Gt => a > b,
            Compare::GtUn => a > b,
            Compare::GtEq => a >= b,
            Compare::GtEqUn => a >= b,
            Compare::Lt => a < b,
            Compare::LtUn => a < b,
            Compare::LtEq => a <= b,
            Compare::LtEqUn => a <= b,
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
