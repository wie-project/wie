//! Built-in `mscorlib` / `System` intrinsics.
//!
//! A real CLR ships `mscorlib` (or `System.Private.CoreLib`) as an assembly and
//! implements these methods in managed or runtime-provided code. A guest .NET
//! assembly still calls them by name through `MemberRef` rows, so the VM answers
//! the surface here — `System.Object`, `String`, `StringBuilder`, `Encoding`,
//! `Array`, `Buffer`, `Math`, `Convert`, `BitConverter`, `Console`,
//! `Environment`, `System.IO`, the generic collections, `RuntimeHelpers`,
//! `System.Threading`, `Delegate`, `Type`, `Activator`, `Nullable<T>`, the
//! tuples, the exception hierarchy, and `Marshal`.
//!
//! # Two rules every handler follows
//!
//! * **Return `Ok(None)` for a member it does not know.** The caller turns that
//!   into a `NotFound` error naming the type and method — a missing intrinsic
//!   must say so rather than guess a default.
//! * **Throw managed exceptions through [`ClrVm::raise_guest`]**, not
//!   `ClrError`. A guest can catch `FormatException`; it cannot catch "the host
//!   did not implement this".

use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcId};
use crate::types::{ClrValue, TypeId};
use crate::vm::{CallSite, ClrVm, HostBridge};

pub(crate) mod arrays;
pub(crate) mod exceptions;
pub(crate) mod io;
pub(crate) mod numbers;
pub(crate) mod objects;
pub(crate) mod strings;
pub(crate) mod system;
pub(crate) mod threading;

/// Dispatch a `System.*` (or `mscorlib`) call to its intrinsic implementation.
pub(crate) fn dispatch<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    // A delegate's `Invoke` is a call into its invocation list, not a member
    // lookup: it has to run before the type-name switch.
    if vm.is_delegate_invoke(site) {
        let Some(id) = args.first().and_then(ClrValue::as_object) else {
            vm.raise_guest("System.NullReferenceException", "delegate is null");
            return Ok(Some(ClrValue::Null));
        };
        let rest: Vec<ClrValue> = args.iter().skip(1).cloned().collect();
        return vm.invoke_delegate(id, &rest).map(Some);
    }
    if let Some(value) = dispatch_typed(vm, &site.type_name, site, args)? {
        return Ok(Some(value));
    }
    // Retry on the receiver's runtime type: a `constrained.` call or an
    // interface method arrives here with the *interface* as the declaring type
    // (`IDisposable::Dispose`), and the object that implements it is the one
    // with an answer.
    let runtime = match args.first() {
        Some(ClrValue::ObjectRef(id)) => vm.object_type_name(*id).ok(),
        Some(ClrValue::Struct { type_id, .. }) => vm.types.name_of(*type_id).map(str::to_owned),
        _ => None,
    };
    if let Some(runtime) = runtime
        && runtime != site.type_name
        && let Some(value) = dispatch_typed(vm, &runtime, site, args)?
    {
        return Ok(Some(value));
    }
    fallback(vm, site, args)
}

