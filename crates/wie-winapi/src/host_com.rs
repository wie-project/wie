//! Shared guest-memory COM vtable allocator for host-builtin COM interfaces.
//!
//! Allocates a single coherent guest heap block containing an N-slot vtable
//! followed by the COM object header (whose first `u64` points back at the
//! vtable), matching the layout used by `d3d9` and `dinput8`.
//!
//! Two slot encodings live here because the interface id space is split: the
//! `u8` [`HostComIface`] table (one iface byte in the dense COM window) and the
//! `u16` extended table ([`alloc_ext_com_object`], the Tier 5 stacks that would
//! not fit in 256 ids). Both produce the same object layout, so a handler
//! written against one works against the other.

use anyhow::{Context as _, Result};

use crate::WinApiState;
use crate::fake_va::{HostComIface, encode_com_host, encode_ext_com};
use crate::guest_memory::write_u64;

/// Allocate a guest COM object for `iface` with `num_slots` vtable entries.
///
/// Returns `Ok(object_va)`, or `Ok(0)` if the guest heap is exhausted.
pub(crate) fn alloc_host_com_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    iface: HostComIface,
    num_slots: usize,
) -> Result<u64> {
    let vtable_bytes = num_slots
        .checked_mul(8)
        .context("COM vtable size overflow")?;
    let total_bytes = vtable_bytes
        .checked_add(16)
        .context("COM allocation size overflow")?;
    let vtable_va = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, total_bytes as u64);
    if vtable_va == 0 {
        return Ok(0);
    }
    for slot in 0..num_slots {
        let slot_u8 = u8::try_from(slot).context("COM slot index exceeds u8")?;
        let slot_va = vtable_va
            .checked_add((slot as u64).saturating_mul(8))
            .context("COM vtable slot VA overflow")?;
        write_u64(engine, slot_va, encode_com_host(iface, slot_u8))?;
    }
    let object_va = vtable_va
        .checked_add(vtable_bytes as u64)
        .context("COM object VA overflow")?;
    // First qword of the COM object is the lpVtbl pointer.
    write_u64(engine, object_va, vtable_va)?;
    write_u64(engine, object_va.saturating_add(8), 0)?;
    Ok(object_va)
}

/// Allocate a guest COM object for the extended-COM interface `iface_id` with
/// `num_slots` vtable entries.
///
/// The extended counterpart of [`alloc_host_com_object`]: same vtable + header
/// layout, but each slot carries [`encode_ext_com`] instead of a dense
/// `HostComIface` address, so the interface id space is the 12-bit extended one
/// (4,096 ids) rather than the dense window's single byte.
///
/// Returns `Ok(object_va)`, or `Ok(0)` if the guest heap is exhausted.
#[cfg_attr(not(test), allow(dead_code))] // Tier 5 modules land on this next
pub(crate) fn alloc_ext_com_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    iface_id: u16,
    num_slots: u8,
) -> Result<u64> {
    let num_slots = usize::from(num_slots);
    let vtable_bytes = num_slots
        .checked_mul(8)
        .context("COM vtable size overflow")?;
    let total_bytes = vtable_bytes
        .checked_add(16)
        .context("COM allocation size overflow")?;
    let vtable_va = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, total_bytes as u64);
    if vtable_va == 0 {
        return Ok(0);
    }
    for slot in 0..num_slots {
        let slot_u8 = u8::try_from(slot).context("COM slot index exceeds u8")?;
        let slot_va = vtable_va
            .checked_add((slot as u64).saturating_mul(8))
            .context("COM vtable slot VA overflow")?;
        write_u64(engine, slot_va, encode_ext_com(iface_id, slot_u8))?;
    }
    let object_va = vtable_va
        .checked_add(vtable_bytes as u64)
        .context("COM object VA overflow")?;
    // First qword of the COM object is the lpVtbl pointer.
    write_u64(engine, object_va, vtable_va)?;
    write_u64(engine, object_va.saturating_add(8), 0)?;
    Ok(object_va)
}

/// `AddRef`/`Release` bookkeeping for a host-builtin COM object.
///
/// Every COM surface WIE builds repeats the same rule — objects start at one
/// reference, `AddRef` saturates instead of wrapping, `Release` reports whether
/// the last reference went — so it lives here once. The counter is plain `u32`
/// rather than atomic because a host object is only ever touched under the
/// `WinApiState` mutex.
#[cfg_attr(not(test), allow(dead_code))] // Tier 5 modules land on this next
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ComRefCounter {
    refs: u32,
}

