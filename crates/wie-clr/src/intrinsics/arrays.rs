//! `System.Array`, `System.Buffer`, and the generic collections.
//!
//! `List<T>`, `Queue<T>` and `Stack<T>` all live in one heap object
//! ([`ClrObject::Sequence`]) because they differ only in which end they add to;
//! `HashSet<T>` and `Dictionary<K,V>` get their own shapes so that a lookup can
//! compare keys the way the CLR does.
//!
//! # Enumerators are structs
//!
//! `List<T>.GetEnumerator()` returns a *struct* enumerator, and `foreach` calls
//! `MoveNext`/`get_Current` on it through a managed pointer. So the enumerator is
//! a synthesised value type with `(source, position, current, version)` fields,
//! and `MoveNext` writes through the `this` pointer it is handed.

use crate::error::ClrResult;
use crate::heap::{ClrObject, GcId};
use crate::types::{ClrValue, TypeId};
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{bool_at, display, int_at, object_at};

/// `System.Array` members.
pub(crate) fn array<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let method = site.method.as_str();
    // The static surface has no receiver.
    match method {
        "get_Empty" | "Empty" => {
            let element = site
                .method_args
                .first()
                .copied()
                .unwrap_or_else(|| vm.type_id_by_name("System.Object"));
            let id = vm.heap_mut().allocate(ClrObject::Array {
                element,
                items: Vec::new(),
            });
            return Ok(Some(ClrValue::ObjectRef(id)));
        }
        "Copy" => return copy(vm, args),
        "Clear" => {
            if let Some(id) = object_at(args, 0)
                && let Ok(ClrObject::Array { items, .. }) = vm.heap_mut().get_mut(id)
            {
                let start = usize::try_from(int_at(args, 1)).unwrap_or(0);
                let length = usize::try_from(int_at(args, 2)).unwrap_or(items.len());
                for slot in items.iter_mut().skip(start).take(length) {
                    *slot = ClrValue::Null;
                }
            }
            return Ok(Some(ClrValue::Null));
        }
        "Resize" => {
            // `Array.Resize(ref T[] array, int size)`.
            let Some(ClrValue::ManagedPtr(handle)) = args.first().cloned() else {
                return Ok(Some(ClrValue::Null));
            };
            let size = usize::try_from(int_at(args, 1)).unwrap_or(0);
            let existing = match vm.read_address(handle)? {
                ClrValue::ObjectRef(id) => vm.heap().get(id)?.clone(),
                _ => ClrObject::Array {
                    element: vm.type_id_by_name("System.Object"),
                    items: Vec::new(),
                },
            };
            let (element, mut items) = match existing {
                ClrObject::Array { element, items } => (element, items),
                _ => (vm.type_id_by_name("System.Object"), Vec::new()),
            };
            items.resize(size, ClrValue::Null);
            let id = vm.heap_mut().allocate(ClrObject::Array { element, items });
            vm.write_address(handle, ClrValue::ObjectRef(id))?;
            return Ok(Some(ClrValue::Null));
        }
        "Reverse" => {
            if let Some(id) = object_at(args, 0)
                && let Ok(ClrObject::Array { items, .. }) = vm.heap_mut().get_mut(id)
            {
                items.reverse();
            }
            return Ok(Some(ClrValue::Null));
        }
        "CreateInstance" => {
            let element = match args.first() {
                Some(ClrValue::TypeHandle(id)) => *id,
                _ => vm.type_id_by_name("System.Object"),
            };
            let length = usize::try_from(int_at(args, 1)).unwrap_or(0);
            let element_type = vm.clr_type_of(element)?;
            let mut items = Vec::with_capacity(length.min(1 << 16));
            for _ in 0..length {
                items.push(vm.default_value(&element_type)?);
            }
            let id = vm.heap_mut().allocate(ClrObject::Array { element, items });
            return Ok(Some(ClrValue::ObjectRef(id)));
        }
        _ => {}
    }

    let Some(id) = object_at(args, 0) else {
        return Ok(Some(ClrValue::Null));
    };
    let value = match method {
        "get_Length" | "get_LongLength" | "GetLength" | "get_Count" => {
            ClrValue::I4(i32::try_from(items_of(vm, id)?.len()).unwrap_or(i32::MAX))
        }
        "get_Rank" => ClrValue::I4(1),
        "GetLowerBound" | "GetUpperBound" => ClrValue::I4(0),
        "GetValue" => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(usize::MAX);
            items_of(vm, id)?
                .get(index)
                .cloned()
                .unwrap_or(ClrValue::Null)
        }
        "SetValue" => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(usize::MAX);
            let value = args.get(2).cloned().unwrap_or(ClrValue::Null);
            if let Ok(ClrObject::Array { items, .. }) = vm.heap_mut().get_mut(id)
                && let Some(slot) = items.get_mut(index)
            {
                *slot = value;
            }
            ClrValue::Null
        }
        "IndexOf" => {
            let needle = args.get(1).cloned().unwrap_or(ClrValue::Null);
            let position = items_of(vm, id)?
                .iter()
                .position(|item| item == &needle)
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(-1);
            ClrValue::I4(position)
        }
        "Clone" => {
            let object = vm.heap().get(id)?.clone();
            ClrValue::ObjectRef(vm.heap_mut().allocate(object))
        }
        "GetEnumerator" => {
            let enumerator = enumerator_type(vm, "System.Array+Enumerator");
            ClrValue::Struct {
                type_id: enumerator,
                fields: vec![ClrValue::ObjectRef(id), ClrValue::I4(-1), ClrValue::Null],
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// The elements of an array-shaped object.
fn items_of<H: HostBridge>(vm: &ClrVm<H>, id: GcId) -> ClrResult<Vec<ClrValue>> {
    Ok(vm
        .heap()
        .get(id)?
        .elements()
        .map(<[ClrValue]>::to_vec)
        .unwrap_or_default())
}

/// `Array.Copy` for the one- and three-argument forms.
fn copy<H: HostBridge>(vm: &mut ClrVm<H>, args: &[ClrValue]) -> ClrResult<Option<ClrValue>> {
    let (Some(source), Some(destination)) = (object_at(args, 0), object_at(args, 1)) else {
        return Ok(Some(ClrValue::Null));
    };
    let (source_items, element) = match vm.heap().get(source)? {
        ClrObject::Array { items, element } => (items.clone(), *element),
        _ => (Vec::new(), vm.type_id_by_name("System.Object")),
    };
    let (source_start, destination_start, length) = match args.len() {
        3 => (
            0,
            0,
            usize::try_from(int_at(args, 2)).unwrap_or(source_items.len()),
        ),
        _ => (
            usize::try_from(int_at(args, 2)).unwrap_or(0),
            usize::try_from(int_at(args, 3)).unwrap_or(0),
            usize::try_from(int_at(args, 4)).unwrap_or(source_items.len()),
        ),
    };
    if let Ok(ClrObject::Array { items, .. }) = vm.heap_mut().get_mut(destination) {
        let available = items.len().saturating_sub(destination_start);
        let count = length
            .min(available)
            .min(source_items.len().saturating_sub(source_start));
        for index in 0..count {
            let Some(value) = source_items
                .get(source_start.saturating_add(index))
                .cloned()
            else {
                break;
            };
            if let Some(slot) = items.get_mut(destination_start.saturating_add(index)) {
                *slot = value;
            }
        }
    }
    let _ = element;
    Ok(Some(ClrValue::Null))
}

/// `System.Buffer` members.
pub(crate) fn buffer<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "BlockCopy" => {
            if let (Some(source), Some(destination)) = (object_at(args, 0), object_at(args, 1)) {
                let source_items = items_of(vm, source)?;
                let source_offset = usize::try_from(int_at(args, 2)).unwrap_or(0);
                let destination_offset = usize::try_from(int_at(args, 3)).unwrap_or(0);
                let count = usize::try_from(int_at(args, 4)).unwrap_or(0);
                if let Ok(ClrObject::Array { items, .. }) = vm.heap_mut().get_mut(destination) {
                    for index in 0..count {
                        let Some(value) = source_items.get(source_offset.saturating_add(index))
                        else {
                            break;
                        };
                        if let Some(slot) = items.get_mut(destination_offset.saturating_add(index))
                        {
                            *slot = value.clone();
                        }
                    }
                }
            }
            ClrValue::Null
        }
        "ByteLength" => ClrValue::I4(
            object_at(args, 0)
                .map(|id| items_of(vm, id).map(|items| items.len()).unwrap_or(0))
                .and_then(|length| i32::try_from(length).ok())
                .unwrap_or(0),
        ),
        "GetByte" => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(usize::MAX);
            object_at(args, 0)
                .map(|id| items_of(vm, id).unwrap_or_default())
                .and_then(|items| items.get(index).cloned())
                .map_or(ClrValue::I4(0), |value| {
                    ClrValue::I4(i32::try_from(value.as_i8().unwrap_or(0)).unwrap_or(0))
                })
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// List, Queue, Stack, HashSet, Dictionary and enumerator members.
pub(crate) fn collection<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let method = site.method.as_str();
    let type_id = site
        .type_id
        .unwrap_or_else(|| vm.type_id_for(&site.type_name));
    let Some(id) = object_at(args, 0) else {
        return Ok(Some(ClrValue::Null));
    };

    // An enumerator is a struct, so `this` arrives as a managed pointer.
    if let Some(value) = enumerator_members(vm, method, args)? {
        return Ok(Some(value));
    }

    let kind = vm.heap().get(id)?.kind_name();
    let value = match (kind, method) {
        ("Collection", "get_Count" | "get_Length") => {
            ClrValue::I4(i32::try_from(sequence(vm, id)?.len()).unwrap_or(i32::MAX))
        }
        ("Collection", "get_Item") => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(usize::MAX);
            sequence(vm, id)?
                .get(index)
                .cloned()
                .unwrap_or(ClrValue::Null)
        }
        ("Collection", "set_Item") => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(usize::MAX);
            let value = args.get(2).cloned().unwrap_or(ClrValue::Null);
            if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id)
                && let Some(slot) = items.get_mut(index)
            {
                *slot = value;
            }
            ClrValue::Null
        }
        ("Collection", "Add" | "Push" | "Enqueue") => {
            let value = args.get(1).cloned().unwrap_or(ClrValue::Null);
            if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id) {
                items.push(value);
            }
            ClrValue::Null
        }
        ("Collection", "AddRange") => {
            if let Some(other) = object_at(args, 1) {
                let extra = sequence(vm, other)?;
                if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id) {
                    items.extend(extra);
                }
            }
            ClrValue::Null
        }
        ("Collection", "Insert") => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(0);
            let value = args.get(2).cloned().unwrap_or(ClrValue::Null);
            if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id) {
                let index = index.min(items.len());
                items.insert(index, value);
            }
            ClrValue::Null
        }
        ("Collection", "RemoveAt") => {
            let index = usize::try_from(int_at(args, 1)).unwrap_or(usize::MAX);
            if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id)
                && index < items.len()
            {
                items.remove(index);
            }
            ClrValue::Null
        }
        ("Collection", "Remove" | "RemoveLast") => {
            let needle = args.get(1).cloned().unwrap_or(ClrValue::Null);
            let mut removed = false;
            if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id) {
                if method == "RemoveLast" {
                    removed = items.pop().is_some();
                } else if let Some(index) = items.iter().position(|item| item == &needle) {
                    items.remove(index);
                    removed = true;
                }
            }
            ClrValue::Bool(removed)
        }
        ("Collection", "Clear") => {
            if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id) {
                items.clear();
            }
            ClrValue::Null
        }
        ("Collection", "Contains") => {
            let needle = args.get(1).cloned().unwrap_or(ClrValue::Null);
            ClrValue::Bool(sequence(vm, id)?.iter().any(|item| item == &needle))
        }
        ("Collection", "IndexOf") => {
            let needle = args.get(1).cloned().unwrap_or(ClrValue::Null);
            ClrValue::I4(
                sequence(vm, id)?
                    .iter()
                    .position(|item| item == &needle)
                    .and_then(|index| i32::try_from(index).ok())
                    .unwrap_or(-1),
            )
        }
        ("Collection", "Peek" | "Dequeue") => {
            let items = sequence(vm, id)?;
            let value = items.first().cloned().unwrap_or(ClrValue::Null);
            if method == "Dequeue"
                && let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id)
                && !items.is_empty()
            {
                items.remove(0);
            }
            value
        }
        ("Collection", "Pop") => {
            let value = sequence(vm, id)?.last().cloned().unwrap_or(ClrValue::Null);
            if let Ok(ClrObject::Sequence { items, .. }) = vm.heap_mut().get_mut(id) {
                items.pop();
            }
            value
        }
        ("Collection", "ToArray") => {
            let items = sequence(vm, id)?;
            let element = site
                .type_args
                .first()
                .copied()
                .unwrap_or_else(|| vm.type_id_by_name("System.Object"));
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        ("Collection", "GetEnumerator") => {
            let enumerator = enumerator_type(vm, &enumerator_name(&site.type_name));
            ClrValue::Struct {
                type_id: enumerator,
                fields: vec![ClrValue::ObjectRef(id), ClrValue::I4(-1), ClrValue::Null],
            }
        }
        ("Collection", "TrimExcess" | "Sort" | "ForEach") => ClrValue::Null,
        ("Collection", "get_Capacity") => {
            ClrValue::I4(i32::try_from(sequence(vm, id)?.len()).unwrap_or(i32::MAX))
        }
        ("Set", "get_Count") => ClrValue::I4(i32::try_from(set(vm, id)?.len()).unwrap_or(i32::MAX)),
        ("Set", "Add") => {
            let value = args.get(1).cloned().unwrap_or(ClrValue::Null);
            let mut added = false;
            if let Ok(ClrObject::Set { items, .. }) = vm.heap_mut().get_mut(id)
                && !items.contains(&value)
            {
                items.push(value);
                added = true;
            }
            ClrValue::Bool(added)
        }
        ("Set", "Contains") => {
            let needle = args.get(1).cloned().unwrap_or(ClrValue::Null);
            ClrValue::Bool(set(vm, id)?.contains(&needle))
        }
        ("Set", "Remove") => {
            let needle = args.get(1).cloned().unwrap_or(ClrValue::Null);
            let mut removed = false;
            if let Ok(ClrObject::Set { items, .. }) = vm.heap_mut().get_mut(id)
                && let Some(index) = items.iter().position(|item| item == &needle)
            {
                items.remove(index);
                removed = true;
            }
            ClrValue::Bool(removed)
        }
        ("Set", "Clear") => {
            if let Ok(ClrObject::Set { items, .. }) = vm.heap_mut().get_mut(id) {
                items.clear();
            }
            ClrValue::Null
        }
        ("Set", "GetEnumerator") => {
            let enumerator = enumerator_type(vm, &enumerator_name(&site.type_name));
            ClrValue::Struct {
                type_id: enumerator,
                fields: vec![ClrValue::ObjectRef(id), ClrValue::I4(-1), ClrValue::Null],
            }
        }
        ("Map", "get_Count") => ClrValue::I4(i32::try_from(map(vm, id)?.len()).unwrap_or(i32::MAX)),
        ("Map", "Add" | "set_Item") => {
            let key = args.get(1).cloned().unwrap_or(ClrValue::Null);
            let value = args.get(2).cloned().unwrap_or(ClrValue::Null);
            let mut replaced = false;
            if let Ok(ClrObject::Map { entries, .. }) = vm.heap_mut().get_mut(id) {
                if let Some(entry) = entries.iter_mut().find(|(k, _)| *k == key) {
                    entry.1 = value.clone();
                    replaced = true;
                }
                if !replaced {
                    entries.push((key, value));
                }
            }
            ClrValue::Bool(!replaced)
        }
        ("Map", "get_Item") => {
            let key = args.get(1).cloned().unwrap_or(ClrValue::Null);
            map(vm, id)?
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| {
                    vm.raise_guest(
                        "System.Collections.Generic.KeyNotFoundException",
                        "the key is not in the dictionary",
                    );
                    ClrValue::Null
                })
        }
        ("Map", "ContainsKey" | "Contains") => {
            let key = args.get(1).cloned().unwrap_or(ClrValue::Null);
            ClrValue::Bool(map(vm, id)?.iter().any(|(k, _)| *k == key))
        }
        ("Map", "ContainsValue") => {
            let needle = args.get(1).cloned().unwrap_or(ClrValue::Null);
            ClrValue::Bool(map(vm, id)?.iter().any(|(_, value)| *value == needle))
        }
        ("Map", "Remove") => {
            let key = args.get(1).cloned().unwrap_or(ClrValue::Null);
            let mut removed = false;
            if let Ok(ClrObject::Map { entries, .. }) = vm.heap_mut().get_mut(id)
                && let Some(index) = entries.iter().position(|(k, _)| *k == key)
            {
                entries.remove(index);
                removed = true;
            }
            ClrValue::Bool(removed)
        }
        ("Map", "Clear") => {
            if let Ok(ClrObject::Map { entries, .. }) = vm.heap_mut().get_mut(id) {
                entries.clear();
            }
            ClrValue::Null
        }
        ("Map", "GetEnumerator") => {
            let enumerator = enumerator_type(vm, &enumerator_name(&site.type_name));
            ClrValue::Struct {
                type_id: enumerator,
                fields: vec![ClrValue::ObjectRef(id), ClrValue::I4(-1), ClrValue::Null],
            }
        }
        ("Map", "get_Keys") => {
            let element = site
                .type_args
                .first()
                .copied()
                .unwrap_or_else(|| vm.type_id_by_name("System.Object"));
            let items: Vec<ClrValue> = map(vm, id)?.iter().map(|(key, _)| key.clone()).collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        ("Map", "get_Values") => {
            let element = site
                .type_args
                .get(1)
                .copied()
                .unwrap_or_else(|| vm.type_id_by_name("System.Object"));
            let items: Vec<ClrValue> = map(vm, id)?
                .iter()
                .map(|(_, value)| value.clone())
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        ("Instance", "get_Key") => instance_field(vm, id, 0),
        ("Instance", "get_Value") => instance_field(vm, id, 1),
        ("Instance", "ToString") => {
            let key = display(vm, &instance_field(vm, id, 0));
            let value = display(vm, &instance_field(vm, id, 1));
            ClrValue::ObjectRef(vm.allocate_string(format!("[{key}, {value}]")))
        }
        _ => {
            let _ = (type_id, bool_at(&[], 0));
            return Ok(None);
        }
    };
    Ok(Some(value))
}

