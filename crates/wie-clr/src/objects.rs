//! Object, array, string, field, pointer and value-type instructions.
//!
//! Allocation and element access go through [`crate::heap::GcHeap`] by handle:
//! a stack value can only name an object with a [`GcId`], so the collector can
//! always find it. Managed pointers name entries in the VM's address table
//! rather than host addresses, which is what lets `ldflda`, `ldelema` and
//! `unbox` address a field, an element and a boxed payload without `unsafe`.
//!
//! # Value types
//!
//! A struct on the evaluation stack is a [`ClrValue::Struct`] carrying its
//! fields by value, so assignment copies it — the CLI's rule. `newobj` on a
//! struct constructor therefore cannot have the constructor write into the
//! result: the object does not exist yet. Instead the caller allocates a
//! temporary slot, passes its address as `this`, and asks the frame to copy the
//! slot out when the constructor returns ([`ReturnAction::CopySlot`]).

use crate::cil::Operand;
use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcId};
use crate::metadata::table;
use crate::opcodes::Opcode;
use crate::types::{Addr, ClrType, ClrValue, MethodSignature, TypeId};
use crate::typesystem::TypeKind;
use crate::vm::{CallTarget, ClrVm, Control, HostBridge, ReturnAction};

impl<H: HostBridge> ClrVm<H> {
    // ── strings ──────────────────────────────────────────────────────────────

    pub(crate) fn load_string(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let text = {
            let metadata = self.metadata(module)?;
            String::from_utf16_lossy(&metadata.user_string(token_value & 0x00FF_FFFF)?)
        };
        let id = self.allocate_string(text);
        self.push(ClrValue::ObjectRef(id))?;
        Ok(())
    }

    // ── allocation ───────────────────────────────────────────────────────────

    /// `newobj`: allocate, then run the constructor against the new object.
    pub(crate) fn new_object(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let target = self.resolve_call(module, token_value)?;
        let site = target.site().clone();
        let type_id = site
            .type_id
            .or_else(|| Some(self.type_id_by_name(site.type_name.clone().as_str())));
        let Some(type_id) = type_id else {
            return Err(Control::Error(ClrError::type_error(
                "newobj without a declaring type",
            )));
        };
        let info = self.type_info(type_id)?;
        // `newobj` supplies `this` itself, so only the parameters come off.
        let params = MethodSignature {
            has_this: false,
            ..site.signature.clone()
        };
        let args = self.pop_args(&params)?;

        match info.kind {
            TypeKind::ValueType | TypeKind::Enum => {
                let default = self.default_value_of_id(type_id)?;
                let slot = self.slots.len();
                self.slots.push(default);
                let handle = self.address(Addr::Slot(slot))?;
                let mut ctor_args = vec![ClrValue::ManagedPtr(handle)];
                ctor_args.extend(args);
                match target {
                    CallTarget::Method(site) => {
                        self.push_frame_with(
                            site,
                            ctor_args,
                            false,
                            Some(ReturnAction::CopySlot(slot)),
                        )?;
                    }
                    other => {
                        // A struct with only an intrinsic constructor: the
                        // default value is the result.
                        drop(other);
                        let value = self.slot(slot)?;
                        self.push(value)?;
                    }
                }
                Ok(())
            }
            _ => match target {
                CallTarget::Intrinsic(site) => {
                    let id = match crate::intrinsics::construct(self, &site, &args)? {
                        Some(id) => id,
                        None => self.allocate_instance(type_id)?,
                    };
                    self.push(ClrValue::ObjectRef(id))?;
                    Ok(())
                }
                CallTarget::Method(site) => {
                    self.ensure_type_initialized(Some(type_id))?;
                    let id = self.allocate_instance(type_id)?;
                    self.push(ClrValue::ObjectRef(id))?;
                    let mut ctor_args = vec![ClrValue::ObjectRef(id)];
                    ctor_args.extend(args);
                    // The object is the caller's result; the constructor's
                    // return is dropped.
                    self.push_frame(site, ctor_args, true)?;
                    Ok(())
                }
                CallTarget::PInvoke { dll, func, .. } => Err(Control::Error(
                    ClrError::unsupported(format!("newobj of the P/Invoke target {dll}!{func}")),
                )),
            },
        }
    }

    /// Allocate an instance of `type_id`, defaulting every declared field.
    pub(crate) fn allocate_instance(&mut self, type_id: TypeId) -> ClrResult<GcId> {
        let info = self.type_info(type_id)?;
        let mut fields = Vec::with_capacity(info.instance_fields.len());
        for field in &info.instance_fields {
            fields.push(self.default_value(&field.ty)?);
        }
        Ok(self.heap.allocate(ClrObject::Instance { type_id, fields }))
    }