#[cfg_attr(not(test), allow(dead_code))]
impl ComRefCounter {
    /// A newly created object: one reference held by the caller.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { refs: 1 }
    }

    /// Current reference count.
    #[must_use]
    pub(crate) const fn count(self) -> u32 {
        self.refs
    }

    /// `AddRef`: increment and return the new count (saturating at `u32::MAX`,
    /// which a guest cannot reach but which must not wrap to zero either).
    pub(crate) fn add_ref(&mut self) -> u32 {
        self.refs = self.refs.saturating_add(1);
        self.refs
    }

    /// `Release`: decrement and report whether this was the last reference.
    ///
    /// Releasing a zero-count object keeps it at zero and reports `true`, so a
    /// double `Release` frees nothing twice.
    pub(crate) fn release(&mut self) -> bool {
        if self.refs <= 1 {
            self.refs = 0;
            true
        } else {
            self.refs -= 1;
            false
        }
    }
}

/// `IID` comparison for a `QueryInterface` table: byte equality, which is what
/// a GUID compare is.
#[cfg_attr(not(test), allow(dead_code))] // Tier 5 modules land on this next
#[must_use]
pub(crate) fn guid_eq(iid: &[u8; 16], guid: &[u8; 16]) -> bool {
    iid == guid
}

/// Resolve `iid` against a `(iid, slot)` table: the vtable slot a
/// `QueryInterface` must hand back, or `None` for `E_NOINTERFACE`.
///
/// Tables are short (an interface and the base interfaces it answers for), and
/// a linear scan keeps them readable — the shape a Tier 5 module writes once per
/// interface instead of a hand-rolled chain of `if`s.
#[cfg_attr(not(test), allow(dead_code))] // Tier 5 modules land on this next
#[must_use]
pub(crate) fn query_interface(table: &[([u8; 16], u8)], iid: &[u8; 16]) -> Option<u8> {
    table
        .iter()
        .find(|(entry, _)| guid_eq(iid, entry))
        .map(|(_, slot)| *slot)
}

/// The guest memory form of a GUID whose last eight bytes are `tail`.
pub(crate) const fn guid(data1: u32, data2: u16, data3: u16, tail: u64) -> [u8; 16] {
    let [a, b, c, d] = data1.to_le_bytes();
    let [e, f] = data2.to_le_bytes();
    let [g, h] = data3.to_le_bytes();
    let [i, j, k, l, m, n, o, p] = tail.to_be_bytes();
    [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p]
}