/// The members every type answers, whatever its declaration.
///
/// `Dispose`, `GetHashCode`, `Equals` and `ToString` reach here when a guest
/// type implements them against a base this crate has no metadata for; the
/// `object` semantics are always a defensible answer, and a `null` where the
/// signature says `void` is right for the disposal pattern.
fn fallback<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Dispose" | "Close" | "Finalize" | "Flush" => ClrValue::Null,
        "GetHashCode" => ClrValue::I4(match args.first().and_then(ClrValue::as_object) {
            Some(id) => id.raw() as i32,
            None => 0,
        }),
        "Equals" => ClrValue::Bool(match (args.first(), args.get(1)) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        }),
        "ToString" => {
            let receiver = receiver(vm, args)?;
            let text = display(vm, &receiver);
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// Dispatch on one type name.
fn dispatch_typed<H: HostBridge>(
    vm: &mut ClrVm<H>,
    type_name: &str,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let base = base_name(type_name);
    let handled = match base {
        "System.Object" => objects::object(vm, site, args)?,
        "System.String" => strings::string(vm, site, args)?,
        "System.Text.StringBuilder" => strings::string_builder(vm, site, args)?,
        "System.Text.Encoding"
        | "System.Text.UTF8Encoding"
        | "System.Text.UnicodeEncoding"
        | "System.Text.ASCIIEncoding"
        | "System.Text.UTF32Encoding" => strings::encoding(vm, site, args)?,
        "System.Array" => arrays::array(vm, site, args)?,
        // A collection's enumerator is a nested struct type: `List`1+Enumerator`.
        name if name.ends_with("+Enumerator") || name.ends_with("Enumerator") => {
            arrays::collection(vm, site, args)?
        }
        "System.Buffer" => arrays::buffer(vm, site, args)?,
        "System.Collections.Generic.List`1"
        | "System.Collections.Generic.Queue`1"
        | "System.Collections.Generic.Stack`1"
        | "System.Collections.Generic.HashSet`1"
        | "System.Collections.Generic.Dictionary`2"
        | "System.Collections.Generic.KeyValuePair`2"
        | "System.Collections.Generic.LinkedList`1" => arrays::collection(vm, site, args)?,
        "System.Math" | "System.MathF" => numbers::math(vm, site, args)?,
        "System.Convert" => numbers::convert(vm, site, args)?,
        "System.BitConverter" => numbers::bit_converter(vm, site, args)?,
        "System.Enum" => numbers::enumeration(vm, site, args)?,
        "System.Nullable`1" | "System.Nullable" => numbers::nullable(vm, site, args)?,
        "System.Tuple" => objects::tuple(vm, site, args)?,
        "System.ValueTuple" => objects::tuple(vm, site, args)?,
        "System.Console" => system::console(vm, site, args)?,
        "System.Environment" => system::environment(vm, site, args)?,
        "System.Threading.Thread" => threading::thread(vm, site, args)?,
        "System.Threading.Monitor" => threading::monitor(vm, site, args)?,
        "System.Threading.Interlocked" => threading::interlocked(vm, site, args)?,
        "System.Threading.ThreadPool" | "System.Threading.Tasks.Task" => {
            threading::tasks(vm, site, args)?
        }
        "System.Type" => objects::type_object(vm, site, args)?,
        "System.Activator" => objects::activator(vm, site, args)?,
        "System.Runtime.CompilerServices.RuntimeHelpers" => {
            objects::runtime_helpers(vm, site, args)?
        }
        "System.GC" => objects::gc(vm, site, args)?,
        "System.MemoryExtensions" => None,
        "System.Delegate" | "System.MulticastDelegate" => objects::delegate(vm, site, args)?,
        "System.Runtime.InteropServices.Marshal" => system::marshal(vm, site, args)?,
        "System.IO.Path" => io::path(vm, site, args)?,
        "System.IO.File" | "System.IO.FileInfo" => io::file(vm, site, args)?,
        "System.IO.Directory" | "System.IO.DirectoryInfo" => io::directory(vm, site, args)?,
        "System.IO.MemoryStream"
        | "System.IO.Stream"
        | "System.IO.FileStream"
        | "System.IO.BinaryReader"
        | "System.IO.BinaryWriter" => io::stream(vm, site, args)?,
        "System.IO.StreamReader" | "System.IO.TextReader" | "System.IO.StringReader" => {
            io::reader(vm, site, args)?
        }
        "System.IO.StreamWriter" | "System.IO.TextWriter" | "System.IO.StringWriter" => {
            io::writer(vm, site, args)?
        }
        _ if base.ends_with("Exception") => exceptions::exception(vm, site, args)?,
        _ if is_primitive(base) => numbers::primitive(vm, site, args)?,
        _ => None,
    };
    Ok(handled)
}

/// Run the constructor of an intrinsic type, allocating its object.
///
/// Returns `None` when the type is not intrinsic, so the VM can allocate it from
/// its own `TypeDef` metadata instead.
pub(crate) fn construct<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<GcId>> {
    if let Some(type_id) = site.type_id
        && vm.is_delegate_type(type_id)
    {
        let target = args.first().and_then(ClrValue::as_object);
        let method = args
            .get(1)
            .and_then(method_pointer)
            .ok_or_else(|| ClrError::type_error("a delegate constructor needs a method pointer"))?;
        return vm.create_delegate(type_id, target, method).map(Some);
    }
    let base = base_name(&site.type_name);
    let id = match base {
        "System.String" => {
            let text = string_from_arguments(vm, args)?;
            vm.allocate_string(text)
        }
        "System.Text.StringBuilder" => {
            let initial = args
                .first()
                .and_then(ClrValue::as_object)
                .and_then(|id| vm.string_value(id))
                .unwrap_or_default()
                .to_owned();
            vm.heap_mut().allocate(ClrObject::StringBuilder(initial))
        }
        "System.IO.MemoryStream" => vm.heap_mut().allocate(ClrObject::Buffer {
            bytes: Vec::new(),
            position: 0,
        }),
        "System.IO.StreamReader" | "System.IO.TextReader" => {
            let path = args
                .first()
                .and_then(ClrValue::as_object)
                .and_then(|id| vm.string_value(id))
                .unwrap_or_default()
                .to_owned();
            let text = vm
                .host_mut()
                .read_file(&path)
                .map_or_else(String::new, |bytes| {
                    String::from_utf8_lossy(&bytes).into_owned()
                });
            vm.heap_mut().allocate(ClrObject::TextReader {
                path,
                text,
                position: 0,
            })
        }
        "System.IO.StreamWriter" | "System.IO.TextWriter" => {
            let path = args
                .first()
                .and_then(ClrValue::as_object)
                .and_then(|id| vm.string_value(id))
                .unwrap_or_default()
                .to_owned();
            vm.heap_mut().allocate(ClrObject::TextWriter {
                path,
                text: String::new(),
            })
        }
        "System.Collections.Generic.List`1"
        | "System.Collections.Generic.Queue`1"
        | "System.Collections.Generic.Stack`1"
        | "System.Collections.Generic.LinkedList`1" => {
            let type_id = site
                .type_id
                .unwrap_or_else(|| vm.type_id_for(&site.type_name));
            vm.heap_mut().allocate(ClrObject::Sequence {
                type_id,
                items: Vec::new(),
            })
        }
        "System.Collections.Generic.HashSet`1" => {
            let type_id = site
                .type_id
                .unwrap_or_else(|| vm.type_id_for(&site.type_name));
            vm.heap_mut().allocate(ClrObject::Set {
                type_id,
                items: Vec::new(),
            })
        }
        "System.Collections.Generic.Dictionary`2" => {
            let type_id = site
                .type_id
                .unwrap_or_else(|| vm.type_id_for(&site.type_name));
            vm.heap_mut().allocate(ClrObject::Map {
                type_id,
                entries: Vec::new(),
            })
        }
        "System.Object" => {
            let type_id = vm.type_id_for(&site.type_name);
            vm.heap_mut().allocate(ClrObject::Instance {
                type_id,
                fields: Vec::new(),
            })
        }
        _ if base.ends_with("Exception") => exceptions::construct(vm, site, args),
        _ => return Ok(None),
    };
    Ok(Some(id))
}

// ── shared helpers ───────────────────────────────────────────────────────────

/// A type name without its generic-argument suffix.
pub(crate) fn base_name(name: &str) -> &str {
    match name.find('<') {
        Some(index) => &name[..index],
        None => name,
    }
}

/// Whether a name is a primitive the runtime models inline.
pub(crate) fn is_primitive(name: &str) -> bool {
    matches!(
        name,
        "System.Boolean"
            | "System.Char"
            | "System.SByte"
            | "System.Byte"
            | "System.Int16"
            | "System.UInt16"
            | "System.Int32"
            | "System.UInt32"
            | "System.Int64"
            | "System.UInt64"
            | "System.Single"
            | "System.Double"
            | "System.IntPtr"
            | "System.UIntPtr"
    )
}

/// A function pointer argument as a method handle.
pub(crate) fn method_pointer(value: &ClrValue) -> Option<crate::vm::MethodHandle> {
    match value {
        ClrValue::MethodPtr { module, row } => Some(crate::vm::MethodHandle {
            module: usize::try_from(*module).unwrap_or(usize::MAX),
            row: *row,
        }),
        _ => None,
    }
}

/// The object handle at `index`, when it is one.
pub(crate) fn object_at(args: &[ClrValue], index: usize) -> Option<GcId> {
    args.get(index).and_then(ClrValue::as_object)
}

/// The text of the string argument at `index`.
pub(crate) fn string_at<H: HostBridge>(
    vm: &ClrVm<H>,
    args: &[ClrValue],
    index: usize,
) -> Option<String> {
    object_at(args, index)
        .and_then(|id| vm.string_value(id))
        .map(str::to_owned)
}

/// The integer argument at `index`, defaulting to 0.
pub(crate) fn int_at(args: &[ClrValue], index: usize) -> i64 {
    args.get(index).and_then(ClrValue::as_i8).unwrap_or(0)
}

/// The float argument at `index`, defaulting to 0.
pub(crate) fn float_at(args: &[ClrValue], index: usize) -> f64 {
    args.get(index).and_then(ClrValue::as_f64).unwrap_or(0.0)
}

/// The `bool` argument at `index`, defaulting to false.
pub(crate) fn bool_at(args: &[ClrValue], index: usize) -> bool {
    args.get(index).and_then(ClrValue::as_bool).unwrap_or(false)
}

/// Render a value the way `ToString()` does, invariant culture.
/// A managed pointer argument as the value it points at.
///
/// A value type's own members are invoked on its address (`ldloca` plus `call
/// Int32::ToString()`), so an intrinsic that wants the receiver sees a
/// `ManagedPtr` where a reference type would give the object itself.
pub(crate) fn pointed<H: HostBridge>(vm: &mut ClrVm<H>, value: &ClrValue) -> ClrResult<ClrValue> {
    match value {
        ClrValue::ManagedPtr(handle) => vm.read_address(*handle),
        other => Ok(other.clone()),
    }
}

/// The receiver of an intrinsic, read through a managed pointer.
pub(crate) fn receiver<H: HostBridge>(vm: &mut ClrVm<H>, args: &[ClrValue]) -> ClrResult<ClrValue> {
    match args.first() {
        Some(value) => pointed(vm, value),
        None => Ok(ClrValue::Null),
    }
}

pub(crate) fn display<H: HostBridge>(vm: &mut ClrVm<H>, value: &ClrValue) -> String {
    match value {
        ClrValue::ObjectRef(id) => intrinsic_text(vm, *id).unwrap_or_else(|| "<object>".to_owned()),
        ClrValue::Null => String::new(),
        ClrValue::I4(value) => value.to_string(),
        ClrValue::I8(value) => value.to_string(),
        ClrValue::R4(value) => format_f32(*value),
        ClrValue::R8(value) => format_f64(*value),
        ClrValue::Bool(value) => {
            if *value {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        ClrValue::Char(value) => value.to_string(),
        ClrValue::Struct { type_id, .. } => vm
            .types
            .name_of(*type_id)
            .map_or_else(|| "System.ValueType".to_owned(), str::to_owned),
        ClrValue::ValueType(inner) => display(vm, inner),
        ClrValue::ManagedPtr(_) => "<pointer>".to_owned(),
        ClrValue::MethodPtr { .. } => "<method>".to_owned(),
        ClrValue::TypeHandle(id) => vm
            .types
            .name_of(*id)
            .map_or_else(|| "System.Type".to_owned(), str::to_owned),
        ClrValue::FieldHandle { .. } => "<field>".to_owned(),
        ClrValue::TypedRef { type_id, .. } => vm
            .types
            .name_of(*type_id)
            .map_or_else(|| "<typed-reference>".to_owned(), str::to_owned),
    }
}

/// The `ToString` of a heap object, for `Console.Write`/`String.Concat`.
pub(crate) fn intrinsic_text<H: HostBridge>(vm: &mut ClrVm<H>, id: GcId) -> Option<String> {
    let object = vm.heap().try_get(id)?.clone();
    eprintln!("DBG text kind={} detail={:?}", object.kind_name(), object);
    Some(match object {
        ClrObject::String(text) => text,
        ClrObject::StringBuilder(text) => text,
        ClrObject::Array { items, .. } => format!("System.Array[{}]", items.len()),
        ClrObject::Boxed { value, .. } => display(vm, &value),
        ClrObject::Delegate(delegate) => vm
            .types
            .name_of(delegate.type_id)
            .map_or_else(|| "System.Delegate".to_owned(), str::to_owned),
        ClrObject::TypeObject(type_id) => vm
            .types
            .name_of(type_id)
            .map_or_else(|| "System.Type".to_owned(), str::to_owned),
        ClrObject::Sequence { items, .. } => {
            format!("System.Collections.Generic.List`1[{}]", items.len())
        }
        ClrObject::Set { items, .. } => {
            format!("System.Collections.Generic.HashSet`1[{}]", items.len())
        }
        ClrObject::Map { entries, .. } => {
            format!("System.Collections.Generic.Dictionary`2[{}]", entries.len())
        }
        ClrObject::Buffer { bytes, .. } => format!("System.IO.MemoryStream[{}]", bytes.len()),
        ClrObject::TextWriter { .. } | ClrObject::TextReader { .. } => {
            "System.IO.Stream".to_owned()
        }
        ClrObject::Instance { type_id, fields } => exception_message(vm, type_id, &fields),
    })
}

/// `Exception.ToString()` shape for an exception instance, the type name
/// otherwise.
fn exception_message<H: HostBridge>(
    vm: &mut ClrVm<H>,
    type_id: TypeId,
    fields: &[ClrValue],
) -> String {
    let name = vm
        .types
        .name_of(type_id)
        .map_or_else(|| "System.Object".to_owned(), str::to_owned);
    if !name.ends_with("Exception") {
        return name;
    }
    let message = fields
        .get(crate::exceptions::EXCEPTION_MESSAGE)
        .and_then(ClrValue::as_object)
        .and_then(|id| vm.string_value(id))
        .map(str::to_owned)
        .unwrap_or_default();
    if message.is_empty() {
        name
    } else {
        format!("{name}: {message}")
    }
}

/// Format a `Single` the way `ToString()` does: shortest round-trip form.
pub(crate) fn format_f32(value: f32) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    let text = format!("{value}");
    if text.contains(['.', 'E', 'e']) {
        text
    } else {
        format!("{text}.0")
    }
}

/// Format a `Double` the way `ToString()` does.
pub(crate) fn format_f64(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    let text = format!("{value}");
    if text.contains(['.', 'E', 'e']) {
        text
    } else {
        format!("{text}.0")
    }
}

/// The `String` constructor's result from its arguments.
fn string_from_arguments<H: HostBridge>(vm: &mut ClrVm<H>, args: &[ClrValue]) -> ClrResult<String> {
    match args {
        [] => Ok(String::new()),
        [first, second] => {
            // `.ctor(char, int32)`: a repeated character.
            if let ClrValue::Char(ch) = first {
                let count = second.as_i4().unwrap_or(0).max(0);
                return Ok(std::iter::repeat_n(*ch, usize::try_from(count).unwrap_or(0)).collect());
            }
            // `.ctor(char[])`: the characters of an array.
            if let Some(id) = first.as_object()
                && let Some(items) = vm.heap().try_get(id).and_then(ClrObject::elements)
            {
                let text: String = items
                    .iter()
                    .map(|item| match item {
                        ClrValue::Char(ch) => *ch,
                        other => other
                            .as_i4()
                            .and_then(|code| u32::try_from(code).ok())
                            .and_then(char::from_u32)
                            .unwrap_or('\0'),
                    })
                    .collect();
                return Ok(text);
            }
            Ok(String::new())
        }
        [first] => Ok(match first {
            ClrValue::Char(ch) => ch.to_string(),
            ClrValue::ObjectRef(_) => String::new(),
            other => other
                .as_i4()
                .map(|value| value.to_string())
                .unwrap_or_default(),
        }),
        _ => Err(ClrError::unsupported(
            "String constructor with more than two arguments",
        )),
    }
}
