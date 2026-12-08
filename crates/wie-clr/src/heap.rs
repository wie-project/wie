//! A safe, arena-indexed mark-and-sweep managed heap.
//!
//! Objects live in a `Vec` of slots and are named by [`GcId`] — an index plus a
//! generation counter — so a stale handle fails loudly instead of aliasing a
//! freshly allocated object at the same index. Nothing here is a raw pointer:
//! marking walks `ClrValue`s through the same accessors the VM uses, which is
//! what keeps `unsafe` out of the collector.
//!
//! Collection is explicit ([`GcHeap::collect`]) rather than triggered from
//! allocation: the VM decides when its root set is complete, and a collection
//! that takes a root slice cannot run mid-instruction.

use ahash::HashSet;

use crate::error::{ClrError, ClrResult};
use crate::types::{ClrValue, TypeId};

/// Index bits of a [`GcId`]; the remaining high bits hold the generation.
const INDEX_BITS: u32 = 24;
/// Mask isolating the slot index inside a [`GcId`].
const INDEX_MASK: u32 = (1 << INDEX_BITS) - 1;

/// A handle to one managed object.
///
/// Copyable and comparable, but not dereferenceable: every access goes through
/// [`GcHeap::get`], which validates the generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GcId(u32);

impl GcId {
    /// Compose a handle from a slot index and a generation.
    fn new(index: u32, generation: u8) -> Self {
        Self((u32::from(generation) << INDEX_BITS) | (index & INDEX_MASK))
    }

    /// The slot index this handle names.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0 & INDEX_MASK
    }

    /// The generation this handle was minted with.
    #[must_use]
    pub const fn generation(self) -> u8 {
        (self.0 >> INDEX_BITS) as u8
    }

    /// The raw handle value, for diagnostics and round-tripping.
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// A managed object.
#[derive(Debug, Clone, PartialEq)]
pub enum ClrObject {
    /// A `System.String`.
    String(String),
    /// A single-dimensional zero-based array of stack values.
    Array(Vec<ClrValue>),
    /// An instance of a reference type: its registered type and its fields.
    Instance {
        /// The instance's type.
        type_id: TypeId,
        /// Field values in declaration order.
        fields: Vec<ClrValue>,
    },
    /// A boxed value type.
    Boxed(ClrValue),
}

impl ClrObject {
    /// A short kind name for diagnostics.
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::String(_) => "String",
            Self::Array(_) => "Array",
            Self::Instance { .. } => "Instance",
            Self::Boxed(_) => "Boxed",
        }
    }

    /// The type id of an instance, if this is one.
    #[must_use]
    pub const fn type_id(&self) -> Option<TypeId> {
        match self {
            Self::Instance { type_id, .. } => Some(*type_id),
            _ => None,
        }
    }

    /// The elements of an array, if this is one.
    #[must_use]
    pub fn elements(&self) -> Option<&[ClrValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    /// The string, if this is one.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// The fields of an instance, if this is one.
    #[must_use]
    pub fn fields(&self) -> Option<&[ClrValue]> {
        match self {
            Self::Instance { fields, .. } => Some(fields),
            _ => None,
        }
    }

    /// The boxed value, if this is a box.
    #[must_use]
    pub fn boxed_value(&self) -> Option<&ClrValue> {
        match self {
            Self::Boxed(value) => Some(value),
            _ => None,
        }
    }
}

/// One arena slot.
#[derive(Debug, Clone)]
struct Slot {
    generation: u8,
    object: Option<ClrObject>,
}

/// The outcome of one collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GcStats {
    /// Objects reclaimed by this collection.
    pub freed: usize,
    /// Objects still reachable (or pinned) afterwards.
    pub live: usize,
    /// Objects kept alive by a pin rather than by a root.
    pub pinned: usize,
    /// Collections performed on this heap so far.
    pub collections: u64,
}

/// The managed heap: an arena of objects plus a free list.
#[derive(Debug, Default)]
pub struct GcHeap {
    slots: Vec<Slot>,
    free: Vec<u32>,
    pinned: HashSet<GcId>,
    allocations: u64,
    collections: u64,
}

