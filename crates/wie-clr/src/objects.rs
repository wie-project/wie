//! Object, array, string and field instructions.
//!
//! Allocation, element access and field access all go through [`crate::heap::GcHeap`] by
//! handle: there is no way to hold an object reference in a stack value other
//! than a [`GcId`], so the collector can always find it.

use crate::cil::Operand;
use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcId};
use crate::metadata::{CodedToken, table};
use crate::opcodes::Opcode;
use crate::types::{ClrType, ClrValue, MethodSignature};
use crate::vm::{CallTarget, ClrVm, Control, HostBridge};

impl<H: HostBridge> ClrVm<H> {
    // ── objects, arrays, strings ─────────────────────────────────────────────

    pub(crate) fn load_string(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let text = {
            let loaded = self.module(module)?;
            let metadata = loaded.metadata()?;
            String::from_utf16_lossy(&metadata.user_string(token_value & 0x00FF_FFFF)?)
        };
        let id = self.allocate_string(text);
        self.push(ClrValue::ObjectRef(id))?;
        Ok(())
    }

    pub(crate) fn new_object(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let target = self.resolve_target(module, token_value)?;

        match target {
            CallTarget::Intrinsic {
                type_name,
                signature,
                ..
            } => {
                // `newobj` supplies `this` itself, so only the declared
                // parameters come off the stack.
                let signature = MethodSignature {
                    has_this: false,
                    ..signature
                };
                let args = self.pop_args(&signature)?;
                let id = match crate::intrinsics::construct(self, &type_name, &args)? {
                    Some(id) => id,
                    None => self.allocate_instance(&type_name)?,
                };
                self.push(ClrValue::ObjectRef(id))?;
                Ok(())
            }
            CallTarget::Method { handle, signature } => {
                let params = MethodSignature {
                    has_this: false,
                    ..signature.clone()
                };
                let args = self.pop_args(&params)?;
                let type_name = self.method_owner(handle.module, handle.row)?;
                let id = self.allocate_instance(&type_name)?;
                // The object is the caller's result; the constructor's return is
                // dropped.
                self.push(ClrValue::ObjectRef(id))?;
                let mut ctor_args = vec![ClrValue::ObjectRef(id)];
                ctor_args.extend(args);
                self.push_frame_discarding(handle, signature, ctor_args, true)?;
                Ok(())
            }
            CallTarget::PInvoke { dll, func, .. } => Err(Control::Error(ClrError::unsupported(
                format!("newobj of the P/Invoke target {dll}!{func}"),
            ))),
        }
    }

    /// Allocate an instance of `type_name`, defaulting every declared field.
    pub(crate) fn allocate_instance(&mut self, type_name: &str) -> ClrResult<GcId> {
        for index in 0..self.modules.len() {
            let defaults = {
                let loaded = &self.modules[index];
                let Ok(metadata) = loaded.metadata() else {
                    continue;
                };
                match metadata.find_type_def(type_name) {
                    Ok(Some(type_def)) => {
                        let (start, end) = metadata.field_range(type_def)?;
                        let mut defaults = Vec::new();
                        for row in start..end {
                            defaults.push(ClrValue::default_of(&crate::exceptions::field_type(
                                &metadata, row,
                            )?));
                        }
                        Some(defaults)
                    }
                    _ => None,
                }
            };
            if let Some(fields) = defaults {
                let type_id = self.type_id_for(type_name);
                return Ok(self.heap.allocate(ClrObject::Instance { type_id, fields }));
            }
        }
        let type_id = self.type_id_for(type_name);
        Ok(self.heap.allocate(ClrObject::Instance {
            type_id,
            fields: Vec::new(),
        }))
    }

    pub(crate) fn new_array(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let element = {
            let loaded = self.module(module)?;
            let metadata = loaded.metadata()?;
            let coded = CodedToken::type_def_or_ref(token_value & 0x00FF_FFFF)?;
            if coded.table == table::TYPE_DEF {
                let row = metadata.type_def(coded.row)?;
                if row.flags & 0x0000_0008 != 0 {
                    ClrType::ValueType(row.full_name())
                } else {
                    ClrType::Class(row.full_name())
                }
            } else {
                ClrType::Class(metadata.type_name_of(coded)?)
            }
        };
        let length = self.pop()?.to_i8()?;
        let length = usize::try_from(length)
            .map_err(|_| Control::Error(ClrError::type_error("array length is negative")))?;
        let default = ClrValue::default_of(&element);
        let items = vec![default; length.min(1 << 20)];
        let id = self.heap.allocate(ClrObject::Array(items));
        self.push(ClrValue::ObjectRef(id))?;
        Ok(())
    }

