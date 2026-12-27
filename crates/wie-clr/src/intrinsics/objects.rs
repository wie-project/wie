//! `System.Object`, `System.Type`, `System.Activator`,
//! `RuntimeHelpers`, `GC`, `Delegate`, and the tuple statics.

use crate::error::ClrResult;
use crate::heap::ClrObject;
use crate::types::{ClrValue, TypeId};
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{base_name, display, int_at, object_at, receiver, string_at};

/// `System.Object`: the four members every type inherits.
pub(crate) fn object<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        ".ctor" => ClrValue::Null,
        "ToString" => {
            let text = match &receiver(vm, args)? {
                ClrValue::ObjectRef(id) => {
                    super::intrinsic_text(vm, *id).unwrap_or_else(|| "<object>".to_owned())
                }
                other => display(vm, other),
            };
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "GetHashCode" => ClrValue::I4(match receiver(vm, args)? {
            ClrValue::ObjectRef(id) => id.raw() as i32,
            other => other.as_i4().unwrap_or(0),
        }),
        "Equals" => ClrValue::Bool(equals(vm, args)),
        "ReferenceEquals" => ClrValue::Bool(match (args.first(), args.get(1)) {
            (Some(ClrValue::ObjectRef(a)), Some(ClrValue::ObjectRef(b))) => a == b,
            (Some(ClrValue::Null), Some(ClrValue::Null)) => true,
            _ => false,
        }),
        "GetType" => {
            let type_id = match receiver(vm, args)? {
                ClrValue::ObjectRef(id) => Some(vm.object_type_id(id)?),
                ClrValue::Struct { type_id, .. } => Some(type_id),
                ClrValue::TypeHandle(id) => Some(id),
                _ => None,
            };
            match type_id {
                Some(type_id) => {
                    ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TypeObject(type_id)))
                }
                None => ClrValue::Null,
            }
        }
        "MemberwiseClone" => match args.first().and_then(ClrValue::as_object) {
            Some(id) => {
                let object = vm.heap().get(id)?.clone();
                ClrValue::ObjectRef(vm.heap_mut().allocate(object))
            }
            None => ClrValue::Null,
        },
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `Equals` with the CLI's string-content exception.
fn equals<H: HostBridge>(vm: &mut ClrVm<H>, args: &[ClrValue]) -> bool {
    match (args.first(), args.get(1)) {
        (Some(ClrValue::ObjectRef(a)), Some(ClrValue::ObjectRef(b))) => {
            match (vm.string_value(*a), vm.string_value(*b)) {
                (Some(left), Some(right)) => left == right,
                _ => a == b,
            }
        }
        (Some(ClrValue::Null), Some(ClrValue::Null)) => true,
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// `System.Type` members.
pub(crate) fn type_object<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let method = site.method.as_str();
    // Statics first: `typeof(T)` and `GetTypeFromHandle`.
    match method {
        "GetTypeFromHandle" => {
            let type_id = match args.first() {
                Some(ClrValue::TypeHandle(id)) => Some(*id),
                Some(ClrValue::ObjectRef(id)) => match vm.heap().try_get(*id) {
                    Some(ClrObject::TypeObject(id)) => Some(*id),
                    _ => None,
                },
                _ => None,
            };
            return Ok(Some(match type_id {
                Some(type_id) => {
                    ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TypeObject(type_id)))
                }
                None => ClrValue::Null,
            }));
        }
        "GetType" if args.len() == 1 => {
            let name = string_at(vm, args, 0).unwrap_or_default();
            let type_id = vm.type_id_by_name(&name);
            return Ok(Some(ClrValue::ObjectRef(
                vm.heap_mut().allocate(ClrObject::TypeObject(type_id)),
            )));
        }
        _ => {}
    }

    let Some(type_id) = type_subject(vm, args.first()) else {
        return Ok(Some(ClrValue::Null));
    };
    let name = vm
        .types
        .name_of(type_id)
        .map_or_else(String::new, str::to_owned);
    let value = match method {
        "get_Name" => ClrValue::ObjectRef(vm.allocate_string(simple_type_name(&name))),
        "get_FullName" | "get_AssemblyQualifiedName" | "ToString" => {
            ClrValue::ObjectRef(vm.allocate_string(name.clone()))
        }
        "get_Namespace" => {
            let namespace = match simple_type_name(&name).len() {
                length if length < name.len() => name[..name.len() - length - 1].to_owned(),
                _ => String::new(),
            };
            ClrValue::ObjectRef(vm.allocate_string(namespace))
        }
        "get_IsValueType" => ClrValue::Bool(
            vm.type_info(type_id)
                .map(|info| info.kind.is_value())
                .unwrap_or(false),
        ),
        "get_IsEnum" => ClrValue::Bool(
            vm.type_info(type_id)
                .map(|info| info.kind == crate::typesystem::TypeKind::Enum)
                .unwrap_or(false),
        ),
        "get_IsInterface" => ClrValue::Bool(
            vm.type_info(type_id)
                .map(|info| info.kind == crate::typesystem::TypeKind::Interface)
                .unwrap_or(false),
        ),
        "get_IsClass" => ClrValue::Bool(
            vm.type_info(type_id)
                .map(|info| info.kind == crate::typesystem::TypeKind::Class)
                .unwrap_or(false),
        ),
        "get_IsPrimitive" => ClrValue::Bool(super::is_primitive(&name)),
        "get_IsArray" => ClrValue::Bool(
            vm.type_info(type_id)
                .map(|info| info.kind == crate::typesystem::TypeKind::Array)
                .unwrap_or(false),
        ),
        "get_BaseType" => match vm.type_info(type_id).map(|info| info.base) {
            Ok(Some(base)) => {
                ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TypeObject(base)))
            }
            _ => ClrValue::Null,
        },
        "get_IsAssignableFrom" => {
            let other = type_subject(vm, args.get(1));
            match other {
                Some(other) => ClrValue::Bool(vm.is_assignable(other, type_id)?),
                None => ClrValue::Bool(false),
            }
        }
        "IsAssignableTo" | "IsInstanceOfType" => {
            let other = type_subject(vm, args.get(1));
            match other {
                Some(other) => ClrValue::Bool(vm.is_assignable(type_id, other)?),
                None => ClrValue::Bool(false),
            }
        }
        "Equals" => ClrValue::Bool(
            args.get(1)
                .and_then(|value| type_subject(vm, Some(value)))
                .map(|value| value == type_id)
                .unwrap_or(false),
        ),
        "GetHashCode" => ClrValue::I4(type_id.index() as i32),
        "get_TypeHandle" => ClrValue::TypeHandle(type_id),
        "GetConstructor" | "GetMethod" | "GetProperty" | "GetField" | "InvokeMember" => {
            ClrValue::Null
        }
        "GetMethods"
        | "GetProperties"
        | "GetFields"
        | "GetConstructors"
        | "GetInterfaces"
        | "GetCustomAttributes" => {
            let element = vm.type_id_by_name("System.Object");
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array {
                element,
                items: Vec::new(),
            }))
        }
        "GetElementType" => match vm.type_info(type_id).map(|info| info.element_type()) {
            Ok(Some(element)) => {
                let element = vm.type_id_of(&element);
                ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TypeObject(element)))
            }
            _ => ClrValue::Null,
        },
        "get_IsGenericType" => ClrValue::Bool(name.contains('<')),
        "GetGenericArguments" => {
            let args = vm
                .type_info(type_id)
                .map(|info| info.args.clone())
                .unwrap_or_default();
            let element = vm.type_id_by_name("System.Type");
            let items: Vec<ClrValue> = args
                .into_iter()
                .map(|arg| ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TypeObject(arg))))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// The type a `Type`-ish value names: a type object, a handle, or a boxed value.
