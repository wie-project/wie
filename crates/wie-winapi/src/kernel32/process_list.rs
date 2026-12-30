//! The processes of the guest machine, as a program sees them: Toolhelp
//! snapshots, `SystemProcessInformation` and the facts a process handle answers.
//!
//! The machine is one `wie` run. Its processes are the sessions of this host
//! process (`crate::sync_obj::running_processes`); a second `wie` run is another
//! machine, whose processes this one can neither open nor see.

use super::{
    Context, ERROR_BAD_LENGTH, ERROR_INVALID_HANDLE, ERROR_NO_MORE_FILES, HandlerContext, Result,
    WinApiHandlerResult,
};
use crate::KernelObject;
use crate::state::WinApiState;
use crate::sync_obj::{ProcessFacts, ProcessObject};
use std::sync::{Arc, Mutex, PoisonError};

/// `(HANDLE)-1`: the calling process.
const CURRENT_PROCESS: u64 = u64::MAX;
/// `TH32CS_INHERIT`: the snapshot handle goes to the caller's children.
const TH32CS_INHERIT: u64 = 0x8000_0000;
/// `NORMAL_PRIORITY_CLASS` as a base priority.
const NORMAL_BASE_PRIORITY: u32 = 8;

/// One process of the machine, copied when it was listed.
#[derive(Debug, Clone)]
pub struct ProcessEntry {
    pid: u32,
    parent_pid: u32,
    /// File name of the program, without its folder.
    name: String,
    created: u64,
    memory: wie_cpu::MemoryUsage,
}

/// What `CreateToolhelp32Snapshot` returned a handle to.
#[derive(Debug)]
pub struct ProcessSnapshot {
    entries: Vec<ProcessEntry>,
    /// The entry the next `Process32Next` answers.
    next: Mutex<usize>,
    /// The module the next `Module32Next` answers.
    next_module: Mutex<usize>,
}

/// Every process that runs now, in pid order.
fn processes() -> Vec<ProcessEntry> {
    crate::sync_obj::running_processes()
        .iter()
        .filter_map(|process| {
            let facts = process.facts.get()?;
            Some(ProcessEntry {
                pid: process.pid,
                parent_pid: facts.parent_pid,
                name: crate::vfs::guest_basename(&facts.image_path).to_owned(),
                created: facts.created,
                memory: facts.memory_usage(),
            })
        })
        .collect()
}

/// The process `handle` names, when it is not the calling one.
pub(crate) fn other_process(state: &WinApiState, handle: u64) -> Option<Arc<ProcessObject>> {
    if handle == CURRENT_PROCESS {
        return None;
    }
    state
        .kernel
        .sync
        .process_by_handle(handle)
        .filter(|process| process.pid != state.process.process_id)
}

/// What is known of the process `handle` names, the calling one included.
pub(crate) fn with_process_facts<T>(
    state: &WinApiState,
    handle: u64,
    read: impl FnOnce(&ProcessFacts) -> T,
) -> Option<T> {
    let process = match other_process(state, handle) {
        Some(other) => other,
        None => state.kernel.sync.own_process()?,
    };
    process.facts.get().map(read)
}

/// The program file of the process `handle` names.
pub(crate) fn process_image_path(state: &WinApiState, handle: u64) -> String {
    other_process(state, handle)
        .and_then(|process| Some(process.facts.get()?.image_path.clone()))
        .unwrap_or_else(|| state.process.main_module_path.clone())
}

/// `HANDLE CreateToolhelp32Snapshot(DWORD dwFlags, DWORD th32ProcessID)`.
///
/// shortcut: a snapshot holds processes, and the modules of the calling one,
/// whatever `dwFlags` asks for; add threads when a program calls `Thread32First`.
pub fn handle_create_toolhelp32_snapshot(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let flags = ctx.engine.read_rcx()?;
    let snapshot = Arc::new(ProcessSnapshot {
        entries: processes(),
        next: Mutex::new(0),
        next_module: Mutex::new(0),
    });
    let sync = &mut ctx.state.kernel.sync;
    let handle = sync.insert(KernelObject::ProcessSnapshot(snapshot));
    sync.set_inheritable(handle, flags & TH32CS_INHERIT != 0);
    ctx.finish(handle)
}