    pub(crate) fn cast_class(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let target = self.type_name_from_token(token_value)?;
        let value = self.pop()?;
        if value.is_null() {
            self.push(ClrValue::Null)?;
            return Ok(());
        }
        let id = value
            .as_object()
            .ok_or_else(|| Control::stack("castclass of a value that is not an object"))?;
        if self.is_assignable(id, &target)? {
            self.push(ClrValue::ObjectRef(id))?;
            Ok(())
        } else {
            Err(self.raise(
                "System.InvalidCastException",
                &format!("cannot cast an object to {target}"),
            ))
        }
    }

    pub(crate) fn is_instance(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let target = self.type_name_from_token(token_value)?;
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            self.push(ClrValue::Null)?;
            return Ok(());
        };
        if self.is_assignable(id, &target)? {
            self.push(ClrValue::ObjectRef(id))?;
        } else {
            self.push(ClrValue::Null)?;
        }
        Ok(())
    }

    pub(crate) fn box_value(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let _target = self.type_name_from_token(token_value)?;
        let value = self.pop()?;
        // Boxing a reference type is a no-op in CIL.
        if value.is_reference() {
            self.push(value)?;
            return Ok(());
        }
        let id = self.heap.allocate(ClrObject::Boxed(value));
        self.push(ClrValue::ObjectRef(id))?;
        Ok(())
    }

    pub(crate) fn unbox_value(&mut self, opcode: Opcode, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let _target = self.type_name_from_token(token_value)?;
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            return Err(self.raise("System.NullReferenceException", "unbox of a null reference"));
        };
        let inner = match self.heap.get(id)? {
            ClrObject::Boxed(value) => Some(value.clone()),
            ClrObject::String(text) => {
                Some(ClrValue::ObjectRef(self.allocate_string(text.clone())))
            }
            _ => None,
        };
        let Some(inner) = inner else {
            return Err(Control::Error(ClrError::type_error(
                "unbox of an object that holds no value type",
            )));
        };
        if opcode == Opcode::UNBOX_ANY {
            self.push(inner)?;
        } else {
            let slot = u32::try_from(self.slots.len())
                .map_err(|_| Control::stack("slot arena is full"))?;
            self.slots.push(inner);
            self.push(ClrValue::ManagedPtr(slot))?;
        }
        Ok(())
    }

    pub(crate) fn init_object(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let target = self.type_name_from_token(token_value)?;
        let default = ClrValue::default_of(&ClrType::ValueType(target));
        let value = self.pop()?;
        let ClrValue::ManagedPtr(slot) = value else {
            return Err(Control::Error(ClrError::type_error(
                "initobj needs a managed pointer",
            )));
        };
        self.set_slot(usize::try_from(slot).unwrap_or(usize::MAX), default)?;
        Ok(())
    }

    pub(crate) fn load_field(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let index = self.field_index(module, token_value)?;
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            return Err(self.raise("System.NullReferenceException", "ldfld on a null reference"));
        };
        let field = match self.heap.get(id)? {
            ClrObject::Instance { fields, .. } => fields.get(index).cloned(),
            _ => None,
        };
        let field = field.ok_or_else(|| {
            Control::Error(ClrError::Heap(format!(
                "field {index} is outside the instance"
            )))
        })?;
        self.push(field)?;
        Ok(())
    }

    pub(crate) fn store_field(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let index = self.field_index(module, token_value)?;
        let value = self.pop()?;
        let target = self.pop()?;
        let Some(id) = target.as_object() else {
            return Err(self.raise("System.NullReferenceException", "stfld on a null reference"));
        };
        match self.heap.get_mut(id)? {
            ClrObject::Instance { fields, .. } => {
                let slot = fields.get_mut(index).ok_or_else(|| {
                    Control::Error(ClrError::Heap(format!(
                        "field {index} is outside the instance"
                    )))
                })?;
                *slot = value;
            }
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "cannot store a field into a {}",
                    other.kind_name()
                ))));
            }
        }
        Ok(())
    }

    pub(crate) fn load_length(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            return Err(self.raise("System.NullReferenceException", "ldlen on a null reference"));
        };
        let length = match self.heap.get(id)? {
            ClrObject::Array(items) => items.len(),
            ClrObject::String(text) => text.chars().count(),
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "ldlen on a {}",
                    other.kind_name()
                ))));
            }
        };
        self.push(ClrValue::I4(i32::try_from(length).unwrap_or(i32::MAX)))?;
        Ok(())
    }

    pub(crate) fn load_element(&mut self, opcode: Opcode) -> Result<(), Control> {
        let index = self.pop()?.to_i8()?;
        let array = self.pop()?;
        let Some(id) = array.as_object() else {
            return Err(self.raise(
                "System.NullReferenceException",
                "ldelem on a null reference",
            ));
        };
        let element = match self.heap.get(id)? {
            ClrObject::Array(items) => usize::try_from(index)
                .ok()
                .and_then(|index| items.get(index).cloned()),
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "ldelem on a {}",
                    other.kind_name()
                ))));
            }
        };
        let Some(element) = element else {
            return Err(self.raise(
                "System.IndexOutOfRangeException",
                "array index is out of range",
            ));
        };
        self.push(normalize_element(element, opcode))?;
        Ok(())
    }

    pub(crate) fn store_element(&mut self, opcode: Opcode) -> Result<(), Control> {
        let value = denormalize_element(self.pop()?, opcode);
        let index = self.pop()?.to_i8()?;
        let array = self.pop()?;
        let Some(id) = array.as_object() else {
            return Err(self.raise(
                "System.NullReferenceException",
                "stelem on a null reference",
            ));
        };
        match self.heap.get_mut(id)? {
            ClrObject::Array(items) => {
                let slot = usize::try_from(index)
                    .ok()
                    .and_then(|index| items.get_mut(index));
                let Some(slot) = slot else {
                    return Err(self.raise(
                        "System.IndexOutOfRangeException",
                        "array index is out of range",
                    ));
                };
                *slot = value;
            }
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "stelem on a {}",
                    other.kind_name()
                ))));
            }
        }
        Ok(())
    }

    pub(crate) fn load_indirect(&mut self, opcode: Opcode) -> Result<(), Control> {
        let pointer = self.pop()?;
        let ClrValue::ManagedPtr(slot) = pointer else {
            return Err(Control::Error(ClrError::type_error(
                "ldind needs a managed pointer",
            )));
        };
        let value = self.slot(usize::try_from(slot).unwrap_or(usize::MAX))?;
        self.push(normalize_element(value, opcode))?;
        Ok(())
    }

    pub(crate) fn store_indirect(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        let pointer = self.pop()?;
        let ClrValue::ManagedPtr(slot) = pointer else {
            return Err(Control::Error(ClrError::type_error(
                "stind needs a managed pointer",
            )));
        };
        self.set_slot(usize::try_from(slot).unwrap_or(usize::MAX), value)?;
        Ok(())
    }
}