/// The `current` field of a `KeyValuePair`-shaped instance.
fn instance_field<H: HostBridge>(vm: &ClrVm<H>, id: GcId, index: usize) -> ClrValue {
    vm.heap()
        .try_get(id)
        .and_then(ClrObject::fields)
        .and_then(|fields| fields.get(index).cloned())
        .unwrap_or(ClrValue::Null)
}

fn sequence<H: HostBridge>(vm: &ClrVm<H>, id: GcId) -> ClrResult<Vec<ClrValue>> {
    match vm.heap().get(id)? {
        ClrObject::Sequence { items, .. } => Ok(items.clone()),
        ClrObject::Array { items, .. } => Ok(items.clone()),
        ClrObject::Set { items, .. } => Ok(items.clone()),
        _ => Ok(Vec::new()),
    }
}

fn set<H: HostBridge>(vm: &ClrVm<H>, id: GcId) -> ClrResult<Vec<ClrValue>> {
    match vm.heap().get(id)? {
        ClrObject::Set { items, .. } => Ok(items.clone()),
        _ => Ok(Vec::new()),
    }
}

fn map<H: HostBridge>(vm: &ClrVm<H>, id: GcId) -> ClrResult<Vec<(ClrValue, ClrValue)>> {
    match vm.heap().get(id)? {
        ClrObject::Map { entries, .. } => Ok(entries.clone()),
        _ => Ok(Vec::new()),
    }
}

