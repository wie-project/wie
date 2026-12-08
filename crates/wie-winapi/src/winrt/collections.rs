//! The two generic collection interfaces: `IVectorView<T>` and `IMapView<K,V>`.
//!
//! Both are *shapes* with the element type in the object, so one handler each
//! serves every instantiation — `IVectorView<Gamepad>`, `IVectorView<StorageFile>`,
//! `IVectorView<HSTRING>` and the rest all reach [`dispatch_vector_slot`] and
//! differ only in the [`Value`](super::Value)s their payload holds.
//!
//! # `First` is not implemented, on purpose
//!
//! `IIterable<T>::First` (slot 6) returns an `IIterator<T>`, and WIE has no
//! iterator object: it would need a cursor that `MoveNext`/`GetCurrent` walk,
//! and a partially-correct `IIterator` that reports a stale current item is
//! worse for a caller than an honest `E_NOTIMPL`. Guests iterate with
//! `get_Size` + `GetAt` — the pair every host-side caller in this crate uses
//! too — and `GetMany` covers the bulk case.

use anyhow::Result;

use crate::guest_memory::write_u32;
use crate::{HandlerContext, WinApiHandlerResult};

use super::services::{arg, arg_u32, write_bool_out, write_u32_out, write_u64_out};
use super::{
    E_BOUNDS, E_NOINTERFACE, E_NOTIMPL, E_POINTER, Payload, Value, bounds_check, inspectable_slot,
    read_hstring, write_hstring_out,
};

// ── IVectorView<T> ─────────────────────────────────────────────────────

/// `IVectorView<T>`: 6 `First`, 7 `GetAt`, 8 `get_Size`, 9 `IndexOf`,
/// 10 `GetMany`.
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
        6 => ctx.finish(E_NOTIMPL),
        // 7: GetAt(UINT32 index, T *item).
        7 => {
            let index = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if let Some(code) = bounds_check(index, size) {
                return ctx.finish(code);
            }
            let value = vector_item(ctx, this, index).unwrap_or(Value::Empty);
            write_value_out(ctx, out, &value)
        }
        // 8: get_Size(UINT32 *out).
        8 => {
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, u32::try_from(size).unwrap_or(u32::MAX))
        }
        // 9: IndexOf(T value, UINT32 *index, BOOLEAN *found).
        9 => {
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
        // 10: GetMany(UINT32 start, T *items, UINT32 capacity, UINT32 *written).
        10 => {
            let start = usize::try_from(arg_u32(ctx, 1)?).unwrap_or(0);
            let buffer = arg(ctx, 2)?;
            let capacity = usize::try_from(arg_u32(ctx, 3)?).unwrap_or(0);
            let written_out = arg(ctx, 4)?;
            if buffer == 0 {
                return ctx.finish(E_POINTER);
            }
            let count = size.saturating_sub(start).min(capacity);
            for offset in 0..count {
                let source = start.saturating_add(offset);
                let value = vector_item(ctx, this, u32::try_from(source).unwrap_or(u32::MAX))
                    .unwrap_or(Value::Empty);
                let slot_va = buffer.saturating_add(u64::try_from(offset).unwrap_or(0) * 8);
                write_value_out(ctx, slot_va, &value)?;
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

/// `IMapView<K, V>`: 6 `First`, 7 `Lookup`, 8 `get_Size`, 9 `HasKey`,
/// 10 `Split`.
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
        6 | 10 => ctx.finish(E_NOTIMPL),
        // 7: Lookup(K key, V *out) — `E_BOUNDS` for a missing key, which is
        // what a map's `Lookup` reports.
        7 => {
            let key = read_element_argument(ctx)?;
            let out = arg(ctx, 2)?;
            match map_lookup(ctx, this, &key) {
                Some(value) => write_value_out(ctx, out, &value),
                None => ctx.finish(E_BOUNDS),
            }
        }
        // 8: get_Size(UINT32 *out).
        8 => {
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, u32::try_from(size).unwrap_or(u32::MAX))
        }
        // 9: HasKey(K key, BOOLEAN *out).
        9 => {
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

/// Marshal one [`Value`] into a guest element slot.
///
/// An element is 8 bytes: a scalar by bits, an object by address, and a string
/// as an `HSTRING` handle — which is what `IVectorView<HSTRING>::GetAt`
/// stores.
pub(crate) fn write_value_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    value: &Value,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    match value {
        Value::Str(text) => {
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, text)?;
            ctx.finish(code)
        }
        Value::Object(object) => write_u64_out(ctx, out, *object),
        Value::Bool(flag) => write_bool_out(ctx, out, *flag),
        Value::I32(number) => write_u32_out(ctx, out, u32::from_le_bytes(number.to_le_bytes())),
        Value::U32(number) => write_u32_out(ctx, out, *number),
        Value::U64(number) => write_u64_out(ctx, out, *number),
        Value::F64(number) => write_u64_out(ctx, out, number.to_bits()),
        // `Value::Empty` never appears as a collection element: an absent item
        // is `E_BOUNDS` from `GetAt`, not a stored empty value.
        Value::Empty => ctx.finish(E_NOTIMPL),
    }
}

/// The comparison value an `IndexOf`/`Lookup`/`HasKey` argument names.
///
/// A guest passes an element of the interface's own type, so the encoding
/// follows the same three cases as [`write_value_out`] read backwards: an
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