impl GcHeap {
    /// An empty heap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live objects.
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.object.is_some())
            .count()
    }

    /// Whether the heap holds no objects.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.live_count() == 0
    }

    /// Total slots handed out over the heap's lifetime.
    #[must_use]
    pub fn allocations(&self) -> u64 {
        self.allocations
    }

    /// Number of slots the arena has grown to.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Number of pinned handles.
    #[must_use]
    pub fn pinned_count(&self) -> usize {
        self.pinned.len()
    }

    /// Store a new object and return its handle.
    pub fn allocate(&mut self, object: ClrObject) -> GcId {
        self.allocations += 1;
        if let Some(index) = self.free.pop() {
            let slot_index = usize::try_from(index).unwrap_or(usize::MAX);
            if let Some(slot) = self.slots.get_mut(slot_index) {
                slot.object = Some(object);
                return GcId::new(index, slot.generation);
            }
            // A free-list index past the arena means the list is corrupt; fall
            // through and grow the arena rather than reuse the slot.
        }
        let index = u32::try_from(self.slots.len()).unwrap_or(INDEX_MASK);
        self.slots.push(Slot {
            generation: 0,
            object: Some(object),
        });
        GcId::new(index & INDEX_MASK, 0)
    }

    /// Store a new object and pin it for the heap's lifetime.
    pub fn allocate_pinned(&mut self, object: ClrObject) -> GcId {
        let id = self.allocate(object);
        self.pinned.insert(id);
        id
    }

    /// Resolve a handle, validating its generation.
    pub fn get(&self, id: GcId) -> ClrResult<&ClrObject> {
        let slot = self.slot(id)?;
        slot.object.as_ref().ok_or_else(|| stale_error(id))
    }

    /// Resolve a handle for mutation, validating its generation.
    pub fn get_mut(&mut self, id: GcId) -> ClrResult<&mut ClrObject> {
        let slot = self.slot_mut(id)?;
        match slot.object.as_mut() {
            Some(object) => Ok(object),
            None => Err(stale_error(id)),
        }
    }

    /// Resolve a handle, or `None` when it is stale.
    #[must_use]
    pub fn try_get(&self, id: GcId) -> Option<&ClrObject> {
        self.slots
            .get(usize::try_from(id.index()).ok()?)
            .filter(|slot| slot.generation == id.generation())
            .and_then(|slot| slot.object.as_ref())
    }

    /// Keep an object alive across collections regardless of roots.
    pub fn pin(&mut self, id: GcId) -> ClrResult<()> {
        self.get(id)?;
        self.pinned.insert(id);
        Ok(())
    }

    /// Release a pin. Returns whether the object was pinned.
    pub fn unpin(&mut self, id: GcId) -> bool {
        self.pinned.remove(&id)
    }

    /// Whether an object is pinned.
    #[must_use]
    pub fn is_pinned(&self, id: GcId) -> bool {
        self.pinned.contains(&id)
    }

    /// Collect every object unreachable from `roots` (plus every pinned object).
    ///
    /// Returns what the collection did; the handles of collected objects become
    /// stale, and any later [`Self::get`] on them fails.
    pub fn collect(&mut self, roots: &[ClrValue]) -> GcStats {
        let mut marked = vec![false; self.slots.len()];
        let mut work: Vec<u32> = Vec::with_capacity(roots.len());
        for root in roots {
            push_reference(root, &mut work);
        }
        for id in &self.pinned {
            work.push(id.index());
        }

        while let Some(index) = work.pop() {
            let Some(flag) = marked.get_mut(usize::try_from(index).unwrap_or(usize::MAX)) else {
                continue;
            };
            if *flag {
                continue;
            }
            *flag = true;
            if let Some(object) = self
                .slots
                .get(usize::try_from(index).unwrap_or(usize::MAX))
                .and_then(|slot| slot.object.as_ref())
            {
                for child in object_references(object) {
                    work.push(child);
                }
            }
        }

        let mut freed = 0_usize;
        let mut live = 0_usize;
        for index in 0..self.slots.len() {
            let is_marked = marked.get(index).copied().unwrap_or(false);
            let Some(slot) = self.slots.get_mut(index) else {
                continue;
            };
            if slot.object.is_none() {
                continue;
            }
            if is_marked {
                live += 1;
                continue;
            }
            slot.object = None;
            slot.generation = slot.generation.wrapping_add(1);
            if let Ok(index) = u32::try_from(index) {
                self.free.push(index);
            }
            freed += 1;
        }

        self.collections += 1;
        let pinned = self.pinned.len();
        GcStats {
            freed,
            live,
            pinned,
            collections: self.collections,
        }
    }

    fn slot(&self, id: GcId) -> ClrResult<&Slot> {
        let index = usize::try_from(id.index())
            .map_err(|_| ClrError::heap("handle index does not fit usize"))?;
        let slot = self
            .slots
            .get(index)
            .ok_or_else(|| ClrError::heap(format!("handle {} is out of range", id.raw())))?;
        if slot.generation != id.generation() {
            return Err(stale_error(id));
        }
        Ok(slot)
    }

    fn slot_mut(&mut self, id: GcId) -> ClrResult<&mut Slot> {
        let index = usize::try_from(id.index())
            .map_err(|_| ClrError::heap("handle index does not fit usize"))?;
        let slot = self
            .slots
            .get_mut(index)
            .ok_or_else(|| ClrError::heap(format!("handle {} is out of range", id.raw())))?;
        if slot.generation != id.generation() {
            return Err(ClrError::heap(format!(
                "handle {} belongs to a collected object",
                id.raw()
            )));
        }
        Ok(slot)
    }
}

/// The error for a handle whose object was collected.
fn stale_error(id: GcId) -> ClrError {
    ClrError::heap(format!("handle {} refers to a collected object", id.raw()))
}