    /// `newarr`: allocate a zero-based array of `count` default elements.
    pub(crate) fn new_array(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let element = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let element_type = self.clr_type_of(element)?;
        let length = self.pop()?.to_i8()?;
        let length = usize::try_from(length).map_err(|_| {
            Control::Guest(
                self.allocate_exception("System.OverflowException", "array length is negative"),
            )
        })?;
        let mut items = Vec::with_capacity(length.min(1 << 16));
        for _ in 0..length {
            items.push(self.default_value(&element_type)?);
        }
        let id = self.heap.allocate(ClrObject::Array { element, items });
        self.push(ClrValue::ObjectRef(id))?;
        Ok(())
    }

    // ── type tests and conversions ───────────────────────────────────────────

    pub(crate) fn cast_class(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let target = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let value = self.pop()?;
        match &value {
            ClrValue::Null => {
                self.push(ClrValue::Null)?;
                return Ok(());
            }
            ClrValue::ObjectRef(id) => {
                let runtime = self.object_type_id(*id)?;
                if self.is_assignable(runtime, target)? {
                    self.push(value)?;
                    return Ok(());
                }
            }
            ClrValue::Struct { type_id, .. } => {
                if self.is_assignable(*type_id, target)? {
                    self.push(value)?;
                    return Ok(());
                }
            }
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "castclass of a {}",
                    other.type_name()
                ))));
            }
        }
        let name = self
            .types
            .name_of(target)
            .map_or_else(String::new, str::to_owned);
        Err(Control::Guest(self.allocate_exception(
            "System.InvalidCastException",
            &format!("cannot cast an object to {name}"),
        )))
    }

    pub(crate) fn is_instance(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let target = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let value = self.pop()?;
        let matches = match &value {
            ClrValue::Null => false,
            ClrValue::ObjectRef(id) => {
                let runtime = self.object_type_id(*id)?;
                self.is_assignable(runtime, target)?
            }
            ClrValue::Struct { type_id, .. } => self.is_assignable(*type_id, target)?,
            ClrValue::ManagedPtr(handle) => {
                let handle = *handle;
                let inner = self.read_address(handle)?;
                match inner {
                    ClrValue::Struct { type_id, .. } => self.is_assignable(type_id, target)?,
                    _ => false,
                }
            }
            _ => false,
        };
        if matches {
            self.push(value)?;
        } else {
            self.push(ClrValue::Null)?;
        }
        Ok(())
    }

    /// `box T`: a value type becomes a heap object holding the value.
    pub(crate) fn box_value(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let target = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let value = self.pop()?;
        // Boxing a reference type (or `null`) is a no-op in CIL.
        if value.is_reference() {
            self.push(value)?;
            return Ok(());
        }
        let inner = match value {
            ClrValue::ManagedPtr(handle) => self.read_address(handle)?,
            other => other,
        };
        let id = self.heap.allocate(ClrObject::Boxed {
            type_id: target,
            value: inner,
        });
        self.push(ClrValue::ObjectRef(id))?;
        Ok(())
    }

    /// `unbox` (a managed pointer to the payload) and `unbox.any` (the value).
    pub(crate) fn unbox_value(&mut self, opcode: Opcode, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let target = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            // `unbox.any` of a value type that is already the value is a cast.
            if opcode == Opcode::UNBOX_ANY {
                let runtime = match &value {
                    ClrValue::Struct { type_id, .. } => Some(*type_id),
                    _ => None,
                };
                if let Some(runtime) = runtime
                    && runtime == target
                {
                    self.push(value)?;
                    return Ok(());
                }
            }
            return Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "unbox of a null reference",
            )));
        };
        let object = self.heap.get(id)?.clone();
        match object {
            ClrObject::Boxed { value, .. } => {
                if opcode == Opcode::UNBOX_ANY {
                    self.push(value)?;
                } else {
                    let handle = self.address(Addr::Boxed(id))?;
                    self.push(ClrValue::ManagedPtr(handle))?;
                }
                Ok(())
            }
            ClrObject::String(text) => {
                // `unbox.any string` is a cast, not an unbox.
                let text = text.clone();
                if opcode == Opcode::UNBOX_ANY {
                    let id = self.allocate_string(text);
                    self.push(ClrValue::ObjectRef(id))?;
                } else {
                    let handle = self.address(Addr::Boxed(id))?;
                    self.push(ClrValue::ManagedPtr(handle))?;
                }
                Ok(())
            }
            other => Err(Control::Error(ClrError::type_error(format!(
                "unbox of a {} that holds no value type",
                other.kind_name()
            )))),
        }
    }

    /// `initobj T`: write the default value through a managed pointer.
    pub(crate) fn init_object(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let target = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let default = self.default_value_of_id(target)?;
        let value = self.pop()?;
        let ClrValue::ManagedPtr(handle) = value else {
            return Err(Control::Error(ClrError::type_error(
                "initobj needs a managed pointer",
            )));
        };
        self.write_address(handle, default)?;
        Ok(())
    }

    /// `sizeof T`.
    pub(crate) fn size_of(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let target = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let ty = self.clr_type_of(target)?;
        let size = self.size_of_type(&ty)?;
        self.push(ClrValue::I4(i32::try_from(size).unwrap_or(i32::MAX)))?;
        Ok(())
    }

    /// `ldtoken`: a runtime type, field or method handle.
    pub(crate) fn load_token(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let table_id = u8::try_from(token_value >> 24)
            .map_err(|_| Control::Error(ClrError::cil("token without a table")))?;
        let row = token_value & 0x00FF_FFFF;
        match table_id {
            table::TYPE_DEF | table::TYPE_REF | table::TYPE_SPEC => {
                let (type_args, method_args) = self.frame_generic_args()?;
                let target =
                    self.resolve_type_token(module, token_value, &type_args, &method_args)?;
                self.push(ClrValue::TypeHandle(target))?;
            }
            table::FIELD => {
                let field = self.resolve_field_ref(module, token_value)?;
                self.push(ClrValue::FieldHandle {
                    module: u32::try_from(field.module).unwrap_or(u32::MAX),
                    field: field.row,
                })?;
            }
            table::MEMBER_REF => {
                let (name, class, signature) = {
                    let metadata = self.metadata(module)?;
                    let member = metadata.member_ref(row)?;
                    (member.name.clone(), member.class, member.signature.to_vec())
                };
                if signature.first().copied() == Some(0x06) {
                    let field = self.resolve_field_ref(module, token_value)?;
                    drop(name);
                    self.push(ClrValue::FieldHandle {
                        module: u32::try_from(field.module).unwrap_or(u32::MAX),
                        field: field.row,
                    })?;
                    let _ = class;
                } else {
                    let target = self.resolve_call(module, token_value)?;
                    let site = target.site().clone();
                    let handle = site.handle.ok_or_else(|| {
                        Control::Error(ClrError::not_found(format!(
                            "ldtoken of {}::{name} has no method body",
                            site.type_name
                        )))
                    })?;
                    self.push(ClrValue::MethodPtr {
                        module: u32::try_from(handle.module).unwrap_or(u32::MAX),
                        row: handle.row,
                    })?;
                }
            }
            table::METHOD_DEF | table::METHOD_SPEC => {
                let target = self.resolve_call(module, token_value)?;
                let site = target.site().clone();
                let handle = site.handle.ok_or_else(|| {
                    Control::Error(ClrError::not_found(format!(
                        "ldtoken of {}::{} has no method body",
                        site.type_name, site.method
                    )))
                })?;
                self.push(ClrValue::MethodPtr {
                    module: u32::try_from(handle.module).unwrap_or(u32::MAX),
                    row: handle.row,
                })?;
            }
            other => {
                return Err(Control::Error(ClrError::unsupported(format!(
                    "ldtoken of table {other:#04x}"
                ))));
            }
        }
        Ok(())
    }

    // ── function pointers ────────────────────────────────────────────────────

    /// `ldftn`.
    pub(crate) fn load_function_pointer(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let target = self.resolve_call(module, token_value)?;
        let handle = target.site().handle.ok_or_else(|| {
            Control::Error(ClrError::not_found(format!(
                "ldftn of {}::{} has no method body",
                target.site().type_name,
                target.site().method
            )))
        })?;
        self.push(ClrValue::MethodPtr {
            module: u32::try_from(handle.module).unwrap_or(u32::MAX),
            row: handle.row,
        })?;
        Ok(())
    }

    /// `ldvirtftn`: the address of the method the object's runtime type
    /// provides.
    pub(crate) fn load_virtual_function_pointer(
        &mut self,
        operand: &Operand,
    ) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let target = self.resolve_call(module, token_value)?;
        let site = target.site().clone();
        let key = crate::typesystem::method_key(&site.method, &site.signature);
        let value = self.pop()?;
        let runtime = match &value {
            ClrValue::ObjectRef(id) => Some(self.object_type_id(*id)?),
            ClrValue::Struct { type_id, .. } => Some(*type_id),
            ClrValue::ManagedPtr(handle) => {
                let handle = *handle;
                match self.read_address(handle)? {
                    ClrValue::Struct { type_id, .. } => Some(type_id),
                    _ => None,
                }
            }
            _ => None,
        };
        let handle = match runtime {
            Some(runtime) => {
                let is_interface = site
                    .type_id
                    .map(|id| {
                        self.type_info(id)
                            .map(|info| info.kind == TypeKind::Interface)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
                let resolved = if is_interface {
                    match site.type_id {
                        Some(declaring) => self
                            .interface_target(runtime, declaring, &key)?
                            .or(self.virtual_target(runtime, &key)?),
                        None => self.virtual_target(runtime, &key)?,
                    }
                } else {
                    self.virtual_target(runtime, &key)?
                };
                resolved.or(site.handle)
            }
            None => site.handle,
        };
        let handle = handle.ok_or_else(|| {
            Control::Error(ClrError::not_found(format!(
                "ldvirtftn of {}::{} has no target",
                site.type_name, site.method
            )))
        })?;
        self.push(ClrValue::MethodPtr {
            module: u32::try_from(handle.module).unwrap_or(u32::MAX),
            row: handle.row,
        })?;
        Ok(())
    }

    // ── fields ───────────────────────────────────────────────────────────────

    pub(crate) fn load_field(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let field = self.resolve_field_ref(module, token_value)?;
        let target = self.pop()?;
        let value = self.field_value(field.module, field.row, target)?;
        self.push(value)?;
        Ok(())
    }

    /// Read one field out of a receiver, which is an object or a struct.
    fn field_value(
        &mut self,
        module: usize,
        row: u32,
        receiver: ClrValue,
    ) -> Result<ClrValue, Control> {
        match receiver {
            ClrValue::ObjectRef(id) => {
                let object = self.heap.get(id)?.clone();
                if let ClrObject::Boxed { value, .. } = object {
                    let ClrValue::Struct { fields, .. } = value else {
                        return Err(Control::Error(ClrError::type_error(
                            "ldfld on a boxed scalar",
                        )));
                    };
                    let index = self.field_index_raw(module, row, None)?;
                    return fields.get(index).cloned().ok_or_else(|| {
                        Control::Error(ClrError::Heap(format!(
                            "field {index} is outside the boxed struct"
                        )))
                    });
                }
                let runtime = object.type_id().unwrap_or(TypeId(0));
                eprintln!(
                    "DBG ldfld obj kind={} runtime={:?} name={:?}",
                    object.kind_name(),
                    runtime,
                    self.types.name_of(runtime)
                );
                let index = self.field_index_raw(module, row, Some(runtime))?;
                object
                    .fields()
                    .and_then(|fields| fields.get(index).cloned())
                    .ok_or_else(|| {
                        Control::Error(ClrError::Heap(format!(
                            "field {index} is outside the instance"
                        )))
                    })
            }
            ClrValue::ManagedPtr(handle) => {
                let value = self.read_address(handle)?;
                let ClrValue::Struct { type_id, fields } = value else {
                    return Err(Control::Error(ClrError::type_error(
                        "ldfld through a pointer to a non-struct",
                    )));
                };
                let index = self.field_index_raw(module, row, Some(type_id))?;
                fields.get(index).cloned().ok_or_else(|| {
                    Control::Error(ClrError::Heap(format!(
                        "field {index} is outside the struct"
                    )))
                })
            }
            // `ldloc` pushes a struct local as a value, and Roslyn reads its
            // fields straight off that copy (`s.A` on a struct local).
            ClrValue::Struct { type_id, fields } => {
                let index = self.field_index_raw(module, row, Some(type_id))?;
                fields.get(index).cloned().ok_or_else(|| {
                    Control::Error(ClrError::Heap(format!(
                        "field {index} is outside the struct"
                    )))
                })
            }
            ClrValue::ValueType(inner) => self.field_value(module, row, *inner),
            ClrValue::Null => Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "ldfld on a null reference",
            ))),
            other => Err(Control::Error(ClrError::type_error(format!(
                "ldfld on a {}",
                other.type_name()
            )))),
        }
    }

    pub(crate) fn store_field(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let field = self.resolve_field_ref(module, token_value)?;
        let value = self.pop()?;
        let receiver = self.pop()?;
        match receiver {
            ClrValue::ObjectRef(id) => {
                let object = self.heap.get(id)?.clone();
                if let ClrObject::Boxed {
                    type_id,
                    value: boxed_value,
                } = object
                {
                    let mut inner = boxed_value;
                    let ClrValue::Struct { fields, .. } = &mut inner else {
                        return Err(Control::Error(ClrError::type_error(
                            "stfld on a boxed scalar",
                        )));
                    };
                    let index = self.field_index_raw(module, field.row, Some(type_id))?;
                    let Some(slot) = fields.get_mut(index) else {
                        return Err(Control::Error(ClrError::Heap(format!(
                            "field {index} is outside the boxed struct"
                        ))));
                    };
                    *slot = value;
                    if let ClrObject::Boxed { value: boxed, .. } = self.heap.get_mut(id)? {
                        *boxed = inner;
                    }
                    return Ok(());
                }
                let runtime = object.type_id().unwrap_or(TypeId(0));
                let index = self.field_index_raw(module, field.row, Some(runtime))?;
                let object = self.heap.get_mut(id)?;
                match object.fields_mut().and_then(|fields| fields.get_mut(index)) {
                    Some(slot) => {
                        *slot = value;
                        Ok(())
                    }
                    None => Err(Control::Error(ClrError::Heap(format!(
                        "field {index} is outside the instance"
                    )))),
                }
            }
            ClrValue::ManagedPtr(handle) => {
                let container = self.read_address(handle)?;
                let ClrValue::Struct {
                    type_id,
                    mut fields,
                } = container
                else {
                    return Err(Control::Error(ClrError::type_error(
                        "stfld through a pointer to a non-struct",
                    )));
                };
                let index = self.field_index_raw(module, field.row, Some(type_id))?;
                let Some(slot) = fields.get_mut(index) else {
                    return Err(Control::Error(ClrError::Heap(format!(
                        "field {index} is outside the struct"
                    ))));
                };
                *slot = value;
                self.write_address(handle, ClrValue::Struct { type_id, fields })?;
                Ok(())
            }
            ClrValue::Null => Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "stfld on a null reference",
            ))),
            // A struct pushed by value: the write lands in the copy the IL is
            // holding, which is what the CLI specifies for a non-addressable
            // receiver.
            ClrValue::Struct {
                type_id,
                mut fields,
            } => {
                let index = self.field_index_raw(module, field.row, Some(type_id))?;
                match fields.get_mut(index) {
                    Some(slot) => {
                        *slot = value;
                        Ok(())
                    }
                    None => Err(Control::Error(ClrError::Heap(format!(
                        "field {index} is outside the struct"
                    )))),
                }
            }
            other => Err(Control::Error(ClrError::type_error(format!(
                "stfld on a {}",
                other.type_name()
            )))),
        }
    }

    pub(crate) fn load_field_address(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let field = self.resolve_field_ref(module, token_value)?;
        let receiver = self.pop()?;
        match receiver {
            ClrValue::ObjectRef(id) => {
                let runtime = self.object_type_id(id)?;
                let index = self.field_index_raw(module, field.row, Some(runtime))?;
                let handle = self.address(Addr::Field { object: id, index })?;
                self.push(ClrValue::ManagedPtr(handle))?;
                Ok(())
            }
            ClrValue::ManagedPtr(base) => {
                let container = self.read_address(base)?;
                let ClrValue::Struct { type_id, .. } = container else {
                    return Err(Control::Error(ClrError::type_error(
                        "ldflda through a pointer to a non-struct",
                    )));
                };
                let index = self.field_index_raw(module, field.row, Some(type_id))?;
                let handle = self.address(Addr::Nested { base, index })?;
                self.push(ClrValue::ManagedPtr(handle))?;
                Ok(())
            }
            ClrValue::Null => Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "ldflda on a null reference",
            ))),
            other => Err(Control::Error(ClrError::type_error(format!(
                "ldflda on a {}",
                other.type_name()
            )))),
        }
    }

    /// The instance slot index of a field on a type, or on the struct whose
    /// fields were synthesised by the runtime.
    fn field_index_raw(
        &mut self,
        module: usize,
        row: u32,
        owner: Option<TypeId>,
    ) -> Result<usize, Control> {
        if module == usize::MAX {
            // A synthesised BCL value type: the row *is* the field index.
            return Ok(usize::try_from(row).unwrap_or(0));
        }
        let Some(owner) = owner else {
            return Err(Control::Error(ClrError::type_error(
                "a field access without a declaring type",
            )));
        };
        let info = self.type_info(owner)?;
        if let Some(slot) = info.field_slot(module, row) {
            return Ok(slot);
        }
        let field_name = self
            .metadata(module)
            .ok()
            .and_then(|metadata| metadata.field(row).ok())
            .map(|field| field.name.clone())
            .unwrap_or_default();
        let method = self
            .frames
            .last()
            .and_then(|frame| {
                self.modules
                    .get(frame.method.module)
                    .and_then(|loaded| loaded.metadata().ok())
                    .and_then(|metadata| metadata.method_def(frame.method.row).ok())
                    .map(|def| def.name.clone())
            })
            .unwrap_or_default();
        Err(Control::Error(ClrError::not_found(format!(
            "field `{field_name}` ({module}:{row}) is not part of {} (in {method})",
            info.name
        ))))
    }

    pub(crate) fn load_static_field(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let field = self.resolve_field_ref(module, token_value)?;
        let value = self.read_static(field)?;
        self.push(value)?;
        Ok(())
    }

    pub(crate) fn store_static_field(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let field = self.resolve_field_ref(module, token_value)?;
        let value = self.pop()?;
        self.write_static(field, value)?;
        Ok(())
    }

    pub(crate) fn load_static_field_address(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let field = self.resolve_field_ref(module, token_value)?;
        self.ensure_type_initialized(Some(field.owner))?;
        let key = crate::types::StaticKey {
            type_id: field.owner,
            module: u32::try_from(field.module).unwrap_or(u32::MAX),
            field: field.row,
        };
        if !self.statics.contains_key(&key) {
            let default = self.read_static(field)?;
            self.statics.insert(key, default);
        }
        let handle = self.address(Addr::Static(key))?;
        self.push(ClrValue::ManagedPtr(handle))?;
        Ok(())
    }

    // ── indirect access and value-type copying ───────────────────────────────

    /// `ldobj T`: read a value through a managed pointer.
    pub(crate) fn load_object(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let target = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let pointer = self.pop()?;
        let ClrValue::ManagedPtr(handle) = pointer else {
            return Err(Control::Error(ClrError::type_error(
                "ldobj needs a managed pointer",
            )));
        };
        let value = self.read_address(handle)?;
        // A value read into a reference-typed slot keeps the object; a value
        // read as a different struct type is re-typed.
        let value = match value {
            ClrValue::Struct { .. } => {
                let ty = self.clr_type_of(target)?;
                if matches!(ty, ClrType::ValueType(_) | ClrType::GenericInst { .. }) {
                    match value {
                        ClrValue::Struct { fields, .. } => ClrValue::Struct {
                            type_id: target,
                            fields,
                        },
                        other => other,
                    }
                } else {
                    value
                }
            }
            other => other,
        };
        self.push(value)?;
        Ok(())
    }

    /// `stobj T`: write a value through a managed pointer.
    pub(crate) fn store_object(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        let pointer = self.pop()?;
        let ClrValue::ManagedPtr(handle) = pointer else {
            return Err(Control::Error(ClrError::type_error(
                "stobj needs a managed pointer",
            )));
        };
        self.write_address(handle, value)?;
        Ok(())
    }

    /// `cpobj T`: copy a value from one address to another.
    pub(crate) fn copy_object(&mut self) -> Result<(), Control> {
        let destination = self.pop()?;
        let source = self.pop()?;
        let (ClrValue::ManagedPtr(destination), ClrValue::ManagedPtr(source)) =
            (destination, source)
        else {
            return Err(Control::Error(ClrError::type_error(
                "cpobj needs two managed pointers",
            )));
        };
        let value = self.read_address(source)?;
        self.write_address(destination, value)?;
        Ok(())
    }

    // ── arrays ───────────────────────────────────────────────────────────────

    pub(crate) fn load_length(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            return Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "ldlen on a null reference",
            )));
        };
        let length = match self.heap.get(id)? {
            ClrObject::Array { items, .. } => items.len(),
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

    /// `ldelema T`: the address of one array element.
    pub(crate) fn load_element_address(&mut self, operand: &Operand) -> Result<(), Control> {
        let _ = operand;
        let index = self.pop()?.to_i8()?;
        let array = self.pop()?;
        let Some(id) = array.as_object() else {
            return Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "ldelema on a null reference",
            )));
        };
        let index = self.check_index(id, index)?;
        let handle = self.address(Addr::Element { array: id, index })?;
        self.push(ClrValue::ManagedPtr(handle))?;
        Ok(())
    }

    /// Bound-check an array index and convert it.
    fn check_index(&mut self, array: GcId, index: i64) -> Result<usize, Control> {
        let length = match self.heap.get(array)? {
            ClrObject::Array { items, .. } => items.len(),
            other => {
                return Err(Control::Error(ClrError::type_error(format!(
                    "array access on a {}",
                    other.kind_name()
                ))));
            }
        };
        match usize::try_from(index) {
            Ok(index) if index < length => Ok(index),
            _ => Err(Control::Guest(self.allocate_exception(
                "System.IndexOutOfRangeException",
                "array index is out of range",
            ))),
        }
    }

    pub(crate) fn load_element(
        &mut self,
        opcode: Opcode,
        operand: &Operand,
    ) -> Result<(), Control> {
        let index = self.pop()?.to_i8()?;
        let array = self.pop()?;
        let Some(id) = array.as_object() else {
            return Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "ldelem on a null reference",
            )));
        };
        let index = self.check_index(id, index)?;
        let element = match self.heap.get(id)? {
            ClrObject::Array { items, .. } => items.get(index).cloned(),
            _ => None,
        };
        let Some(element) = element else {
            return Err(Control::Guest(self.allocate_exception(
                "System.IndexOutOfRangeException",
                "array index is out of range",
            )));
        };
        let _ = operand;
        self.push(normalize_element(element, opcode))?;
        Ok(())
    }

    pub(crate) fn store_element(&mut self, opcode: Opcode) -> Result<(), Control> {
        let value = denormalize_element(self.pop()?, opcode);
        let index = self.pop()?.to_i8()?;
        let array = self.pop()?;
        let Some(id) = array.as_object() else {
            return Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "stelem on a null reference",
            )));
        };
        let index = self.check_index(id, index)?;
        match self.heap.get_mut(id)? {
            ClrObject::Array { items, .. } => {
                if let Some(slot) = items.get_mut(index) {
                    *slot = value;
                }
                Ok(())
            }
            other => Err(Control::Error(ClrError::type_error(format!(
                "stelem on a {}",
                other.kind_name()
            )))),
        }
    }

    // ── indirect access through `ldind`/`stind` ──────────────────────────────

    pub(crate) fn load_indirect(&mut self, opcode: Opcode) -> Result<(), Control> {
        let pointer = self.pop()?;
        let ClrValue::ManagedPtr(handle) = pointer else {
            return Err(Control::Error(ClrError::type_error(
                "ldind needs a managed pointer",
            )));
        };
        let value = self.read_address(handle)?;
        self.push(normalize_element(value, opcode))?;
        Ok(())
    }

    pub(crate) fn store_indirect(&mut self, opcode: Opcode) -> Result<(), Control> {
        let value = denormalize_element(self.pop()?, opcode);
        let pointer = self.pop()?;
        let ClrValue::ManagedPtr(handle) = pointer else {
            return Err(Control::Error(ClrError::type_error(
                "stind needs a managed pointer",
            )));
        };
        self.write_address(handle, value)?;
        Ok(())
    }

    // ── block operations ─────────────────────────────────────────────────────

    /// `cpblk`: copy `size` bytes from one address to another.
    ///
    /// A pointer here names one cell, not a byte range, so a copy within a
    /// scalar is done on the cell's little-endian bytes and a whole-cell copy
    /// (the case `Unsafe.As`/`Span` helpers generate) moves the value itself.
    pub(crate) fn copy_block(&mut self) -> Result<(), Control> {
        let size = self.pop_block_size()?;
        let source = self.pop_pointer("cpblk source")?;
        let destination = self.pop_pointer("cpblk destination")?;
        if size == 0 {
            return Ok(());
        }
        let value = self.read_address(source)?;
        let target = self.read_address(destination)?;
        let copied = match (cell_bytes(&value), cell_bytes(&target)) {
            (Some(from), Some(into)) => {
                let mut bytes = into;
                let take = size.min(from.len()).min(bytes.len());
                if let (Some(head), Some(tail)) = (bytes.get_mut(..take), from.get(..take)) {
                    head.copy_from_slice(tail);
                }
                bytes_to_cell(&bytes, &target)
            }
            // A struct, object or null cell has no byte view: copy it whole.
            _ => Some(value),
        };
        let copied = copied.ok_or_else(|| {
            Control::Error(ClrError::type_error(
                "cpblk destination has no fixed byte width",
            ))
        })?;
        self.write_address(destination, copied)?;
        Ok(())
    }

    /// `initblk`: fill `size` bytes at an address with a byte value.
    ///
    /// `memset`-style zeroing (`size` covering the whole cell) resets the cell to
    /// its type's default, which is what `stackalloc` and `Span.Clear` ask for.
    pub(crate) fn init_block(&mut self) -> Result<(), Control> {
        let size = self.pop_block_size()?;
        let fill = u8::try_from(self.pop()?.to_i8()? & 0xff).unwrap_or(0);
        let destination = self.pop_pointer("initblk destination")?;
        if size == 0 {
            return Ok(());
        }
        let target = self.read_address(destination)?;
        let filled = match cell_bytes(&target) {
            Some(mut bytes) => {
                let take = size.min(bytes.len());
                if let Some(head) = bytes.get_mut(..take) {
                    head.fill(fill);
                }
                bytes_to_cell(&bytes, &target)
            }
            // No byte view: only a whole-cell clear is meaningful.
            None => (fill == 0).then_some(ClrValue::Null),
        };
        let filled = filled.ok_or_else(|| {
            Control::Error(ClrError::type_error(
                "initblk needs a byte-addressable cell or a zero fill",
            ))
        })?;
        self.write_address(destination, filled)?;
        Ok(())
    }

    /// `localloc`: reserve `size` zeroed bytes for the rest of the frame.
    ///
    /// The reservation is a managed byte array, so the address it returns is an
    /// ordinary [`Addr::Element`] and the collector still sees the storage. It is
    /// deliberately *not* freed on return: nothing in the model can hold a raw
    /// pointer past the frame, and the array becomes unreachable with the frame.
    pub(crate) fn local_alloc(&mut self) -> Result<(), Control> {
        let size = self.pop_block_size()?;
        let element = self.type_id_by_name("System.Byte");
        let items = vec![ClrValue::I4(0); size];
        let array = self
            .heap_mut()
            .allocate(ClrObject::Array { element, items });
        let handle = self.address(Addr::Element { array, index: 0 })?;
        self.push(ClrValue::ManagedPtr(handle))?;
        Ok(())
    }

    /// Pop a block size, rejecting the negative values the CLI leaves undefined.
    fn pop_block_size(&mut self) -> Result<usize, Control> {
        let size = self.pop()?.to_i8()?;
        usize::try_from(size)
            .map_err(|_| Control::Error(ClrError::cil(format!("block size {size} is negative"))))
    }

    /// Pop a managed pointer, naming it in the error when it is not one.
    fn pop_pointer(&mut self, what: &str) -> Result<u32, Control> {
        match self.pop()? {
            ClrValue::ManagedPtr(handle) => Ok(handle),
            other => Err(Control::Error(ClrError::type_error(format!(
                "{what} needs a managed pointer, got {}",
                other.type_name()
            )))),
        }
    }

    // ── typed references ─────────────────────────────────────────────────────

    /// `mkrefany T`: pair an address with the type it refers to.
    pub(crate) fn make_typed_reference(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let type_id = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let handle = self.pop_pointer("mkrefany")?;
        self.push(ClrValue::TypedRef { type_id, handle })?;
        Ok(())
    }

    /// `refanyval T`: the address inside a typed reference, when `T` matches.
    ///
    /// ECMA-335 III.4.28 makes a type mismatch an `InvalidCastException`, which
    /// is a managed exception the guest can catch.
    pub(crate) fn typed_reference_value(&mut self, operand: &Operand) -> Result<(), Control> {
        let token_value = crate::vm::token(operand)?;
        let module = self.current_module()?;
        let (type_args, method_args) = self.frame_generic_args()?;
        let expected = self.resolve_type_token(module, token_value, &type_args, &method_args)?;
        let value = self.pop()?;
        let ClrValue::TypedRef { type_id, handle } = value else {
            return Err(Control::Error(ClrError::type_error(format!(
                "refanyval needs a typed reference, got {}",
                value.type_name()
            ))));
        };
        if !self.is_assignable(type_id, expected)? {
            return Err(Control::Guest(self.allocate_exception(
                "System.InvalidCastException",
                "the typed reference names a different type",
            )));
        }
        self.push(ClrValue::ManagedPtr(handle))?;
        Ok(())
    }

    /// `refanytype`: the type handle inside a typed reference.
    pub(crate) fn typed_reference_type(&mut self) -> Result<(), Control> {
        let value = self.pop()?;
        let ClrValue::TypedRef { type_id, .. } = value else {
            return Err(Control::Error(ClrError::type_error(format!(
                "refanytype needs a typed reference, got {}",
                value.type_name()
            ))));
        };
        self.push(ClrValue::TypeHandle(type_id))?;
        Ok(())
    }
}

