//! Built-in `mscorlib` / `System` intrinsics.
//!
//! A real CLR ships `mscorlib` (or `System.Private.CoreLib`) as an assembly and
//! implements these methods in managed or runtime-provided code. A guest .NET
//! assembly still calls them by name through `MemberRef` rows, so the VM answers
//! the small, well-known surface here — `System.Object`, `System.String`,
//! `System.Console`, `System.Math`, `System.Array`, `System.Exception`,
//! `System.Environment`, `System.Int32`, and
//! `System.Runtime.InteropServices.Marshal`.
//!
//! Every handler returns `Ok(None)` for a member it does not know, which the
//! caller turns into a `NotFound` error naming the type and method — better than
//! guessing a default.

use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcId};
use crate::types::ClrValue;
use crate::vm::{ClrVm, HostBridge};

/// Dispatch a `System.*` (or `mscorlib`) call to its intrinsic implementation.
pub(crate) fn dispatch<H: HostBridge>(
    vm: &mut ClrVm<H>,
    type_name: &str,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    match type_name {
        "System.Object" => object(vm, method, args),
        "System.String" => string(vm, method, args),
        "System.Console" => console(vm, method, args),
        "System.Math" => math(method, args),
        "System.Array" => array(vm, method, args),
        "System.Exception" | "System.SystemException" => exception(vm, method, args),
        "System.Environment" => environment(vm, method),
        "System.Int32" | "System.Int64" | "System.Int16" | "System.Byte" => {
            integer(vm, type_name, method, args)
        }
        "System.Runtime.InteropServices.Marshal" => marshal(method),
        _ => Ok(None),
    }
}

/// Run the constructor of an intrinsic type, allocating its object.
///
/// Returns `None` when the type is not intrinsic, so the VM can allocate it from
/// its own `TypeDef` metadata instead.
pub(crate) fn construct<H: HostBridge>(
    vm: &mut ClrVm<H>,
    type_name: &str,
    args: &[ClrValue],
) -> ClrResult<Option<GcId>> {
    let id = match type_name {
        "System.String" => vm.allocate_string(string_from_ctor(args)?),
        "System.Object" => {
            let type_id = vm.type_id_for(type_name);
            vm.heap_mut().allocate(ClrObject::Instance {
                type_id,
                fields: Vec::new(),
            })
        }
        name if name.starts_with("System.") && !name.starts_with("System.Reflection") => {
            // An exception (or another framework type) whose first argument is
            // its message: keep the message as field 0 so `get_Message` works.
            let message = args
                .first()
                .and_then(ClrValue::as_object)
                .and_then(|id| vm.string_value(id))
                .unwrap_or_default()
                .to_owned();
            let type_id = vm.type_id_for(type_name);
            let message_id = vm.allocate_string(message);
            vm.heap_mut().allocate(ClrObject::Instance {
                type_id,
                fields: vec![ClrValue::ObjectRef(message_id)],
            })
        }
        _ => return Ok(None),
    };
    // A `String` constructor gets a register for its type as well, so `isinst`
    // and `ToString` can name it.
    vm.type_id_for(type_name);
    Ok(Some(id))
}

fn object<H: HostBridge>(
    vm: &mut ClrVm<H>,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    Ok(match method {
        ".ctor" => Some(ClrValue::Null),
        "ToString" => {
            let text = match args.first().and_then(ClrValue::as_object) {
                Some(id) => vm.object_type_name(id)?,
                None => "System.Object".to_owned(),
            };
            let id = vm.allocate_string(text);
            Some(ClrValue::ObjectRef(id))
        }
        "GetHashCode" => Some(ClrValue::I4(
            match args.first().and_then(ClrValue::as_object) {
                Some(id) => id.raw() as i32,
                None => 0,
            },
        )),
        "Equals" => Some(ClrValue::Bool(equal(vm, args)?)),
        "ReferenceEquals" => Some(ClrValue::Bool(match (args.first(), args.get(1)) {
            (Some(a), Some(b)) => a.as_object().is_some() && a.as_object() == b.as_object(),
            _ => false,
        })),
        "GetType" => Some(ClrValue::Null),
        _ => None,
    })
}