/// Standard `IID_IUnknown` = `{00000000-0000-0000-C000-000000000046}`.
pub(crate) const IID_IUNKNOWN: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// Standard `IID_IClassFactory` = `{00000001-0000-0000-C000-000000000046}`.
pub(crate) const IID_ICLASSFACTORY: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// Parse a `"{Prefix}::SlotNNN"` COM dispatch name into `(prefix, slot)`.
#[must_use]
pub(crate) fn parse_com_slot(name: &str) -> Option<(&str, u8)> {
    let (prefix, rest) = name.split_once("::Slot")?;
    let slot = rest.parse::<u8>().ok()?;
    Some((prefix, slot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_va::{
        COM_EXT_BASE, EXT_COM_D3D11_BASE, EXT_COM_D3D12_BASE, decode, decode_ext_com,
        encode_ext_com,
    };
    use crate::guest_memory::read_u64;
    use crate::test_support::{test_engine_pages_only, test_state_with_bump_heap};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// The fixture heap's guest control block, whose first qword is the bump
    /// cursor. A fresh fixture leaves it zeroed, and a zero cursor is an
    /// exhausted heap — every allocation would answer `Ok(0)`.
    const HEAP_BASE: u64 = 0x2000;

    /// Test engine + state with the guest heap's bump cursor seeded.
    fn setup() -> (IcedCpu, crate::WinApiState) {
        let mut engine = test_engine_pages_only();
        engine
            .mem_write(HEAP_BASE, &HEAP_BASE.to_le_bytes())
            .expect("seed bump cursor");
        (engine, test_state_with_bump_heap())
    }

    /// Read the vtable pointer a COM object starts with.
    fn vtable_of(engine: &mut dyn wie_cpu::CpuEngine, object_va: u64) -> u64 {
        read_u64(engine, object_va).expect("object header is readable")
    }

    #[test]
    fn ext_com_object_writes_one_encoded_slot_per_vtable_entry() {
        let (mut engine, mut state) = setup();
        let iface = EXT_COM_D3D11_BASE + 1;
        let slots = 5_u8;
        let object = alloc_ext_com_object(&mut engine, &mut state, iface, slots)
            .expect("extended COM allocation");
        assert_ne!(object, 0, "the test heap has room");

        let vtable = vtable_of(&mut engine, object);
        assert_ne!(vtable, 0);
        for slot in 0..slots {
            let slot_va = vtable + u64::from(slot) * 8;
            let entry = read_u64(&mut engine, slot_va).expect("vtable entry is readable");
            assert_eq!(
                entry,
                encode_ext_com(iface, slot),
                "vtable slot {slot} must carry the encoded (iface, slot) address"
            );
            assert_eq!(
                decode_ext_com(entry),
                Some((iface, slot)),
                "the runtime decodes each slot back to its interface and method"
            );
        }
        // The header's second qword stays zero (the object's own state word).
        let word = read_u64(&mut engine, object + 8).expect("header is readable");
        assert_eq!(word, 0);
    }

    #[test]
    fn ext_com_objects_get_distinct_vtables() {
        let (mut engine, mut state) = setup();
        let first = alloc_ext_com_object(&mut engine, &mut state, EXT_COM_D3D11_BASE, 3)
            .expect("first allocation");
        let second = alloc_ext_com_object(&mut engine, &mut state, EXT_COM_D3D12_BASE, 3)
            .expect("second allocation");
        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_ne!(first, second, "each object owns its own block");
        let first_vtable = vtable_of(&mut engine, first);
        let second_vtable = vtable_of(&mut engine, second);
        assert_ne!(first_vtable, second_vtable);
        // Slot 0 of each decodes to its own interface: the two tables never alias.
        let a = read_u64(&mut engine, first_vtable).expect("slot is readable");
        let b = read_u64(&mut engine, second_vtable).expect("slot is readable");
        assert_eq!(decode_ext_com(a), Some((EXT_COM_D3D11_BASE, 0)));
        assert_eq!(decode_ext_com(b), Some((EXT_COM_D3D12_BASE, 0)));
    }

    #[test]
    fn ext_com_slots_stay_out_of_the_dense_com_decoder() {
        // The two windows share one host-stop range; no address may be valid in
        // both decoders, or a Tier 5 call could dispatch as a D3D9 method.
        let (mut engine, mut state) = setup();
        let object = alloc_ext_com_object(&mut engine, &mut state, EXT_COM_D3D11_BASE, 4)
            .expect("extended COM allocation");
        let vtable = vtable_of(&mut engine, object);
        for slot in 0..4_u64 {
            let entry = read_u64(&mut engine, vtable + slot * 8).expect("vtable entry");
            assert!(entry >= COM_EXT_BASE);
            assert!(
                decode(entry).is_none(),
                "an extended slot must not decode as a dense fake VA"
            );
            assert!(decode_ext_com(entry).is_some());
        }
    }

    #[test]
    fn a_zero_slot_ext_com_object_is_header_only() {
        let (mut engine, mut state) = setup();
        let object = alloc_ext_com_object(&mut engine, &mut state, EXT_COM_D3D11_BASE, 0)
            .expect("header-only allocation");
        assert_ne!(object, 0);
        let vtable = vtable_of(&mut engine, object);
        assert_ne!(vtable, 0, "even an empty vtable has an address");
    }

    #[test]
    fn com_ref_counter_counts_like_iunknown() {
        let mut refs = ComRefCounter::new();
        assert_eq!(refs.count(), 1, "a new object holds one reference");
        assert_eq!(refs.add_ref(), 2);
        assert_eq!(refs.add_ref(), 3);
        assert!(!refs.release(), "3 -> 2 is not the last reference");
        assert!(!refs.release(), "2 -> 1 is not the last reference");
        assert!(refs.release(), "1 -> 0 is the last reference");
        assert_eq!(refs.count(), 0);
        // A double Release reports the object as dead again instead of wrapping.
        assert!(refs.release());
        assert_eq!(refs.count(), 0);
        // AddRef after death revives to one, which is what a re-AddRef'd object does.
        assert_eq!(refs.add_ref(), 1);
    }

    #[test]
    fn com_ref_counter_saturates_instead_of_wrapping() {
        let mut refs = ComRefCounter::new();
        refs.refs = u32::MAX;
        assert_eq!(refs.add_ref(), u32::MAX, "AddRef must not wrap to zero");
        assert!(!refs.release(), "a huge count is not the last reference");
    }

    #[test]
    fn query_interface_table_resolves_the_ids_it_lists() {
        let mut other = IID_ICLASSFACTORY;
        other[0] = 0x42;
        let table = [
            (IID_IUNKNOWN, 0_u8),
            (IID_ICLASSFACTORY, 3_u8),
            (other, 5_u8),
        ];
        assert_eq!(query_interface(&table, &IID_IUNKNOWN), Some(0));
        assert_eq!(query_interface(&table, &IID_ICLASSFACTORY), Some(3));
        assert_eq!(query_interface(&table, &other), Some(5));
        // Close but not equal: one differing byte is E_NOINTERFACE.
        let mut almost = IID_ICLASSFACTORY;
        almost[15] ^= 0xFF;
        assert_eq!(query_interface(&table, &almost), None);
        assert!(!guid_eq(&IID_IUNKNOWN, &almost));
        assert!(guid_eq(&IID_IUNKNOWN, &IID_IUNKNOWN));
        // An empty table never answers.
        assert_eq!(query_interface(&[], &IID_IUNKNOWN), None);
    }
}