/// The little-endian bytes of a cell, when it has a fixed width.
fn cell_bytes(value: &ClrValue) -> Option<Vec<u8>> {
    match value {
        ClrValue::I4(number) => Some(number.to_le_bytes().to_vec()),
        ClrValue::I8(number) => Some(number.to_le_bytes().to_vec()),
        ClrValue::R4(number) => Some(number.to_le_bytes().to_vec()),
        ClrValue::R8(number) => Some(number.to_le_bytes().to_vec()),
        ClrValue::Bool(flag) => Some(vec![u8::from(*flag)]),
        ClrValue::Char(character) => Some(u32::from(*character).to_le_bytes()[..2].to_vec()),
        ClrValue::ManagedPtr(handle) => Some(handle.to_le_bytes().to_vec()),
        _ => None,
    }
}

/// Rebuild a cell of the same shape as `template` from its bytes.
fn bytes_to_cell(bytes: &[u8], template: &ClrValue) -> Option<ClrValue> {
    let mut wide = [0_u8; 8];
    for (slot, byte) in wide.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    match template {
        ClrValue::I4(_) => Some(ClrValue::I4(i32::from_le_bytes(wide[..4].try_into().ok()?))),
        ClrValue::I8(_) => Some(ClrValue::I8(i64::from_le_bytes(wide))),
        ClrValue::R4(_) => Some(ClrValue::R4(f32::from_le_bytes(wide[..4].try_into().ok()?))),
        ClrValue::R8(_) => Some(ClrValue::R8(f64::from_le_bytes(wide))),
        ClrValue::Bool(_) => Some(ClrValue::Bool(wide[0] != 0)),
        ClrValue::Char(_) => Some(ClrValue::Char(char::from_u32(u32::from(
            u16::from_le_bytes(wide[..2].try_into().ok()?),
        ))?)),
        ClrValue::ManagedPtr(_) => Some(ClrValue::ManagedPtr(u32::from_le_bytes(
            wide[..4].try_into().ok()?,
        ))),
        _ => None,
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