fn string<H: HostBridge>(
    vm: &mut ClrVm<H>,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let first = args.first().and_then(ClrValue::as_object);
    Ok(match method {
        ".ctor" => {
            let id = vm.allocate_string(string_from_ctor(args)?);
            Some(ClrValue::ObjectRef(id))
        }
        "get_Length" | "get_LengthUtf16" => {
            let length = first
                .and_then(|id| vm.string_value(id))
                .map(|text| text.chars().count())
                .unwrap_or(0);
            Some(ClrValue::I4(i32::try_from(length).unwrap_or(i32::MAX)))
        }
        "get_Chars" => {
            let text = first
                .and_then(|id| vm.string_value(id))
                .unwrap_or("")
                .to_owned();
            let index = args.get(1).and_then(ClrValue::as_i4).unwrap_or(0);
            let ch = usize::try_from(index)
                .ok()
                .and_then(|index| text.chars().nth(index))
                .unwrap_or('\0');
            Some(ClrValue::Char(ch))
        }
        "ToString" => Some(ClrValue::ObjectRef(match first {
            Some(id) => id,
            None => vm.allocate_string(String::new()),
        })),
        "Concat" => {
            let mut text = String::new();
            for arg in args {
                text.push_str(&display(vm, arg));
            }
            let id = vm.allocate_string(text);
            Some(ClrValue::ObjectRef(id))
        }
        "Substring" => {
            let text = first
                .and_then(|id| vm.string_value(id))
                .unwrap_or("")
                .to_owned();
            let start = args.get(1).and_then(ClrValue::as_i4).unwrap_or(0);
            let length = args.get(2).and_then(ClrValue::as_i4);
            let slice: String = match (usize::try_from(start), length) {
                (Ok(start), Some(length)) => text
                    .chars()
                    .skip(start)
                    .take(usize::try_from(length).unwrap_or(0))
                    .collect(),
                (Ok(start), None) => text.chars().skip(start).collect(),
                _ => String::new(),
            };
            let id = vm.allocate_string(slice);
            Some(ClrValue::ObjectRef(id))
        }
        "Equals" | "op_Equality" => Some(ClrValue::Bool(equal(vm, args)?)),
        "op_Inequality" => Some(ClrValue::Bool(!equal(vm, args)?)),
        "IsNullOrEmpty" => Some(ClrValue::Bool(
            first
                .and_then(|id| vm.string_value(id))
                .is_none_or(str::is_empty),
        )),
        _ => None,
    })
}

fn console<H: HostBridge>(
    vm: &mut ClrVm<H>,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let text = args.first().map(|arg| display(vm, arg)).unwrap_or_default();
    match method {
        "Write" => {
            vm.host_mut().write_console(&text);
            Ok(Some(ClrValue::Null))
        }
        "WriteLine" => {
            let mut line = text;
            line.push('\n');
            vm.host_mut().write_console(&line);
            Ok(Some(ClrValue::Null))
        }
        _ => Ok(None),
    }
}

fn math(method: &str, args: &[ClrValue]) -> ClrResult<Option<ClrValue>> {
    let a = args.first().and_then(ClrValue::as_f64).unwrap_or(0.0);
    let b = args.get(1).and_then(ClrValue::as_f64).unwrap_or(0.0);
    let integral = args.iter().all(|arg| {
        matches!(
            arg,
            ClrValue::I4(_) | ClrValue::I8(_) | ClrValue::Bool(_) | ClrValue::Char(_)
        )
    });
    Ok(match method {
        "Abs" => Some(if integral {
            match args.first() {
                Some(ClrValue::I8(value)) => ClrValue::I8(value.wrapping_abs()),
                other => ClrValue::I4(
                    i32::try_from(other.and_then(ClrValue::as_i8).unwrap_or(0))
                        .unwrap_or(0)
                        .wrapping_abs(),
                ),
            }
        } else {
            ClrValue::R8(a.abs())
        }),
        "Max" => Some(if integral {
            ClrValue::I4(i32::try_from(a.max(b) as i64).unwrap_or(0))
        } else {
            ClrValue::R8(a.max(b))
        }),
        "Min" => Some(if integral {
            ClrValue::I4(i32::try_from(a.min(b) as i64).unwrap_or(0))
        } else {
            ClrValue::R8(a.min(b))
        }),
        "Sqrt" => Some(ClrValue::R8(a.sqrt())),
        "Pow" => Some(ClrValue::R8(a.powf(b))),
        "Sign" => Some(ClrValue::I4(if a > 0.0 {
            1
        } else if a < 0.0 {
            -1
        } else {
            0
        })),
        _ => None,
    })
}

fn array<H: HostBridge>(
    vm: &ClrVm<H>,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let array = args.first().and_then(ClrValue::as_object);
    Ok(match method {
        "get_Length" | "get_LongLength" | "GetLength" => {
            let length = array
                .and_then(|id| vm.heap().try_get(id))
                .and_then(ClrObject::elements)
                .map_or(0, <[ClrValue]>::len);
            Some(ClrValue::I4(i32::try_from(length).unwrap_or(i32::MAX)))
        }
        _ => None,
    })
}

