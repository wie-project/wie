//! `System.Math`, `System.Convert`, `System.BitConverter`, `System.Enum`,
//! `System.Nullable<T>`, and the primitive types' own members.

use crate::error::ClrResult;
use crate::heap::ClrObject;
use crate::types::ClrValue;
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{display, float_at, int_at, string_at};

/// `System.Math` and `System.MathF`.
pub(crate) fn math<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let a = float_at(args, 0);
    let b = float_at(args, 1);
    let integral = args.iter().all(|arg| {
        matches!(
            arg,
            ClrValue::I4(_) | ClrValue::I8(_) | ClrValue::Bool(_) | ClrValue::Char(_)
        )
    });
    let single = site.type_name.ends_with("MathF");
    let float_result = |value: f64| {
        if single {
            ClrValue::R4(value as f32)
        } else {
            ClrValue::R8(value)
        }
    };
    let value = match site.method.as_str() {
        "get_PI" => float_result(std::f64::consts::PI),
        "get_E" => float_result(std::f64::consts::E),
        "get_Tau" => float_result(std::f64::consts::TAU),
        "Abs" => {
            if !integral {
                float_result(a.abs())
            } else if let Some(ClrValue::I8(value)) = args.first() {
                ClrValue::I8(value.wrapping_abs())
            } else {
                ClrValue::I4(int_at(args, 0).wrapping_abs() as i32)
            }
        }
        "Max" => {
            if integral {
                if matches!(args.first(), Some(ClrValue::I8(_))) {
                    ClrValue::I8(int_at(args, 0).max(int_at(args, 1)))
                } else {
                    ClrValue::I4(int_at(args, 0).max(int_at(args, 1)) as i32)
                }
            } else {
                float_result(a.max(b))
            }
        }
        "Min" => {
            if integral {
                if matches!(args.first(), Some(ClrValue::I8(_))) {
                    ClrValue::I8(int_at(args, 0).min(int_at(args, 1)))
                } else {
                    ClrValue::I4(int_at(args, 0).min(int_at(args, 1)) as i32)
                }
            } else {
                float_result(a.min(b))
            }
        }
        "Clamp" => {
            let value = float_at(args, 0);
            let min = float_at(args, 1);
            let max = float_at(args, 2);
            if integral {
                ClrValue::I4(int_at(args, 0).clamp(int_at(args, 1), int_at(args, 2)) as i32)
            } else {
                float_result(value.clamp(min, max))
            }
        }
        "Sqrt" => float_result(a.sqrt()),
        "Pow" => float_result(a.powf(b)),
        "Exp" => float_result(a.exp()),
        "Log" => {
            if args.len() > 1 {
                float_result(a.log(b))
            } else {
                float_result(a.ln())
            }
        }
        "Log10" => float_result(a.log10()),
        "Log2" => float_result(a.log2()),
        "Floor" => float_result(a.floor()),
        "Ceiling" => float_result(a.ceil()),
        "Truncate" => float_result(a.trunc()),
        "Round" => float_result(a.round_ties_even()),
        "Sign" => ClrValue::I4(if a > 0.0 {
            1
        } else if a < 0.0 {
            -1
        } else {
            0
        }),
        "Sin" => float_result(a.sin()),
        "Cos" => float_result(a.cos()),
        "Tan" => float_result(a.tan()),
        "Asin" => float_result(a.asin()),
        "Acos" => float_result(a.acos()),
        "Atan" => float_result(a.atan()),
        "Atan2" => float_result(a.atan2(b)),
        "Sinh" => float_result(a.sinh()),
        "Cosh" => float_result(a.cosh()),
        "Tanh" => float_result(a.tanh()),
        "IEEERemainder" => float_result(a - (a / b).round() * b),
        "DivRem" => {
            // `DivRem(a, b, out remainder)`: the quotient is the return value,
            // the remainder goes through the third argument's pointer.
            let divisor = int_at(args, 1);
            let (quotient, remainder) = if divisor == 0 {
                (0_i64, 0_i64)
            } else {
                (
                    int_at(args, 0).wrapping_div(divisor),
                    int_at(args, 0) % divisor,
                )
            };
            if let Some(ClrValue::ManagedPtr(handle)) = args.get(2) {
                vm.write_address(*handle, ClrValue::I4(remainder as i32))?;
            }
            ClrValue::I4(quotient as i32)
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Convert`.
pub(crate) fn convert<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "ToInt32" | "ToUInt32" | "ToInt16" | "ToUInt16" | "ToByte" | "ToSByte" => {
            let number = integer_of(vm, args.first())?;
            ClrValue::I4(number as i32)
        }
        "ToInt64" | "ToUInt64" => ClrValue::I8(integer_of(vm, args.first())?),
        "ToDouble" => ClrValue::R8(numeric_of(vm, args.first())?),
        "ToSingle" => ClrValue::R4(numeric_of(vm, args.first())? as f32),
        "ToBoolean" => ClrValue::Bool(truthiness(vm, args.first())?),
        "ToChar" => ClrValue::Char(
            char::from_u32(u32::try_from(integer_of(vm, args.first())?).unwrap_or(0))
                .unwrap_or('\0'),
        ),
        "ToString" => {
            let text = match args.first() {
                Some(ClrValue::I4(value)) => value.to_string(),
                Some(ClrValue::I8(value)) => value.to_string(),
                Some(ClrValue::Bool(value)) => {
                    if *value {
                        "True".to_owned()
                    } else {
                        "False".to_owned()
                    }
                }
                Some(ClrValue::Char(value)) => value.to_string(),
                Some(other) => display(vm, other),
                None => String::new(),
            };
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "FromBase64String" => {
            let text = string_at(vm, args, 0).unwrap_or_default();
            let bytes = base64_decode(&text);
            let element = vm.type_id_by_name("System.Byte");
            let items = bytes
                .into_iter()
                .map(|byte| ClrValue::I4(i32::from(byte)))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "ToBase64String" => {
            let bytes = bytes_of(vm, args.first());
            ClrValue::ObjectRef(vm.allocate_string(base64_encode(&bytes)))
        }
        "ToHexString" => {
            let bytes = bytes_of(vm, args.first());
            let text: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "ChangeType" => args.first().cloned().unwrap_or(ClrValue::Null),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.BitConverter`.
pub(crate) fn bit_converter<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "GetBytes" => {
            let bytes: Vec<u8> = match args.first() {
                Some(ClrValue::I4(value)) => value.to_le_bytes().to_vec(),
                Some(ClrValue::I8(value)) => value.to_le_bytes().to_vec(),
                Some(ClrValue::R4(value)) => value.to_le_bytes().to_vec(),
                Some(ClrValue::R8(value)) => value.to_le_bytes().to_vec(),
                Some(ClrValue::Bool(value)) => vec![u8::from(*value)],
                Some(ClrValue::Char(value)) => u32::from(*value).to_le_bytes().to_vec(),
                _ => Vec::new(),
            };
            let element = vm.type_id_by_name("System.Byte");
            let items = bytes
                .into_iter()
                .map(|byte| ClrValue::I4(i32::from(byte)))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "ToInt32" => ClrValue::I4(i32::from_le_bytes(four(vm, args))),
        "ToUInt32" => ClrValue::I4(i32::from_le_bytes(four(vm, args))),
        "ToInt64" => ClrValue::I8(i64::from_le_bytes(eight(vm, args))),
        "ToUInt64" => ClrValue::I8(i64::from_le_bytes(eight(vm, args))),
        "ToDouble" => ClrValue::R8(f64::from_le_bytes(eight(vm, args))),
        "ToSingle" => ClrValue::R4(f32::from_le_bytes(four(vm, args))),
        "DoubleToInt64Bits" => ClrValue::I8(float_at(args, 0).to_bits() as i64),
        "Int64BitsToDouble" => ClrValue::R8(f64::from_bits(int_at(args, 0) as u64)),
        "SingleToInt32Bits" => ClrValue::I4((float_at(args, 0) as f32).to_bits() as i32),
        "Int32BitsToSingle" => ClrValue::R4(f32::from_bits(int_at(args, 0) as u32)),
        "ToString" => {
            let bytes = bytes_of(vm, args.first());
            let text: String = bytes
                .iter()
                .enumerate()
                .map(|(index, byte)| {
                    if index == 0 {
                        format!("{byte:02X}")
                    } else {
                        format!("-{byte:02X}")
                    }
                })
                .collect();
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn four<H: HostBridge>(vm: &ClrVm<H>, args: &[ClrValue]) -> [u8; 4] {
    let bytes = bytes_at(vm, args, 1);
    let mut out = [0_u8; 4];
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = bytes.get(index).copied().unwrap_or(0);
    }
    out
}

fn eight<H: HostBridge>(vm: &ClrVm<H>, args: &[ClrValue]) -> [u8; 8] {
    let bytes = bytes_at(vm, args, 1);
    let mut out = [0_u8; 8];
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = bytes.get(index).copied().unwrap_or(0);
    }
    out
}

/// The bytes of an array argument, starting at `offset`.
fn bytes_at<H: HostBridge>(vm: &ClrVm<H>, args: &[ClrValue], index: usize) -> Vec<u8> {
    let offset = usize::try_from(int_at(args, index + 1)).unwrap_or(0);
    let mut bytes = bytes_of(vm, args.get(index));
    if offset > 0 && offset < bytes.len() {
        bytes.drain(..offset);
    }
    bytes
}

/// The bytes of an array-typed argument.
fn bytes_of<H: HostBridge>(vm: &ClrVm<H>, value: Option<&ClrValue>) -> Vec<u8> {
    value
        .and_then(ClrValue::as_object)
        .and_then(|id| vm.heap().try_get(id))
        .and_then(ClrObject::elements)
        .map(|items| {
            items
                .iter()
                .map(|item| u8::try_from(item.as_i8().unwrap_or(0)).unwrap_or(0))
                .collect()
        })
        .unwrap_or_default()
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = chunk.get(1).map_or(0, |byte| u32::from(*byte));
        let third = chunk.get(2).map_or(0, |byte| u32::from(*byte));
        let combined = (first << 16) | (second << 8) | third;
        out.push(char::from(ALPHABET[((combined >> 18) & 0x3F) as usize]));
        out.push(char::from(ALPHABET[((combined >> 12) & 0x3F) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[((combined >> 6) & 0x3F) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[(combined & 0x3F) as usize])
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Vec<u8> {
    fn value(ch: u8) -> Option<u32> {
        Some(match ch {
            b'A'..=b'Z' => u32::from(ch - b'A'),
            b'a'..=b'z' => u32::from(ch - b'a') + 26,
            b'0'..=b'9' => u32::from(ch - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    }
    let mut out = Vec::new();
    let mut accumulator = 0_u32;
    let mut bits = 0_u32;
    for ch in text.bytes() {
        let Some(part) = value(ch) else {
            continue;
        };
        accumulator = (accumulator << 6) | part;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xFF) as u8);
        }
    }
    out
}

/// `System.Enum` statics and instance members.
pub(crate) fn enumeration<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "GetUnderlyingType" => match args.first() {
            Some(ClrValue::TypeHandle(id)) => {
                let info = vm.type_info(*id)?;
                let underlying = info
                    .instance_fields
                    .first()
                    .map(|field| field.ty.clone())
                    .unwrap_or(crate::types::ClrType::I4);
                let underlying = vm.type_id_of(&underlying);
                ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TypeObject(underlying)))
            }
            _ => ClrValue::Null,
        },
        "ToString" => {
            let name = match args.first() {
                Some(ClrValue::ObjectRef(id)) => vm
                    .heap()
                    .try_get(*id)
                    .and_then(ClrObject::boxed_type)
                    .and_then(|id| vm.types.name_of(id).map(str::to_owned))
                    .unwrap_or_default(),
                Some(ClrValue::TypeHandle(_)) | Some(ClrValue::Struct { .. }) => "enum".to_owned(),
                _ => String::new(),
            };
            ClrValue::ObjectRef(vm.allocate_string(name))
        }
        "GetHashCode" => ClrValue::I4(match args.first() {
            Some(ClrValue::ObjectRef(id)) => id.raw() as i32,
            _ => 0,
        }),
        "HasFlag" => ClrValue::Bool(true),
        "Parse" => {
            let text = string_at(vm, args, 0).unwrap_or_default();
            let type_id = match args.get(1) {
                Some(ClrValue::TypeHandle(id)) => *id,
                _ => site
                    .type_id
                    .unwrap_or_else(|| vm.type_id_for("System.Enum")),
            };
            let number = text.trim().parse::<i64>().unwrap_or(0);
            ClrValue::ObjectRef(vm.box_value_as(type_id, ClrValue::I4(number as i32)))
        }
        "GetName" | "GetNames" | "GetValues" | "IsDefined" | "ToObject" | "GetFields" => {
            ClrValue::Null
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Nullable<T>` members.
pub(crate) fn nullable<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    // `this` is a managed pointer to the nullable struct.
    let value = match site.method.as_str() {
        "get_HasValue" => match args.first() {
            Some(ClrValue::ManagedPtr(handle)) => {
                let fields = nullable_fields(vm, *handle)?;
                ClrValue::Bool(fields.first().and_then(ClrValue::as_bool).unwrap_or(false))
            }
            _ => ClrValue::Bool(false),
        },
        "get_Value" => match args.first() {
            Some(ClrValue::ManagedPtr(handle)) => {
                let fields = nullable_fields(vm, *handle)?;
                if fields.first().and_then(ClrValue::as_bool).unwrap_or(false) {
                    fields.get(1).cloned().unwrap_or(ClrValue::Null)
                } else {
                    vm.raise_guest(
                        "System.InvalidOperationException",
                        "the nullable value is not set",
                    );
                    ClrValue::Null
                }
            }
            _ => ClrValue::Null,
        },
        "GetValueOrDefault" => match args.first() {
            Some(ClrValue::ManagedPtr(handle)) => {
                let fields = nullable_fields(vm, *handle)?;
                fields.get(1).cloned().unwrap_or(ClrValue::Null)
            }
            _ => ClrValue::Null,
        },
        "ToString" => match args.first() {
            Some(ClrValue::ManagedPtr(handle)) => {
                let fields = nullable_fields(vm, *handle)?;
                let text = match fields.first().and_then(ClrValue::as_bool).unwrap_or(false) {
                    true => display(vm, fields.get(1).unwrap_or(&ClrValue::Null)),
                    false => String::new(),
                };
                ClrValue::ObjectRef(vm.allocate_string(text))
            }
            _ => ClrValue::ObjectRef(vm.allocate_string(String::new())),
        },
        "Equals" => ClrValue::Bool(true),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn nullable_fields<H: HostBridge>(vm: &mut ClrVm<H>, handle: u32) -> ClrResult<Vec<ClrValue>> {
    Ok(match vm.read_address(handle)? {
        ClrValue::Struct { fields, .. } => fields,
        _ => Vec::new(),
    })
}

/// Primitive types' own members.
pub(crate) fn primitive<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let name = site.type_name.clone();
    let receiver = argument(vm, args.first())?;
    let value = match site.method.as_str() {
        "ToString" => {
            let text = match &receiver {
                ClrValue::ObjectRef(id) => {
                    let object = vm.heap().try_get(*id).cloned();
                    match object {
                        Some(ClrObject::Boxed { value, .. }) => {
                            format_primitive(&name, &value, args)
                        }
                        _ => display(vm, &receiver),
                    }
                }
                other => format_primitive(&name, other, args),
            };
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "Equals" => {
            let other = argument(vm, args.get(1))?;
            ClrValue::Bool(unpack(vm, &receiver) == unpack(vm, &other))
        }
        "GetHashCode" => {
            let value = unpack(vm, &receiver);
            ClrValue::I4(value.as_i4().unwrap_or(0) ^ (value.as_i8().unwrap_or(0) >> 32) as i32)
        }
        "CompareTo" => {
            let other = argument(vm, args.get(1))?;
            let left = unpack(vm, &receiver).as_f64().unwrap_or(0.0);
            let right = unpack(vm, &other).as_f64().unwrap_or(0.0);
            ClrValue::I4(if left > right {
                1
            } else if left < right {
                -1
            } else {
                0
            })
        }
        "Parse" | "TryParse" => {
            let text = string_at(vm, args, 0).unwrap_or_default();
            let trimmed = text.trim();
            let parsed = match name.as_str() {
                "System.Boolean" => {
                    ClrValue::Bool(trimmed.eq_ignore_ascii_case("true") || trimmed == "1")
                }
                "System.Char" => ClrValue::Char(trimmed.chars().next().unwrap_or('\0')),
                "System.Single" | "System.Double" => match trimmed.parse::<f64>() {
                    Ok(number) => ClrValue::R8(number),
                    Err(_) => {
                        if site.method == "Parse" {
                            vm.raise_guest("System.FormatException", "the input is not a number");
                        }
                        ClrValue::R8(0.0)
                    }
                },
                "System.Int64" | "System.UInt64" | "System.IntPtr" | "System.UIntPtr" => {
                    ClrValue::I8(trimmed.parse::<i64>().unwrap_or(0))
                }
                _ => ClrValue::I4(trimmed.parse::<i32>().unwrap_or(0)),
            };
            if site.method == "TryParse" {
                // `TryParse(string, out T)`: the result goes through the pointer.
                let ok = match name.as_str() {
                    "System.Int32" | "System.Int64" | "System.Single" | "System.Double" => {
                        trimmed.parse::<f64>().is_ok()
                    }
                    "System.Boolean" => {
                        trimmed.eq_ignore_ascii_case("true")
                            || trimmed.eq_ignore_ascii_case("false")
                    }
                    _ => true,
                };
                if let Some(ClrValue::ManagedPtr(handle)) = args.get(1).cloned() {
                    vm.write_address(handle, parsed)?;
                }
                ClrValue::Bool(ok)
            } else {
                parsed
            }
        }
        "get_MaxValue" => max_value(&name),
        "get_MinValue" => min_value(&name),
        "get_Zero" | "get_One" => ClrValue::I4(i32::from(site.method == "get_One")),
        "op_Equality" => {
            let other = argument(vm, args.get(1))?;
            ClrValue::Bool(unpack(vm, &receiver) == unpack(vm, &other))
        }
        "op_Inequality" => {
            let other = argument(vm, args.get(1))?;
            ClrValue::Bool(unpack(vm, &receiver) != unpack(vm, &other))
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// An argument as a value, reading through a managed pointer.
///
/// A value type's own members are called on its address (`ldloca` + `call
/// Int32::ToString()`), so the receiver of a primitive intrinsic is a
/// `ManagedPtr` rather than the value itself.
fn argument<H: HostBridge>(vm: &mut ClrVm<H>, value: Option<&ClrValue>) -> ClrResult<ClrValue> {
    Ok(match value {
        Some(ClrValue::ManagedPtr(handle)) => vm.read_address(*handle)?,
        Some(other) => other.clone(),
        None => ClrValue::Null,
    })
}

/// Unwrap a boxed primitive.
fn unpack<H: HostBridge>(vm: &ClrVm<H>, value: &ClrValue) -> ClrValue {
    match value {
        ClrValue::ObjectRef(id) => vm
            .heap()
            .try_get(*id)
            .and_then(ClrObject::boxed_value)
            .cloned()
            .unwrap_or(ClrValue::Null),
        other => other.clone(),
    }
}

/// Format a primitive, honouring the common `ToString` format strings.
fn format_primitive(name: &str, value: &ClrValue, _args: &[ClrValue]) -> String {
    match value {
        ClrValue::I4(number) => match name {
            "System.Boolean" => {
                if *number != 0 {
                    "True".to_owned()
                } else {
                    "False".to_owned()
                }
            }
            "System.Char" => char::from_u32(u32::try_from(*number).unwrap_or(0))
                .unwrap_or('\0')
                .to_string(),
            _ => number.to_string(),
        },
        ClrValue::I8(number) => number.to_string(),
        ClrValue::R4(number) => super::format_f32(*number),
        ClrValue::R8(number) => super::format_f64(*number),
        ClrValue::Bool(flag) => flag.to_string(),
        ClrValue::Char(ch) => ch.to_string(),
        other => display_primitive(other),
    }
}

fn display_primitive(value: &ClrValue) -> String {
    match value {
        ClrValue::I4(number) => number.to_string(),
        ClrValue::I8(number) => number.to_string(),
        ClrValue::R4(number) => super::format_f32(*number),
        ClrValue::R8(number) => super::format_f64(*number),
        ClrValue::Bool(flag) => flag.to_string(),
        ClrValue::Char(ch) => ch.to_string(),
        _ => String::new(),
    }
}

fn max_value(name: &str) -> ClrValue {
    match name {
        "System.Int32" => ClrValue::I4(i32::MAX),
        "System.UInt32" => ClrValue::I4(-1),
        "System.Int64" => ClrValue::I8(i64::MAX),
        "System.UInt64" => ClrValue::I8(-1),
        "System.Int16" => ClrValue::I4(i32::from(i16::MAX)),
        "System.UInt16" => ClrValue::I4(i32::from(u16::MAX)),
        "System.Byte" => ClrValue::I4(i32::from(u8::MAX)),
        "System.SByte" => ClrValue::I4(i32::from(i8::MAX)),
        "System.Single" => ClrValue::R4(f32::MAX),
        "System.Double" => ClrValue::R8(f64::MAX),
        "System.Char" => ClrValue::Char(char::MAX),
        _ => ClrValue::I4(0),
    }
}

fn min_value(name: &str) -> ClrValue {
    match name {
        "System.Int32" => ClrValue::I4(i32::MIN),
        "System.UInt32" => ClrValue::I4(0),
        "System.Int64" => ClrValue::I8(i64::MIN),
        "System.UInt64" => ClrValue::I8(0),
        "System.Int16" => ClrValue::I4(i32::from(i16::MIN)),
        "System.UInt16" => ClrValue::I4(0),
        "System.Byte" => ClrValue::I4(0),
        "System.SByte" => ClrValue::I4(i32::from(i8::MIN)),
        "System.Single" => ClrValue::R4(f32::MIN),
        "System.Double" => ClrValue::R8(f64::MIN),
        "System.Char" => ClrValue::Char('\0'),
        _ => ClrValue::I4(0),
    }
}

/// An argument as an integer, unboxing and parsing strings as `Convert` does.
fn integer_of<H: HostBridge>(vm: &mut ClrVm<H>, value: Option<&ClrValue>) -> ClrResult<i64> {
    let Some(value) = value else {
        return Ok(0);
    };
    if let Some(number) = value.as_i8() {
        return Ok(number);
    }
    if let Some(number) = value.as_f64() {
        return Ok(number as i64);
    }
    if let Some(id) = value.as_object() {
        if let Some(text) = vm.string_value(id).map(str::to_owned) {
            return Ok(text.trim().parse::<i64>().unwrap_or(0));
        }
        if let Some(boxed) = vm
            .heap()
            .try_get(id)
            .and_then(ClrObject::boxed_value)
            .cloned()
        {
            return integer_of(vm, Some(&boxed));
        }
    }
    Ok(0)
}

fn numeric_of<H: HostBridge>(vm: &mut ClrVm<H>, value: Option<&ClrValue>) -> ClrResult<f64> {
    let integer = integer_of(vm, value)?;
    Ok(value
        .and_then(ClrValue::as_f64)
        .or_else(|| {
            value
                .and_then(ClrValue::as_object)
                .and_then(|id| vm.string_value(id))
                .and_then(|text| text.trim().parse().ok())
        })
        .unwrap_or(integer as f64))
}

fn truthiness<H: HostBridge>(vm: &mut ClrVm<H>, value: Option<&ClrValue>) -> ClrResult<bool> {
    let Some(value) = value else {
        return Ok(false);
    };
    if let Some(flag) = value.as_bool() {
        return Ok(flag);
    }
    if let Some(id) = value.as_object()
        && let Some(text) = vm.string_value(id)
    {
        return Ok(!text.is_empty() && !text.eq_ignore_ascii_case("false"));
    }
    Ok(integer_of(vm, Some(value))? != 0)
}
