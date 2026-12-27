//! The `System.Exception` hierarchy.
//!
//! Every exception object has the same four fields ([`crate::exceptions`]), so a
//! catch clause, `get_Message` and `ToString` work whatever the type — including
//! the dozens of `System.*Exception` types this crate never declares.

use crate::error::ClrResult;
use crate::heap::{ClrObject, GcId};
use crate::types::ClrValue;
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{object_at, string_at};

/// Layout of a `System.Exception` instance.
const MESSAGE: usize = crate::exceptions::EXCEPTION_MESSAGE;
const INNER: usize = crate::exceptions::EXCEPTION_INNER;
const HRESULT: usize = crate::exceptions::EXCEPTION_HRESULT;
const STACK_TRACE: usize = crate::exceptions::EXCEPTION_STACK_TRACE;

/// `System.Exception` and every type that derives from it.
pub(crate) fn exception<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let Some(id) = object_at(args, 0) else {
        return Ok(Some(ClrValue::Null));
    };
    let fields = vm
        .heap()
        .try_get(id)
        .and_then(ClrObject::fields)
        .map(<[ClrValue]>::to_vec)
        .unwrap_or_default();
    let message = fields
        .get(MESSAGE)
        .and_then(ClrValue::as_object)
        .and_then(|id| vm.string_value(id))
        .map(str::to_owned)
        .unwrap_or_default();
    let value = match site.method.as_str() {
        "get_Message" => {
            let id = match fields.get(MESSAGE).and_then(ClrValue::as_object) {
                Some(id) => id,
                None => vm.allocate_string(String::new()),
            };
            ClrValue::ObjectRef(id)
        }
        "get_InnerException" => fields.get(INNER).cloned().unwrap_or(ClrValue::Null),
        "get_HResult" | "get_ErrorCode" => {
            fields.get(HRESULT).cloned().unwrap_or(ClrValue::I4(0))
        }
        "set_HResult" | "set_Source" | "set_HelpLink" | "set_StackTrace" => ClrValue::Null,
        "get_Source" | "get_HelpLink" => ClrValue::ObjectRef(vm.allocate_string(String::new())),
        "get_StackTrace" => fields
            .get(STACK_TRACE)
            .cloned()
            .unwrap_or_else(|| ClrValue::ObjectRef(vm.allocate_string(String::new()))),
        "get_TargetSite" | "get_Data" => ClrValue::Null,
        "ToString" | "GetBaseException" => {
            let type_name = vm.object_type_name(id)?;
            let text = if message.is_empty() {
                type_name
            } else {
                format!("{type_name}: {message}")
            };
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "get_TypeName" => {
            let name = vm.object_type_name(id)?;
            ClrValue::ObjectRef(vm.allocate_string(name))
        }
        "GetType" => {
            let type_id = vm.object_type_id(id)?;
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TypeObject(type_id)))
        }
        "GetHashCode" => ClrValue::I4(id.raw() as i32),
        "Equals" => ClrValue::Bool(object_at(args, 1) == Some(id)),
        _ if site.method.starts_with("get_") => ClrValue::Null,
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// Build an exception object from its constructor's arguments.
pub(crate) fn construct<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> GcId {
    let type_id = site
        .type_id
        .unwrap_or_else(|| vm.type_id_for(&site.type_name));
    let message = match args.first() {
        Some(ClrValue::ObjectRef(id)) if vm.string_value(*id).is_some() => ClrValue::ObjectRef(*id),
        Some(other) => {
            let text = super::display(vm, other);
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        None => ClrValue::ObjectRef(vm.allocate_string(String::new())),
    };
    let inner = match args.get(1) {
        Some(ClrValue::ObjectRef(id)) => ClrValue::ObjectRef(*id),
        _ => ClrValue::Null,
    };
    // A three-argument form takes `(message, innerException, bool)`, and the
    // string overload `(string, string)` takes no inner exception.
    let inner = if string_at(vm, args, 1).is_some() {
        ClrValue::Null
    } else {
        inner
    };
    vm.heap_mut().allocate(ClrObject::Instance {
        type_id,
        fields: vec![
            message,
            inner,
            ClrValue::I4(-2_147_024_676),
            ClrValue::Null,
        ],
    })
}