/// The synthesised enumerator type for a collection's name.
fn enumerator_name(collection: &str) -> String {
    format!("{collection}+Enumerator")
}

/// Intern the enumerator type and give it its three fields.
fn enumerator_type<H: HostBridge>(vm: &mut ClrVm<H>, name: &str) -> TypeId {
    vm.type_id_by_name(name)
}

/// `MoveNext`/`get_Current`/`Reset`/`Dispose` on an enumerator struct.
///
/// `this` is a managed pointer to the struct, because the CLI passes a value
/// type's `this` by reference.
fn enumerator_members<H: HostBridge>(
    vm: &mut ClrVm<H>,
    method: &str,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    if !matches!(method, "MoveNext" | "get_Current" | "Reset" | "Dispose") {
        return Ok(None);
    }
    let Some(ClrValue::ManagedPtr(handle)) = args.first().cloned() else {
        return Ok(None);
    };
    let value = vm.read_address(handle)?;
    let ClrValue::Struct { type_id, fields } = value else {
        return Ok(None);
    };
    if !vm
        .types
        .name_of(type_id)
        .map(|name| name.contains("Enumerator"))
        .unwrap_or(false)
    {
        return Ok(None);
    }
    let mut fields = fields;
    let result = match method {
        "MoveNext" => {
            let position = fields.get(1).and_then(ClrValue::as_i4).unwrap_or(-1);
            let source = fields.first().and_then(ClrValue::as_object);
            let length = source
                .map(|id| sequence(vm, id).map(|items| items.len()).unwrap_or(0))
                .unwrap_or(0);
            let next = position.saturating_add(1);
            let advanced = usize::try_from(next)
                .map(|next| next < length)
                .unwrap_or(false);
            if let Some(slot) = fields.get_mut(1) {
                *slot = ClrValue::I4(next);
            }
            if advanced
                && let Some(item) = source
                    .and_then(|id| sequence(vm, id).ok())
                    .and_then(|items| items.get(usize::try_from(next).ok()?).cloned())
                && let Some(slot) = fields.get_mut(2)
            {
                *slot = item;
            }
            ClrValue::Bool(advanced)
        }
        "get_Current" => fields.get(2).cloned().unwrap_or(ClrValue::Null),
        "Reset" => {
            if let Some(slot) = fields.get_mut(1) {
                *slot = ClrValue::I4(-1);
            }
            ClrValue::Null
        }
        _ => ClrValue::Null,
    };
    vm.write_address(handle, ClrValue::Struct { type_id, fields })?;
    Ok(Some(result))
}