fn type_subject<H: HostBridge>(vm: &mut ClrVm<H>, value: Option<&ClrValue>) -> Option<TypeId> {
    match value? {
        ClrValue::TypeHandle(id) => Some(*id),
        ClrValue::ObjectRef(id) => match vm.heap().try_get(*id) {
            Some(ClrObject::TypeObject(id)) => Some(*id),
            Some(ClrObject::Boxed { type_id, .. }) => Some(*type_id),
            _ => {
                let type_id = vm.object_type_id(*id).ok()?;
                Some(type_id)
            }
        },
        ClrValue::Struct { type_id, .. } => Some(*type_id),
        _ => None,
    }
}

/// A type's name without its namespace.
fn simple_type_name(name: &str) -> String {
    match name.rfind('.') {
        Some(index) => name[index + 1..].to_owned(),
        None => name.to_owned(),
    }
}

/// `System.Activator`.
pub(crate) fn activator<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let type_id = type_subject(vm, args.first());
    let value = match site.method.as_str() {
        "CreateInstance" => match type_id {
            Some(type_id) => {
                let info = vm.type_info(type_id)?;
                if info.kind.is_value() {
                    let default = vm.default_value_of_id(type_id)?;
                    let id = vm.box_value_as(type_id, default);
                    ClrValue::ObjectRef(id)
                } else {
                    let id = vm.allocate_instance(type_id)?;
                    ClrValue::ObjectRef(id)
                }
            }
            None => ClrValue::Null,
        },
        "CreateInstanceFrom" | "CreateInstanceByName" => {
            let name = string_at(vm, args, 0).unwrap_or_default();
            let type_id = vm.type_id_by_name(&name);
            let id = vm.allocate_instance(type_id)?;
            ClrValue::ObjectRef(id)
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Runtime.CompilerServices.RuntimeHelpers`.
pub(crate) fn runtime_helpers<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "InitializeArray" => {
            let Some(array) = object_at(args, 0) else {
                return Ok(Some(ClrValue::Null));
            };
            let (module, field) = match args.get(1) {
                Some(ClrValue::FieldHandle { module, field }) => {
                    (usize::try_from(*module).unwrap_or(usize::MAX), *field)
                }
                _ => (usize::MAX, 0),
            };
            if module != usize::MAX {
                crate::statics::seed_from_field(vm, array, module, field)?;
            }
            ClrValue::Null
        }
        "GetHashCode" => ClrValue::I4(match args.first().and_then(ClrValue::as_object) {
            Some(id) => id.raw() as i32,
            None => 0,
        }),
        "RunClassConstructor" => {
            if let Some(type_id) = type_subject(vm, args.first()) {
                vm.ensure_type_initialized(Some(type_id))
                    .map_err(crate::vm::control_to_error)?;
            }
            ClrValue::Null
        }
        "GetUninitializedObject" => match type_subject(vm, args.first()) {
            Some(type_id) => ClrValue::ObjectRef(vm.allocate_instance(type_id)?),
            None => ClrValue::Null,
        },
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.GC`.
pub(crate) fn gc<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    _args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Collect" => {
            let _ = vm.collect_garbage();
            ClrValue::Null
        }
        "GetTotalMemory" | "GetGeneration" => ClrValue::I8(0),
        "WaitForPendingFinalizers" | "SuppressFinalize" | "KeepAlive" | "ReRegisterForFinalize" => {
            ClrValue::Null
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Delegate` / `System.MulticastDelegate` statics.
pub(crate) fn delegate<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Combine" | "CombineImpl" => {
            let left = object_at(args, 0);
            let right = object_at(args, 1);
            match vm.combine_delegates(left, right)? {
                Some(id) => ClrValue::ObjectRef(id),
                None => ClrValue::Null,
            }
        }
        "Remove" | "RemoveImpl" => {
            let left = object_at(args, 0);
            let right = object_at(args, 1);
            match vm.remove_delegate(left, right)? {
                Some(id) => ClrValue::ObjectRef(id),
                None => ClrValue::Null,
            }
        }
        "get_HasSingleTarget" | "Equals" | "op_Equality" => ClrValue::Bool(equals(vm, args)),
        "op_Inequality" => ClrValue::Bool(!equals(vm, args)),
        "GetInvocationList" => {
            let element = vm.type_id_by_name("System.Delegate");
            let mut items = Vec::new();
            if let Some(id) = object_at(args, 0) {
                for entry in vm.delegate_entries(id)? {
                    let type_id = vm
                        .heap()
                        .get(id)
                        .ok()
                        .and_then(ClrObject::type_id)
                        .unwrap_or(element);
                    let single = vm.create_delegate(type_id, entry.target, entry.method)?;
                    items.push(ClrValue::ObjectRef(single));
                }
            }
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "DynamicInvoke" => {
            let Some(id) = object_at(args, 0) else {
                return Ok(Some(ClrValue::Null));
            };
            let arguments = match object_at(args, 1) {
                Some(array) => vm
                    .heap()
                    .get(array)?
                    .elements()
                    .map(<[ClrValue]>::to_vec)
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            vm.invoke_delegate(id, &arguments)?
        }
        "get_Target" => {
            let target = object_at(args, 0)
                .and_then(|id| vm.delegate_entries(id).ok())
                .and_then(|entries| entries.first().and_then(|entry| entry.target));
            match target {
                Some(id) => ClrValue::ObjectRef(id),
                None => ClrValue::Null,
            }
        }
        "get_Method" => ClrValue::Null,
        "GetHashCode" => ClrValue::I4(match object_at(args, 0) {
            Some(id) => id.raw() as i32,
            None => 0,
        }),
        "ToString" => ClrValue::ObjectRef(match object_at(args, 0) {
            Some(id) => {
                let text = super::intrinsic_text(vm, id).unwrap_or_default();
                vm.allocate_string(text)
            }
            None => vm.allocate_string(String::new()),
        }),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Tuple` / `System.ValueTuple` statics.
pub(crate) fn tuple<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Create" => {
            let arity = args.len();
            let type_name = format!("System.Tuple`{arity}");
            let base = vm.type_id_by_name(&type_name);
            let args_clr: Vec<crate::types::ClrType> = args
                .iter()
                .map(|argument| type_of_value(vm, argument))
                .collect();
            let type_id = vm.type_id_of(&crate::types::ClrType::GenericInst {
                base: Box::new(
                    vm.clr_type_of(base)
                        .unwrap_or(crate::types::ClrType::Class(type_name)),
                ),
                args: args_clr,
            });
            let fields: Vec<ClrValue> = args.to_vec();
            if vm
                .type_info(type_id)
                .map(|info| info.kind.is_value())
                .unwrap_or(false)
            {
                ClrValue::Struct { type_id, fields }
            } else {
                ClrValue::ObjectRef(
                    vm.heap_mut()
                        .allocate(ClrObject::Instance { type_id, fields }),
                )
            }
        }
        "ToString" => {
            let mut text = String::from("(");
            let mut first = true;
            if let Some(id) = object_at(args, 0)
                && let Some(fields) = vm.heap().try_get(id).and_then(ClrObject::fields)
            {
                let fields = fields.to_vec();
                for field in fields {
                    if !first {
                        text.push_str(", ");
                    }
                    first = false;
                    text.push_str(&display(vm, &field));
                }
            }
            text.push(')');
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "get_Item1" | "get_Item2" | "get_Item3" | "get_Item4" | "get_Item5" => {
            let index = usize::try_from(int_at(&[ClrValue::I4(0)], 0)).unwrap_or(0);
            let _ = index;
            let position = match site.method.as_str() {
                "get_Item1" => 0,
                "get_Item2" => 1,
                "get_Item3" => 2,
                "get_Item4" => 3,
                _ => 4,
            };
            match args.first() {
                Some(ClrValue::Struct { fields, .. }) => {
                    fields.get(position).cloned().unwrap_or(ClrValue::Null)
                }
                Some(ClrValue::ObjectRef(id)) => vm
                    .heap()
                    .try_get(*id)
                    .and_then(ClrObject::fields)
                    .and_then(|fields| fields.get(position).cloned())
                    .unwrap_or(ClrValue::Null),
                Some(ClrValue::ManagedPtr(handle)) => match vm.read_address(*handle)? {
                    ClrValue::Struct { fields, .. } => {
                        fields.get(position).cloned().unwrap_or(ClrValue::Null)
                    }
                    _ => ClrValue::Null,
                },
                _ => ClrValue::Null,
            }
        }
        "Equals" => ClrValue::Bool(equals(vm, args)),
        "GetHashCode" => ClrValue::I4(match object_at(args, 0) {
            Some(id) => id.raw() as i32,
            None => 0,
        }),
        _ => return Ok(None),
    };
    let _ = base_name(&site.type_name);
    Ok(Some(value))
}

/// A value's `ClrType`, for building a `Tuple<...>` instantiation.
fn type_of_value<H: HostBridge>(vm: &mut ClrVm<H>, value: &ClrValue) -> crate::types::ClrType {
    match value {
        ClrValue::ObjectRef(id) => match vm.object_type_id(*id) {
            Ok(type_id) => vm
                .clr_type_of(type_id)
                .unwrap_or(crate::types::ClrType::Object),
            Err(_) => crate::types::ClrType::Object,
        },
        ClrValue::I4(_) => crate::types::ClrType::I4,
        ClrValue::I8(_) => crate::types::ClrType::I8,
        ClrValue::R4(_) => crate::types::ClrType::R4,
        ClrValue::R8(_) => crate::types::ClrType::R8,
        ClrValue::Bool(_) => crate::types::ClrType::Boolean,
        ClrValue::Char(_) => crate::types::ClrType::Char,
        ClrValue::Struct { type_id, .. } => vm
            .clr_type_of(*type_id)
            .unwrap_or(crate::types::ClrType::Object),
        _ => crate::types::ClrType::Object,
    }
}