fn exception<H: HostBridge>(
    vm: &mut ClrVm<H>,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let message = args
        .first()
        .and_then(ClrValue::as_object)
        .and_then(|id| vm.string_value(id))
        .unwrap_or_default()
        .to_owned();
    Ok(match method {
        ".ctor" => {
            let id = vm.allocate_string(message);
            Some(ClrValue::ObjectRef(id))
        }
        "get_Message" | "get_Source" | "ToString" => {
            let id = vm.allocate_string(message);
            Some(ClrValue::ObjectRef(id))
        }
        "GetType" => Some(ClrValue::Null),
        _ => None,
    })
}

fn environment<H: HostBridge>(vm: &mut ClrVm<H>, method: &str) -> ClrResult<Option<ClrValue>> {
    Ok(match method {
        "get_NewLine" => {
            let id = vm.allocate_string("\r\n");
            Some(ClrValue::ObjectRef(id))
        }
        "get_TickCount" => Some(ClrValue::I4(0)),
        _ => None,
    })
}

fn integer<H: HostBridge>(
    vm: &mut ClrVm<H>,
    type_name: &str,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    Ok(match method {
        "ToString" => {
            let text = match type_name {
                "System.Int64" => args
                    .first()
                    .and_then(ClrValue::as_i8)
                    .unwrap_or(0)
                    .to_string(),
                _ => args
                    .first()
                    .and_then(ClrValue::as_i8)
                    .unwrap_or(0)
                    .to_string(),
            };
            let id = vm.allocate_string(text);
            Some(ClrValue::ObjectRef(id))
        }
        "Equals" => Some(ClrValue::Bool(
            args.first().and_then(ClrValue::as_i8) == args.get(1).and_then(ClrValue::as_i8),
        )),
        _ => None,
    })
}

fn marshal(method: &str) -> ClrResult<Option<ClrValue>> {
    Ok(match method {
        "AllocHGlobal" => Some(ClrValue::I8(0)),
        "FreeHGlobal" => Some(ClrValue::Null),
        "SizeOf" => Some(ClrValue::I4(8)),
        _ => None,
    })
}

/// The text of a string value, or a diagnostic rendering of a scalar.
fn display<H: HostBridge>(vm: &ClrVm<H>, value: &ClrValue) -> String {
    match value {
        ClrValue::ObjectRef(id) => vm.string_value(*id).map(str::to_owned).unwrap_or_else(|| {
            vm.heap().try_get(*id).map_or_else(
                || "<object>".to_owned(),
                |object| match object {
                    ClrObject::Array(items) => format!("System.Array[{}]", items.len()),
                    other => format!("System.{}", other.kind_name()),
                },
            )
        }),
        ClrValue::I4(value) => value.to_string(),
        ClrValue::I8(value) => value.to_string(),
        ClrValue::R4(value) => value.to_string(),
        ClrValue::R8(value) => value.to_string(),
        ClrValue::Bool(value) => value.to_string(),
        ClrValue::Char(value) => value.to_string(),
        ClrValue::Null => String::new(),
        other => format!("<{}>", other.type_name()),
    }
}

/// Compare two arguments as strings, matching `String.Equals`/`==` semantics on
/// our object model (string content when both are strings, identity otherwise).
fn equal<H: HostBridge>(vm: &ClrVm<H>, args: &[ClrValue]) -> ClrResult<bool> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(false);
    };
    match (left.as_object(), right.as_object()) {
        (Some(a), Some(b)) => {
            let left_text = vm.string_value(a);
            let right_text = vm.string_value(b);
            Ok(match (left_text, right_text) {
                (Some(left), Some(right)) => left == right,
                _ => a == b,
            })
        }
        (None, None) => Ok(true),
        _ => Ok(left.as_i8().is_some() && left.as_i8() == right.as_i8()),
    }
}

/// Build a string from `System.String::.ctor` arguments.
fn string_from_ctor(args: &[ClrValue]) -> ClrResult<String> {
    match args {
        [] => Ok(String::new()),
        [first] => Ok(match first {
            ClrValue::ObjectRef(_) => String::new(),
            other => other
                .as_i4()
                .map(|value| value.to_string())
                .unwrap_or_default(),
        }),
        [first, second] => {
            // `.ctor(char, int32)`: a repeated character.
            let ch = match first {
                ClrValue::Char(ch) => *ch,
                _ => {
                    return Err(ClrError::type_error(
                        "String::.ctor(char, int32) needs a char first argument",
                    ));
                }
            };
            let count = second.as_i4().unwrap_or(0).max(0);
            Ok(std::iter::repeat_n(ch, usize::try_from(count).unwrap_or(0)).collect())
        }
        _ => Err(ClrError::unsupported(
            "String constructor with more than two arguments",
        )),
    }
}
