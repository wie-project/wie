//! The two generic collection interfaces: `IVectorView<T>` and `IMapView<K,V>`.
//!
//! Both are *shapes* with the element type in the object, so one handler each
//! serves every instantiation — `IVectorView<Gamepad>`, `IVectorView<StorageFile>`,
//! `IVectorView<HSTRING>` and the rest all reach [`dispatch_vector_slot`] and
//! differ only in the [`Value`](super::Value)s their payload holds.
//!
//! # There is no `IIterable<T>`
//!
//! It is an interface of its own, through `QueryInterface`, and its `First`
//! returns an `IIterator<T>` that WIE does not have. Guests iterate with
//! `get_Size` + `GetAt`, and `GetMany` covers the bulk case.

use anyhow::Result;

use crate::guest_memory::{write_u8, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::services::{arg, arg_u32, write_bool_out, write_u32_out};
use super::{
    E_BOUNDS, E_NOINTERFACE, E_NOTIMPL, E_POINTER, Payload, S_OK, Value, bounds_check,
    inspectable_slot, read_hstring, write_hstring_out,
};

// ── IVectorView<T> ─────────────────────────────────────────────────────

/// `IVectorView<T>`: 6 `GetAt`, 7 `get_Size`, 8 `IndexOf`, 9 `GetMany`.
pub(crate) fn dispatch_vector_slot(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    let Some(size) = vector_size(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: GetAt(UINT32 index, T *item).
        6 => {
            let index = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if let Some(code) = bounds_check(index, size) {
                return ctx.finish(code);
            }
            let value = vector_item(ctx, this, index).unwrap_or(Value::Empty);
            let code = store_value(ctx, out, &value)?;
            ctx.finish(code)
        }
        // 7: get_Size(UINT32 *out).
        7 => {
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, u32::try_from(size).unwrap_or(u32::MAX))
        }
        // 8: IndexOf(T value, UINT32 *index, BOOLEAN *found).
        8 => {
            let wanted = read_element_argument(ctx)?;
            let index_out = arg(ctx, 2)?;
            let found_out = arg(ctx, 3)?;
            let position = vector_position(ctx, this, &wanted);
            if index_out != 0 {
                write_u32(
                    &mut *ctx.engine,
                    index_out,
                    position.and_then(|at| u32::try_from(at).ok()).unwrap_or(0),
                )?;
            }
            write_bool_out(ctx, found_out, position.is_some())
        }
        // 9: GetMany(UINT32 start, UINT32 capacity, T *items, UINT32 *written).
        9 => {
            let start = usize::try_from(arg_u32(ctx, 1)?).unwrap_or(0);
            let capacity = usize::try_from(arg_u32(ctx, 2)?).unwrap_or(0);
            let buffer = arg(ctx, 3)?;
            let written_out = arg(ctx, 4)?;
            if buffer == 0 {
                return ctx.finish(E_POINTER);
            }
            let count = size.saturating_sub(start).min(capacity);
            let mut slot_va = buffer;
            for offset in 0..count {
                let source = start.saturating_add(offset);
                let value = vector_item(ctx, this, u32::try_from(source).unwrap_or(u32::MAX))
                    .unwrap_or(Value::Empty);
                let code = store_value(ctx, slot_va, &value)?;
                if code != S_OK {
                    return ctx.finish(code);
                }
                slot_va = slot_va.saturating_add(element_size(&value));
            }
            write_u32_out(ctx, written_out, u32::try_from(count).unwrap_or(u32::MAX))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The number of items in the `IVectorView` at `this`.
fn vector_size(ctx: &mut HandlerContext<'_>, this: u64) -> Option<usize> {
    match ctx.state.winrt().payload(this)? {
        Payload::Vector(items) => Some(items.len()),
        _ => None,
    }
}

/// One item of the `IVectorView` at `this`.
fn vector_item(ctx: &mut HandlerContext<'_>, this: u64, index: u32) -> Option<Value> {
    let at = usize::try_from(index).ok()?;
    match ctx.state.winrt().payload(this)? {
        Payload::Vector(items) => items.get(at).cloned(),
        _ => None,
    }
}

/// The position of `wanted` in the `IVectorView` at `this`.
fn vector_position(ctx: &mut HandlerContext<'_>, this: u64, wanted: &Value) -> Option<usize> {
    match ctx.state.winrt().payload(this)? {
        Payload::Vector(items) => items.iter().position(|item| item == wanted),
        _ => None,
    }
}

// ── IMapView<K, V> ─────────────────────────────────────────────────────

/// `IMapView<K, V>`: 6 `Lookup`, 7 `get_Size`, 8 `HasKey`, 9 `Split`.
pub(crate) fn dispatch_map_slot(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    let Some(size) = map_size(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: Lookup(K key, V *out) — `E_BOUNDS` for a missing key, which is
        // what a map's `Lookup` reports.
        6 => {
            let key = read_element_argument(ctx)?;
            let out = arg(ctx, 2)?;
            match map_lookup(ctx, this, &key) {
                Some(value) => {
                    let code = store_value(ctx, out, &value)?;
                    ctx.finish(code)
                }
                None => ctx.finish(E_BOUNDS),
            }
        }
        // 7: get_Size(UINT32 *out).
        7 => {
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, u32::try_from(size).unwrap_or(u32::MAX))
        }
        // 8: HasKey(K key, BOOLEAN *out).
        8 => {
            let key = read_element_argument(ctx)?;
            let out = arg(ctx, 2)?;
            let present = map_lookup(ctx, this, &key).is_some();
            write_bool_out(ctx, out, present)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The number of entries in the `IMapView` at `this`.
fn map_size(ctx: &mut HandlerContext<'_>, this: u64) -> Option<usize> {
    match ctx.state.winrt().payload(this)? {
        Payload::Map(entries) => Some(entries.len()),
        _ => None,
    }
}

/// The value `key` maps to in the `IMapView` at `this`.
fn map_lookup(ctx: &mut HandlerContext<'_>, this: u64, key: &Value) -> Option<Value> {
    match ctx.state.winrt().payload(this)? {
        Payload::Map(entries) => entries
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.clone()),
        _ => None,
    }
}

// ── Element marshalling ────────────────────────────────────────────────

/// Bytes one element takes in a guest array.
fn element_size(value: &Value) -> u64 {
    match value {
        Value::Bool(_) => 1,
        Value::I32(_) | Value::U32(_) => 4,
        _ => 8,
    }
}

/// Marshal one [`Value`] into a guest element slot, and answer the `HRESULT`.
///
/// A scalar goes by its bits, an object by address, and a string as an `HSTRING`
/// handle — which is what `IVectorView<HSTRING>::GetAt` stores. The caller
/// completes the call: `GetMany` stores several.
fn store_value(ctx: &mut HandlerContext<'_>, out: u64, value: &Value) -> Result<u64> {
    if out == 0 {
        return Ok(E_POINTER);
    }
    let engine = &mut *ctx.engine;
    match value {
        Value::Str(text) => return write_hstring_out(engine, ctx.state, out, text),
        Value::Object(number) | Value::U64(number) => write_u64(engine, out, *number)?,
        Value::Bool(flag) => write_u8(engine, out, u8::from(*flag))?,
        Value::I32(number) => write_u32(engine, out, u32::from_le_bytes(number.to_le_bytes()))?,
        Value::U32(number) => write_u32(engine, out, *number)?,
        Value::F64(number) => write_u64(engine, out, number.to_bits())?,
        // `Value::Empty` never appears as a collection element: an absent item
        // is `E_BOUNDS` from `GetAt`, not a stored empty value.
        Value::Empty => return Ok(E_NOTIMPL),
    }
    Ok(S_OK)
}

/// The comparison value an `IndexOf`/`Lookup`/`HasKey` argument names.
///
/// A guest passes an element of the interface's own type, so the encoding
/// follows the same three cases as [`store_value`] read backwards: an
/// `HSTRING` for a string map, an object pointer for an object collection, and
/// a raw scalar otherwise. WIE tells them apart by what it already knows about
/// the address — a live host object is an object, everything else is a scalar
/// or a string handle, and a string handle is recognised by being readable as
/// one.
fn read_element_argument(ctx: &mut HandlerContext<'_>) -> Result<Value> {
    let raw = arg(ctx, 1)?;
    if let Some(payload) = ctx.state.winrt().payload(raw) {
        return Ok(match payload {
            Payload::Property(value) => value.clone(),
            _ => Value::Object(raw),
        });
    }
    // Not a host object: a string handle when one is parseable, else a scalar.
    let text = read_hstring(&mut *ctx.engine, raw)?;
    if text.is_empty() {
        Ok(Value::U64(raw))
    } else {
        Ok(Value::Str(text))
    }
}