/// Push every reference reachable from one stack value.
fn push_reference(value: &ClrValue, work: &mut Vec<u32>) {
    match value {
        ClrValue::ObjectRef(id) => work.push(id.index()),
        ClrValue::ValueType(inner) => push_reference(inner, work),
        _ => {}
    }
}

/// The references an object holds.
fn object_references(object: &ClrObject) -> Vec<u32> {
    let mut references = Vec::new();
    match object {
        ClrObject::String(_) => {}
        ClrObject::Array(items) => {
            for item in items {
                push_reference(item, &mut references);
            }
        }
        ClrObject::Instance { fields, .. } => {
            for field in fields {
                push_reference(field, &mut references);
            }
        }
        ClrObject::Boxed(value) => push_reference(value, &mut references),
    }
    references
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: i32) -> ClrObject {
        ClrObject::Instance {
            type_id: TypeId(u32::try_from(value).unwrap_or(0)),
            fields: Vec::new(),
        }
    }

    #[test]
    fn allocate_and_read_back() {
        let mut heap = GcHeap::new();
        let id = heap.allocate(ClrObject::String("hi".to_owned()));
        assert_eq!(heap.live_count(), 1);
        assert_eq!(
            heap.get(id).expect("live object").as_str(),
            Some("hi"),
            "string round-trips"
        );
        assert_eq!(heap.allocations(), 1);
    }

    #[test]
    fn unreachable_objects_are_collected() {
        let mut heap = GcHeap::new();
        let kept = heap.allocate(ClrObject::String("kept".to_owned()));
        let dropped = heap.allocate(ClrObject::String("dropped".to_owned()));

        let stats = heap.collect(&[ClrValue::ObjectRef(kept)]);
        assert_eq!(stats.freed, 1);
        assert_eq!(stats.live, 1);
        assert!(heap.get(kept).is_ok());
        let error = heap.get(dropped).expect_err("collected handle must fail");
        assert!(error.to_string().contains("collected"), "got {error}");
    }

    #[test]
    fn collection_is_transitive_through_fields_and_arrays() {
        let mut heap = GcHeap::new();
        let leaf = heap.allocate(ClrObject::String("leaf".to_owned()));
        let array = heap.allocate(ClrObject::Array(vec![ClrValue::ObjectRef(leaf)]));
        let root = heap.allocate(ClrObject::Instance {
            type_id: TypeId(1),
            fields: vec![ClrValue::ObjectRef(array)],
        });

        // Only `root` is a root; `array` and `leaf` must survive transitively.
        let stats = heap.collect(&[ClrValue::ObjectRef(root)]);
        assert_eq!(stats.freed, 0);
        assert_eq!(stats.live, 3);
        assert!(heap.get(leaf).is_ok());
    }

    #[test]
    fn pinned_objects_survive_without_roots() {
        let mut heap = GcHeap::new();
        let pinned = heap.allocate_pinned(ClrObject::String("pinned".to_owned()));
        let free = heap.allocate(ClrObject::String("free".to_owned()));
        assert!(heap.is_pinned(pinned));

        let stats = heap.collect(&[]);
        assert_eq!(stats.freed, 1);
        assert_eq!(stats.pinned, 1);
        assert!(heap.get(pinned).is_ok());
        assert!(heap.get(free).is_err());

        assert!(heap.unpin(pinned));
        assert!(!heap.is_pinned(pinned));
        assert_eq!(heap.collect(&[]).freed, 1);
    }

    #[test]
    fn reclaimed_slot_changes_generation() {
        let mut heap = GcHeap::new();
        let first = heap.allocate(object(1));
        assert_eq!(first.index(), 0);
        assert_eq!(first.generation(), 0);
        heap.collect(&[]);

        let second = heap.allocate(object(2));
        // The free list hands the same slot back at the next generation, so the
        // old handle cannot alias the new object.
        assert_eq!(second.index(), 0);
        assert_ne!(second.generation(), first.generation());
        assert!(heap.get(first).is_err());
        assert!(heap.get(second).is_ok());
    }

    #[test]
    fn get_mut_writes_through() {
        let mut heap = GcHeap::new();
        let id = heap.allocate(ClrObject::Boxed(ClrValue::I4(1)));
        if let ClrObject::Boxed(value) = heap.get_mut(id).expect("live") {
            *value = ClrValue::I4(7);
        }
        assert_eq!(
            heap.get(id).expect("live").boxed_value(),
            Some(&ClrValue::I4(7))
        );
    }

    #[test]
    fn try_get_returns_none_for_stale_handles() {
        let mut heap = GcHeap::new();
        let id = heap.allocate(object(3));
        assert!(heap.try_get(id).is_some());
        heap.collect(&[]);
        assert!(heap.try_get(id).is_none());
        assert!(heap.try_get(GcId::new(9999, 0)).is_none());
    }
}
