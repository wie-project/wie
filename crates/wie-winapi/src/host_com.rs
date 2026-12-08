//! Shared guest-memory COM vtable allocator for host-builtin COM interfaces.
//!
//! Allocates a single coherent guest heap block containing an N-slot vtable
//! followed by the COM object header (whose first `u64` points back at the
//! vtable), matching the layout used by `d3d9` and `dinput8`.

use anyhow::{Context as _, Result};

use crate::WinApiState;
use crate::fake_va::{HostComIface, encode_com_host};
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
