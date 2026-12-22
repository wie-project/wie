//! Host-side maintenance of the guest I/O handle table.
//!
//! Paired with the guest helpers installed by `wie-runtime::guest_io`.
//!
//! The table publishes a handle's **length and cursor** so the guest-side
//! SetFilePointer/GetFileSize acceleration can answer without a host stop. It
//! does *not* publish the file's bytes: that mirror was removed once it was
//! measured to serve nothing (see `register_open_file`).

use crate::WinApiState;
use crate::guest_memory::write_u64;
use anyhow::Result;

/// Maximum simultaneously accelerated open files (must match guest helper).
pub const GUEST_IO_MAX_SLOTS: usize = 128;

/// Bytes per slot (must match guest helper).
pub const GUEST_IO_SLOT_SIZE: usize = 40;

/// `FILE_WRITE_DATA | FILE_APPEND_DATA`.
const FILE_WRITE_ANY: u32 = 0x2 | 0x4;

/// Slot flag: valid for guest fast path.
pub const GUEST_IO_FLAG_VALID: u64 = 1;

/// Publishes an open file into the guest handle table.
///
/// Only one nothing can be written through: the table's size is the file's as
/// of the last host call on the handle, and a file that is being written, maybe
/// by another process too, needs the real one.
pub fn register_open_file(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    handle: u64,
) -> Result<()> {
    let file_io = &mut state.file_io;
    let (Some(cfg), Some(file)) = (&mut file_io.guest_io, file_io.open_files.get_mut(&handle))
    else {
        return Ok(());
    };
    if file.granted_access & FILE_WRITE_ANY != 0 {
        return Ok(());
    }
    let size = file.size();
    if size == 0 {
        return Ok(());
    }
    let slot = cfg.used_slots.trailing_ones();
    let Some(slot_va) = usize::try_from(slot)
        .ok()
        .filter(|&slot| slot < GUEST_IO_MAX_SLOTS)
        .and_then(|slot| slot_va_at(cfg.table_va, slot))
    else {
        tracing::debug!(handle, "guest I/O handle table full; host path only");
        return Ok(());
    };
    // The unused data pointer at +8 is 0.
    let fields = [handle, 0, size, file.cursor, GUEST_IO_FLAG_VALID];
    let mut bytes = [0_u8; GUEST_IO_SLOT_SIZE];
    for (to, field) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(fields) {
        *to = field.to_le_bytes();
    }
    engine.mem_write(slot_va, &bytes)?;
    cfg.used_slots |= 1 << slot;
    file.guest_slot_index = Some(slot);
    Ok(())
}

/// Clears a handle from the guest table.
pub fn unregister_open_file(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    handle: u64,
) -> Result<()> {
    let file_io = &mut state.file_io;
    let (Some(cfg), Some(slot)) = (
        &mut file_io.guest_io,
        file_io
            .open_files
            .get_mut(&handle)
            .and_then(|file| file.guest_slot_index.take()),
    ) else {
        return Ok(());
    };
    cfg.used_slots &= !(1 << slot);
    let Some(slot_va) = usize::try_from(slot)
        .ok()
        .and_then(|slot| slot_va_at(cfg.table_va, slot))
    else {
        return Ok(());
    };
    engine
        .mem_write(slot_va, &[0_u8; GUEST_IO_SLOT_SIZE])
        .map_err(Into::into)
}

/// Publishes only the size of `handle` into the guest table. For a sibling
/// handle whose bytes another handle just changed: its cursor is the guest's
/// (the seek stub moves it without a host stop), so it must not be overwritten.
pub fn sync_slot_size_from_host(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    handle: u64,
) -> Result<()> {
    let Some(file) = state.file_io.open_files.get(&handle) else {
        return Ok(());
    };
    let (Some(slot_i), Some(cfg)) = (file.guest_slot_index, state.file_io.guest_io.as_ref()) else {
        return Ok(());
    };
    let Some(slot_va) = usize::try_from(slot_i)
        .ok()
        .and_then(|slot| slot_va_at(cfg.table_va, slot))
    else {
        return Ok(());
    };
    write_u64(engine, slot_va.wrapping_add(16), file.size())
}

/// Syncs the guest table's cursor/size for a handle from host state.
///
/// These two u64 writes are the whole payload: the guest-side SetFilePointer /
/// GetFileSize acceleration reads them and answers without a host stop. No file
/// bytes are copied — that mirror was removed once it was measured to serve
/// nothing (see `register_open_file`).
pub fn sync_slot_from_host(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    handle: u64,
) -> Result<()> {
    let Some(file) = state.file_io.open_files.get_mut(&handle) else {
        return Ok(());
    };
    let Some(slot_i) = file.guest_slot_index else {
        return Ok(());
    };
    let Some(cfg) = state.file_io.guest_io.as_ref() else {
        return Ok(());
    };
    let Ok(slot_usize) = usize::try_from(slot_i) else {
        return Ok(());
    };
    let Some(slot_va) = slot_va_at(cfg.table_va, slot_usize) else {
        return Ok(());
    };
    write_u64(engine, slot_va.wrapping_add(16), file.size())?;
    write_u64(engine, slot_va.wrapping_add(24), file.cursor)?;
    Ok(())
}

fn slot_va_at(table_va: u64, index: usize) -> Option<u64> {
    let offset = index.checked_mul(GUEST_IO_SLOT_SIZE)?;
    let offset_u64 = u64::try_from(offset).ok()?;
    table_va.checked_add(offset_u64)
}

/// Pulls cursor from guest table into host `OpenGuestFile` (before host fallback I/O).
pub fn sync_host_cursor_from_guest(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    handle: u64,
) -> Result<()> {
    let Some(cfg) = state.file_io.guest_io.as_ref() else {
        return Ok(());
    };
    let Some(file) = state.file_io.open_files.get_mut(&handle) else {
        return Ok(());
    };
    let Some(slot_i) = file.guest_slot_index else {
        return Ok(());
    };
    let Ok(slot_usize) = usize::try_from(slot_i) else {
        return Ok(());
    };
    let Some(slot_va) = slot_va_at(cfg.table_va, slot_usize) else {
        return Ok(());
    };
    let mut cursor_bytes = [0_u8; 8];
    engine.mem_read(slot_va.wrapping_add(24), &mut cursor_bytes)?;
    file.cursor = u64::from_le_bytes(cursor_bytes);
    Ok(())
}