/// Widen an array or indirect element to the width the opcode asked for.
fn normalize_element(value: ClrValue, opcode: Opcode) -> ClrValue {
    match opcode {
        Opcode::LDELEM_I1
        | Opcode::LDELEM_I2
        | Opcode::LDELEM_I4
        | Opcode::LDELEM_U1
        | Opcode::LDELEM_U2
        | Opcode::LDELEM_U4
        | Opcode::LDELEM_I
        | Opcode::LDIND_I1
        | Opcode::LDIND_I2
        | Opcode::LDIND_I4
        | Opcode::LDIND_U1
        | Opcode::LDIND_U2
        | Opcode::LDIND_U4
        | Opcode::LDIND_I => match value {
            ClrValue::Null => ClrValue::I4(0),
            ClrValue::I8(value) => ClrValue::I4(i32::try_from(value).unwrap_or(0)),
            other => other,
        },
        Opcode::LDELEM_R4 | Opcode::LDIND_R4 => match value {
            ClrValue::Null => ClrValue::R4(0.0),
            ClrValue::R8(value) => ClrValue::R4(value as f32),
            other => other,
        },
        Opcode::LDELEM_R8 | Opcode::LDIND_R8 => match value {
            ClrValue::Null => ClrValue::R8(0.0),
            ClrValue::R4(value) => ClrValue::R8(f64::from(value)),
            other => other,
        },
        Opcode::LDELEM_I8 | Opcode::LDIND_I8 => match value {
            ClrValue::Null => ClrValue::I8(0),
            other => other,
        },
        _ => value,
    }
}

/// Narrow a stack value to the width the opcode asked for.
fn denormalize_element(value: ClrValue, opcode: Opcode) -> ClrValue {
    match opcode {
        Opcode::STELEM_I1 | Opcode::STELEM_I2 | Opcode::STELEM_I4 | Opcode::STELEM_I => match value
        {
            ClrValue::I8(value) => ClrValue::I4(i32::try_from(value).unwrap_or(0)),
            other => other,
        },
        Opcode::STELEM_R4 => match value {
            ClrValue::R8(value) => ClrValue::R4(value as f32),
            other => other,
        },
        _ => value,
    }
}