/// `Process32First` / `Process32FirstW`.
pub fn handle_process32_first(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    process32(ctx, wide, true)
}

/// `Process32Next` / `Process32NextW`.
pub fn handle_process32_next(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    process32(ctx, wide, false)
}

/// `Module32FirstW` / `Module32NextW`: `MODULEENTRY32W` is 1080 bytes on x64.
pub fn handle_module32_w(ctx: &mut HandlerContext<'_>, first: bool) -> Result<WinApiHandlerResult> {
    const SIZE: u32 = 1080;
    let handle = ctx.engine.read_rcx()?;
    let entry_va = ctx.engine.read_rdx()?;
    let Some(KernelObject::ProcessSnapshot(snapshot)) = ctx.state.kernel.sync.object(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let snapshot = Arc::clone(snapshot);
    if super::read_u32(ctx.engine, entry_va)? < SIZE {
        ctx.state.set_last_error(ERROR_BAD_LENGTH);
        return ctx.finish(0);
    }
    let mut next = snapshot
        .next_module
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if first {
        *next = 0;
    }
    let Some((base, size, path)) = super::module::nth_module(ctx.state, ctx.environment, *next)
    else {
        ctx.state.set_last_error(ERROR_NO_MORE_FILES);
        return ctx.finish(0);
    };
    *next += 1;
    let mut out = vec![0; usize::try_from(SIZE)?];
    put(&mut out, 0, &SIZE.to_le_bytes());
    put(&mut out, 4, &1_u32.to_le_bytes()); // th32ModuleID
    put(&mut out, 8, &ctx.state.process.process_id.to_le_bytes());
    put(&mut out, 24, &base.to_le_bytes());
    put(
        &mut out,
        32,
        &u32::try_from(size).unwrap_or(0).to_le_bytes(),
    );
    put(&mut out, 40, &base.to_le_bytes()); // hModule
    let text = |text: &str, most: usize| -> Vec<u8> {
        let units = text.encode_utf16().take(most - 1);
        units.flat_map(u16::to_le_bytes).collect()
    };
    let name = path.rsplit('\\').next().unwrap_or(&path);
    put(&mut out, 48, &text(name, 256));
    put(&mut out, 560, &text(&path, MAX_PATH));
    ctx.engine
        .mem_write(entry_va, &out)
        .context("failed to write MODULEENTRY32W")?;
    ctx.finish(1)
}

/// `Module32First` / `Module32Next`: ANSI `MODULEENTRY32` (568 bytes on x64).
pub fn handle_module32_a(ctx: &mut HandlerContext<'_>, first: bool) -> Result<WinApiHandlerResult> {
    const SIZE: u32 = 568;
    let handle = ctx.engine.read_rcx()?;
    let entry_va = ctx.engine.read_rdx()?;
    let Some(KernelObject::ProcessSnapshot(snapshot)) = ctx.state.kernel.sync.object(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let snapshot = Arc::clone(snapshot);
    if super::read_u32(ctx.engine, entry_va)? < SIZE {
        ctx.state.set_last_error(ERROR_BAD_LENGTH);
        return ctx.finish(0);
    }
    let mut next = snapshot
        .next_module
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if first {
        *next = 0;
    }
    let Some((base, size, path)) = super::module::nth_module(ctx.state, ctx.environment, *next)
    else {
        ctx.state.set_last_error(ERROR_NO_MORE_FILES);
        return ctx.finish(0);
    };
    *next += 1;
    let mut out = vec![0; usize::try_from(SIZE)?];
    put(&mut out, 0, &SIZE.to_le_bytes());
    put(&mut out, 4, &1_u32.to_le_bytes()); // th32ModuleID
    put(&mut out, 8, &ctx.state.process.process_id.to_le_bytes());
    put(&mut out, 24, &base.to_le_bytes());
    put(
        &mut out,
        32,
        &u32::try_from(size).unwrap_or(0).to_le_bytes(),
    );
    put(&mut out, 40, &base.to_le_bytes()); // hModule
    let name = path.rsplit('\\').next().unwrap_or(&path);
    let name_bytes = name.as_bytes();
    put(&mut out, 48, &name_bytes[..name_bytes.len().min(255)]);
    let path_bytes = path.as_bytes();
    put(
        &mut out,
        304,
        &path_bytes[..path_bytes.len().min(MAX_PATH - 1)],
    );
    ctx.engine
        .mem_write(entry_va, &out)
        .context("failed to write MODULEENTRY32")?;
    ctx.finish(1)
}

fn process32(ctx: &mut HandlerContext<'_>, wide: bool, first: bool) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let entry_va = ctx.engine.read_rdx()?;
    let Some(KernelObject::ProcessSnapshot(snapshot)) = ctx.state.kernel.sync.object(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let snapshot = Arc::clone(snapshot);
    let blank = blank_process_entry32(wide);
    if u64::from(super::read_u32(ctx.engine, entry_va)?) < u64::try_from(blank.len())? {
        ctx.state.set_last_error(ERROR_BAD_LENGTH);
        return ctx.finish(0);
    }
    let mut next = snapshot.next.lock().unwrap_or_else(PoisonError::into_inner);
    if first {
        *next = 0;
    }
    let Some(entry) = snapshot.entries.get(*next) else {
        ctx.state.set_last_error(ERROR_NO_MORE_FILES);
        return ctx.finish(0);
    };
    ctx.engine
        .mem_write(entry_va, &process_entry32(entry, wide))
        .context("failed to write PROCESSENTRY32")?;
    *next += 1;
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// `szExeFile` of a `PROCESSENTRY32`, and its length in characters.
const EXE_FILE_OFFSET: usize = 44;
const MAX_PATH: usize = 260;

/// `PROCESSENTRY32W` is 568 bytes on x64, `PROCESSENTRY32` 304.
fn blank_process_entry32(wide: bool) -> Vec<u8> {
    vec![0; if wide { 568 } else { 304 }]
}

/// The bytes of one `PROCESSENTRY32`, `dwSize` included.
fn process_entry32(entry: &ProcessEntry, wide: bool) -> Vec<u8> {
    let mut out = blank_process_entry32(wide);
    let size = u32::try_from(out.len()).unwrap_or(0);
    put(&mut out, 0, &size.to_le_bytes());
    put(&mut out, 8, &entry.pid.to_le_bytes());
    put(&mut out, 28, &THREADS.to_le_bytes());
    put(&mut out, 32, &entry.parent_pid.to_le_bytes());
    put(&mut out, 36, &NORMAL_BASE_PRIORITY.to_le_bytes());
    let name = if wide {
        let units = entry.name.encode_utf16().take(MAX_PATH - 1);
        units.flat_map(u16::to_le_bytes).collect()
    } else {
        let mut name = crate::vfs::encode_acp(&entry.name);
        name.truncate(MAX_PATH - 1);
        name
    };
    put(&mut out, EXE_FILE_OFFSET, &name);
    out
}

/// Threads a listed process reports.
///
/// shortcut: always its primary thread alone; count them when a program shows
/// the threads of another process.
const THREADS: u32 = 1;

/// Byte widths of an x64 `SYSTEM_PROCESS_INFORMATION` and of the
/// `SYSTEM_THREAD_INFORMATION` records that follow it.
const PROCESS_RECORD: usize = 256;
const THREAD_RECORD: usize = 80;

/// `SystemProcessInformation` for a buffer at `base`: one record per process,
/// each followed by its threads and its name.
pub(crate) fn system_process_information(base: u64) -> Vec<u8> {
    process_records(&processes(), base)
}

fn process_records(entries: &[ProcessEntry], base: u64) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let name: Vec<u8> = entry
            .name
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let name_at = PROCESS_RECORD + THREAD_RECORD;
        // The name ends with a NUL its length leaves out; records are 8-aligned.
        let size = (name_at + name.len() + 2).next_multiple_of(8);
        let name_len = u16::try_from(name.len()).unwrap_or(0);
        let name_va = base.wrapping_add(u64::try_from(out.len() + name_at).unwrap_or(0));
        let last = index + 1 == entries.len();
        let next = if last {
            0
        } else {
            u32::try_from(size).unwrap_or(0)
        };
        let pid = u64::from(entry.pid);

        let mut record = vec![0_u8; size];
        put(&mut record, 0, &next.to_le_bytes());
        put(&mut record, 4, &THREADS.to_le_bytes());
        put(&mut record, 8, &entry.memory.resident.to_le_bytes()); // WorkingSetPrivateSize
        put(&mut record, 20, &THREADS.to_le_bytes()); // NumberOfThreadsHighWatermark
        put(&mut record, 32, &entry.created.to_le_bytes());
        put(&mut record, 56, &name_len.to_le_bytes());
        put(&mut record, 58, &name_len.saturating_add(2).to_le_bytes());
        put(&mut record, 64, &name_va.to_le_bytes());
        put(&mut record, 72, &NORMAL_BASE_PRIORITY.to_le_bytes());
        put(&mut record, 80, &pid.to_le_bytes());
        put(&mut record, 88, &u64::from(entry.parent_pid).to_le_bytes());
        put(&mut record, 100, &super::FAKE_SESSION_ID.to_le_bytes());
        for offset in [136, 144] {
            put(&mut record, offset, &entry.memory.resident.to_le_bytes()); // working set
        }
        // Virtual size, page file use, both with their peaks, and private pages.
        for offset in [112, 120, 184, 192, 200] {
            put(&mut record, offset, &entry.memory.committed.to_le_bytes());
        }
        let thread = PROCESS_RECORD;
        let tid = u64::from(crate::thread::session_primary_tid(entry.pid));
        put(&mut record, thread + 16, &entry.created.to_le_bytes());
        put(&mut record, thread + 40, &pid.to_le_bytes());
        put(&mut record, thread + 48, &tid.to_le_bytes());
        put(
            &mut record,
            thread + 56,
            &NORMAL_BASE_PRIORITY.to_le_bytes(),
        );
        put(
            &mut record,
            thread + 60,
            &NORMAL_BASE_PRIORITY.to_le_bytes(),
        );
        put(&mut record, thread + 68, &5_u32.to_le_bytes()); // StateWait
        put(&mut record, name_at, &name);
        out.append(&mut record);
    }
    out
}

/// Copy `bytes` to `at`; a record is always built large enough for its fields.
fn put(record: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(field) = record.get_mut(at..at + bytes.len()) {
        field.copy_from_slice(bytes);
    }
}

#[cfg(test)]
#[expect(clippy::indexing_slicing, reason = "tests index records they sized")]
mod tests {
    use super::*;

    fn entry(pid: u32, name: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent_pid: 7,
            name: name.to_owned(),
            created: 9,
            memory: wie_cpu::MemoryUsage::default(),
        }
    }

    #[test]
    fn process_entry32_has_the_sdk_layout() {
        let wide = process_entry32(&entry(5, "ab"), true);
        assert_eq!(wide.len(), 568);
        assert_eq!(wide[0..4], 568_u32.to_le_bytes());
        assert_eq!(wide[8], 5);
        assert_eq!(wide[32], 7);
        assert_eq!(wide[44..50], [b'a', 0, b'b', 0, 0, 0]);
        let narrow = process_entry32(&entry(5, &"x".repeat(400)), false);
        assert_eq!(narrow.len(), 304);
        assert_eq!((narrow[302], narrow[303]), (b'x', 0), "always terminated");
    }

    #[test]
    fn process_records_link_to_each_other_and_to_their_names() {
        let base = 0x1000_u64;
        let out = process_records(&[entry(5, "one.exe"), entry(6, "b")], base);
        let next = usize::from(u16::from_le_bytes([out[0], out[1]]));
        assert_eq!(next % 8, 0);
        assert_eq!((out[80], out[next + 80]), (5, 6));
        assert_eq!(out[next..next + 4], [0; 4], "the last record ends the list");
        let name_va = u64::from_le_bytes(out[next + 64..next + 72].try_into().unwrap());
        let at = usize::try_from(name_va - base).unwrap();
        assert_eq!(out[at..at + 2], [b'b', 0]);
        assert_eq!(out[next + 56], 2);
    }
}
