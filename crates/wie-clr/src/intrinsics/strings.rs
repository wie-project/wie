//! `System.String`, `System.Text.StringBuilder` and `System.Text.Encoding`.

use crate::error::ClrResult;
use crate::heap::{ClrObject, GcId};
use crate::types::ClrValue;
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{display, int_at, object_at, string_at};

/// `System.String` members.
pub(crate) fn string<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    // The static surface first: `Concat` and `IsNullOrEmpty` take strings as
    // arguments and have no receiver.
    match site.method.as_str() {
        "Concat" => {
            let mut text = String::new();
            for argument in args {
                text.push_str(&display(vm, argument));
            }
            return Ok(Some(ClrValue::ObjectRef(vm.allocate_string(text))));
        }
        "Join" => {
            let separator = string_at(vm, args, 0).unwrap_or_default();
            let items: Vec<ClrValue> = object_at(args, 1)
                .and_then(|id| {
                    vm.heap()
                        .try_get(id)
                        .and_then(ClrObject::elements)
                        .map(<[ClrValue]>::to_vec)
                })
                .unwrap_or_default();
            let mut rendered = Vec::with_capacity(items.len());
            for item in items {
                rendered.push(display(vm, &item));
            }
            let text = rendered.join(&separator);
            return Ok(Some(ClrValue::ObjectRef(vm.allocate_string(text))));
        }
        "Format" => {
            let format = string_at(vm, args, 0).unwrap_or_default();
            let text = format_arguments(&format, &args[1..], vm);
            return Ok(Some(ClrValue::ObjectRef(vm.allocate_string(text))));
        }
        "IsNullOrEmpty" => {
            let empty = object_at(args, 0)
                .and_then(|id| vm.string_value(id))
                .is_none_or(str::is_empty);
            return Ok(Some(ClrValue::Bool(empty)));
        }
        "IsNullOrWhiteSpace" => {
            let blank = object_at(args, 0)
                .and_then(|id| vm.string_value(id))
                .is_none_or(|text| text.trim().is_empty());
            return Ok(Some(ClrValue::Bool(blank)));
        }
        "get_Empty" => {
            return Ok(Some(ClrValue::ObjectRef(vm.allocate_string(String::new()))));
        }
        "Equals" | "op_Equality" | "op_Inequality" | "Compare" => {
            let equal = equal(vm, args);
            let value = match site.method.as_str() {
                "op_Inequality" => ClrValue::Bool(!equal),
                "Compare" => ClrValue::I4(i32::from(!equal) * ordering(vm, args)),
                _ => ClrValue::Bool(equal),
            };
            return Ok(Some(value));
        }
        _ => {}
    }
    let Some(id) = object_at(args, 0) else {
        return Ok(Some(empty_or_null(vm, site.method.as_str())));
    };
    let Some(text) = vm.string_value(id).map(str::to_owned) else {
        return Ok(Some(empty_or_null(vm, site.method.as_str())));
    };
    let chars: Vec<char> = text.chars().collect();
    let value = match site.method.as_str() {
        "get_Length" => ClrValue::I4(i32::try_from(chars.len()).unwrap_or(i32::MAX)),
        "get_Chars" => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(usize::MAX);
            match chars.get(index) {
                Some(ch) => ClrValue::Char(*ch),
                None => {
                    vm.raise_guest(
                        "System.IndexOutOfRangeException",
                        "string index is out of range",
                    );
                    ClrValue::Char('\0')
                }
            }
        }
        "ToString" | "Clone" | "Intern" | "Normalize" => ClrValue::ObjectRef(id),
        "Substring" => {
            let start = usize::try_from(int_at(args, 1)).unwrap_or(0);
            let slice: String = match args.get(2) {
                Some(length) => chars
                    .iter()
                    .skip(start)
                    .take(usize::try_from(length.as_i8().unwrap_or(0)).unwrap_or(0))
                    .collect(),
                None => chars.iter().skip(start).collect(),
            };
            ClrValue::ObjectRef(vm.allocate_string(slice))
        }
        "ToUpper" | "ToUpperInvariant" => {
            ClrValue::ObjectRef(vm.allocate_string(text.to_uppercase()))
        }
        "ToLower" | "ToLowerInvariant" => {
            ClrValue::ObjectRef(vm.allocate_string(text.to_lowercase()))
        }
        "Trim" => ClrValue::ObjectRef(vm.allocate_string(text.trim().to_owned())),
        "TrimStart" => ClrValue::ObjectRef(vm.allocate_string(text.trim_start().to_owned())),
        "TrimEnd" => ClrValue::ObjectRef(vm.allocate_string(text.trim_end().to_owned())),
        "Replace" => {
            let from = string_at(vm, args, 1).unwrap_or_default();
            let to = string_at(vm, args, 2).unwrap_or_default();
            let replaced = if from.is_empty() {
                text.clone()
            } else {
                text.replace(&from, &to)
            };
            ClrValue::ObjectRef(vm.allocate_string(replaced))
        }
        "Contains" => ClrValue::Bool(text.contains(&string_at(vm, args, 1).unwrap_or_default())),
        "StartsWith" => {
            ClrValue::Bool(text.starts_with(&string_at(vm, args, 1).unwrap_or_default()))
        }
        "EndsWith" => ClrValue::Bool(text.ends_with(&string_at(vm, args, 1).unwrap_or_default())),
        "IndexOf" | "IndexOfOrdinal" => {
            let needle = string_at(vm, args, 1).unwrap_or_default();
            ClrValue::I4(index_of(&text, &needle))
        }
        "IndexOfAny" => ClrValue::I4(-1),
        "LastIndexOf" => {
            let needle = string_at(vm, args, 1).unwrap_or_default();
            ClrValue::I4(
                text.rfind(&needle)
                    .and_then(|index| i32::try_from(text[..index].chars().count()).ok())
                    .unwrap_or(-1),
            )
        }
        "Equals" => ClrValue::Bool(equal(vm, args)),
        "CompareTo" => ClrValue::I4(match string_at(vm, args, 1) {
            Some(other) => {
                i32::from(text.as_str() > other.as_str())
                    - i32::from(text.as_str() < other.as_str())
            }
            None => 1,
        }),
        "GetHashCode" => ClrValue::I4(string_hash(&text)),
        "Split" => {
            let separators: Vec<String> = match object_at(args, 1) {
                Some(array) => vm
                    .heap()
                    .try_get(array)
                    .and_then(ClrObject::elements)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(ClrValue::as_object)
                            .filter_map(|id| vm.string_value(id))
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                None => vec![" ".to_owned()],
            };
            let pieces: Vec<String> = if separators.is_empty() {
                vec![text.clone()]
            } else {
                let mut pieces = vec![text.clone()];
                for separator in &separators {
                    if separator.is_empty() {
                        continue;
                    }
                    pieces = pieces
                        .into_iter()
                        .flat_map(|piece| {
                            piece
                                .split(separator.as_str())
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                        .collect();
                }
                pieces
            };
            let element = vm.type_id_by_name("System.String");
            let items: Vec<ClrValue> = pieces
                .into_iter()
                .map(|piece| ClrValue::ObjectRef(vm.allocate_string(piece)))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "ToCharArray" => {
            let element = vm.type_id_by_name("System.Char");
            let items: Vec<ClrValue> = chars.iter().map(|ch| ClrValue::Char(*ch)).collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// The value an instance `String` member returns for a `null` receiver.
fn empty_or_null<H: HostBridge>(vm: &mut ClrVm<H>, method: &str) -> ClrValue {
    match method {
        "get_Length" => ClrValue::I4(0),
        "GetHashCode" => ClrValue::I4(0),
        "Equals" => ClrValue::Bool(false),
        "ToString" => ClrValue::ObjectRef(vm.allocate_string(String::new())),
        _ => ClrValue::Null,
    }
}

/// `String.Compare`'s ordering of its two arguments.
fn ordering<H: HostBridge>(vm: &ClrVm<H>, args: &[ClrValue]) -> i32 {
    let left = args
        .first()
        .and_then(ClrValue::as_object)
        .and_then(|id| vm.string_value(id))
        .unwrap_or("");
    let right = args
        .get(1)
        .and_then(ClrValue::as_object)
        .and_then(|id| vm.string_value(id))
        .unwrap_or("");
    i32::from(left > right) - i32::from(left < right)
}

/// Whether two string arguments are equal by content.
fn equal<H: HostBridge>(vm: &ClrVm<H>, args: &[ClrValue]) -> bool {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return false;
    };
    match (left.as_object(), right.as_object()) {
        (Some(a), Some(b)) => match (vm.string_value(a), vm.string_value(b)) {
            (Some(left), Some(right)) => left == right,
            _ => a == b,
        },
        (None, None) => true,
        _ => false,
    }
}

/// The index of `needle` in `haystack`, in characters, or -1.
fn index_of(haystack: &str, needle: &str) -> i32 {
    match haystack.find(needle) {
        Some(byte_index) => {
            i32::try_from(haystack[..byte_index].chars().count()).unwrap_or(i32::MAX)
        }
        None => -1,
    }
}

/// A string hash that agrees with itself across runs (not with .NET's salted
/// hash, which no guest can depend on).
fn string_hash(text: &str) -> i32 {
    let mut hash: i32 = 5381;
    for ch in text.chars() {
        hash = hash
            .wrapping_mul(33)
            .wrapping_add(i32::try_from(u32::from(ch)).unwrap_or(0));
    }
    hash
}

/// `System.Text.StringBuilder` members.
pub(crate) fn string_builder<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let Some(id) = object_at(args, 0) else {
        return Ok(None);
    };
    let current = match vm.heap().try_get(id) {
        Some(ClrObject::StringBuilder(text)) => text.clone(),
        _ => String::new(),
    };
    let value = match site.method.as_str() {
        "get_Length" => ClrValue::I4(i32::try_from(current.chars().count()).unwrap_or(i32::MAX)),
        "get_Capacity" => ClrValue::I4(i32::try_from(current.len()).unwrap_or(i32::MAX).max(16)),
        "Append" | "AppendLine" => {
            let mut text = current;
            if let Some(argument) = args.get(1) {
                text.push_str(&display(vm, argument));
            }
            if site.method == "AppendLine" {
                text.push('\n');
            }
            set_builder(vm, id, text);
            ClrValue::ObjectRef(id)
        }
        "AppendFormat" => {
            let mut text = current;
            let format = string_at(vm, args, 1).unwrap_or_default();
            text.push_str(&format_arguments(&format, &args[2..], vm));
            set_builder(vm, id, text);
            ClrValue::ObjectRef(id)
        }
        "Insert" => {
            let index = usize::try_from(int_at(args, 1))
                .unwrap_or(0)
                .min(current.len());
            let mut text = current;
            text.insert_str(index, &display(vm, args.get(2).unwrap_or(&ClrValue::Null)));
            set_builder(vm, id, text);
            ClrValue::ObjectRef(id)
        }
        "Remove" => {
            let start = usize::try_from(int_at(args, 1)).unwrap_or(0);
            let count = usize::try_from(int_at(args, 2)).unwrap_or(0);
            let mut text = current;
            let chars: Vec<char> = text.chars().collect();
            let end = start.saturating_add(count).min(chars.len());
            text = chars
                .iter()
                .enumerate()
                .filter(|(index, _)| *index < start || *index >= end)
                .map(|(_, ch)| *ch)
                .collect();
            set_builder(vm, id, text);
            ClrValue::ObjectRef(id)
        }
        "Replace" => {
            let from = string_at(vm, args, 1).unwrap_or_default();
            let to = string_at(vm, args, 2).unwrap_or_default();
            let text = if from.is_empty() {
                current
            } else {
                current.replace(&from, &to).to_owned()
            };
            set_builder(vm, id, text);
            ClrValue::ObjectRef(id)
        }
        "Clear" => {
            set_builder(vm, id, String::new());
            ClrValue::ObjectRef(id)
        }
        "ToString" => ClrValue::ObjectRef(vm.allocate_string(current)),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn set_builder<H: HostBridge>(vm: &mut ClrVm<H>, id: GcId, text: String) {
    if let Ok(ClrObject::StringBuilder(slot)) = vm.heap_mut().get_mut(id) {
        *slot = text;
    }
}

/// Expand a `string.Format` pattern for the arguments it is given.
pub(crate) fn format_arguments<H: HostBridge>(
    format: &str,
    args: &[ClrValue],
    vm: &mut ClrVm<H>,
) -> String {
    let mut out = String::with_capacity(format.len() + args.len() * 8);
    let mut chars = format.chars();
    while let Some(ch) = chars.next() {
        if ch != '{' {
            out.push(ch);
            continue;
        }
        let mut spec = String::new();
        let mut closed = false;
        for next in chars.by_ref() {
            if next == '}' {
                closed = true;
                break;
            }
            spec.push(next);
        }
        if !closed {
            out.push('{');
            out.push_str(&spec);
            continue;
        }
        // `{index[:format]}`.
        let index_text = spec.split(':').next().unwrap_or("0");
        let index = index_text.trim().parse::<usize>().unwrap_or(usize::MAX);
        match args.get(index) {
            Some(value) => {
                let rendered = display(vm, value);
                match spec.split_once(':') {
                    Some((_, "X")) => out.push_str(&format!("{:X}", value.as_i8().unwrap_or(0))),
                    Some((_, "x")) => out.push_str(&format!("{:x}", value.as_i8().unwrap_or(0))),
                    Some((_, "F2")) => {
                        out.push_str(&format!("{:.2}", value.as_f64().unwrap_or(0.0)));
                    }
                    _ => out.push_str(&rendered),
                }
            }
            None => out.push('{'),
        }
    }
    out
}

/// `System.Text.Encoding` members.
pub(crate) fn encoding<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let name = &site.type_name;
    let type_id = site.type_id.unwrap_or_else(|| vm.type_id_for(name));
    let is_utf8 = name.contains("UTF8") || name.contains("ASCII") || name.contains("UTF32");
    let value = match site.method.as_str() {
        "get_UTF8" | "get_Unicode" | "get_ASCII" | "get_UTF32" | "get_BigEndianUnicode" => {
            let target = site.method.trim_start_matches("get_");
            let id = vm.type_id_by_name(&format!("System.Text.Text.{target}Encoding"));
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Instance {
                type_id: id,
                fields: Vec::new(),
            }))
        }
        "GetBytes" => {
            let bytes = match args.get(1) {
                Some(ClrValue::ObjectRef(id)) => vm
                    .string_value(*id)
                    .map(|text| text.as_bytes().to_vec())
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            let element = vm.type_id_by_name("System.Byte");
            let items = bytes
                .into_iter()
                .map(|byte| ClrValue::I4(i32::from(byte)))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "GetString" => {
            let bytes: Vec<u8> = object_at(args, 1)
                .and_then(|id| vm.heap().try_get(id).cloned())
                .and_then(|object| object.elements().map(<[ClrValue]>::to_vec))
                .map(|items| {
                    items
                        .iter()
                        .map(|item| u8::try_from(item.as_i8().unwrap_or(0)).unwrap_or(0))
                        .collect()
                })
                .unwrap_or_default();
            let text = if is_utf8 {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                // UTF-16LE: pairs of bytes.
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect();
                String::from_utf16_lossy(&units)
            };
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "GetByteCount" => ClrValue::I4(match object_at(args, 1) {
            Some(id) => vm
                .string_value(id)
                .map_or(0, |text| i32::try_from(text.len()).unwrap_or(i32::MAX)),
            None => 0,
        }),
        "get_WebName" | "get_EncodingName" => {
            let text = if is_utf8 { "utf-8" } else { "utf-16" };
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        _ => {
            let _ = type_id;
            return Ok(None);
        }
    };
    Ok(Some(value))
}
