//! Handles modern non-graphics Windows audio & multimedia host builtins:
//! `AVRT.dll`, `MMDEVAPI.dll`, `AUDIOSES.dll`, and `DSOUND.dll`.
//!
//! Host strategy: pure Rust (zero `unsafe`).
//! * `AVRT.dll` (MMCSS) tracks live task handles so audio threads (`AvSetMmThreadCharacteristicsW/A`,
//!   `AvSetMmThreadPriority`, `AvRevertMmThreadCharacteristics`) succeed cleanly.
//! * `MMDEVAPI.dll` / `AUDIOSES.dll` / `DSOUND.dll` answer device enumeration and
//!   creation honestly (`E_NOINTERFACE` / `DSERR_NODRIVER` when no DirectSound
//!   buffer is attached, empty/default enumeration) so games, SDL2, Electron, and
//!   audio frameworks probe and fall back to `winmm` cleanly without crashing.

use ahash::{HashMap, HashMapExt};
use anyhow::Result;

use crate::guest_memory::{write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOINTERFACE: u64 = 0x8000_4002;
const DSERR_NODRIVER: u64 = 0x8878_0078;
const FIRST_AVRT_HANDLE: u64 = 0x5600_0001;

/// Live handle table for `avrt.dll` / `mmdevapi.dll` / `dsound.dll`.
#[derive(Debug)]
pub struct AudioState {
    avrt_tasks: HashMap<u64, u32>,
    next_handle: u64,
}

impl Default for AudioState {
    fn default() -> Self {
        Self {
            avrt_tasks: HashMap::new(),
            next_handle: FIRST_AVRT_HANDLE,
        }
    }
}

impl AudioState {
    fn alloc_task(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        self.avrt_tasks.insert(h, 0);
        h
    }
}

crate::soft_dispatch::soft_exports! {
    // AVRT.dll (Multimedia Class Scheduler Service)
    ("avrevertmmthreadcharacteristics", handle_av_revert),
    ("avsetmmmaxthreadcharacteristicsa", handle_av_set_task),
    ("avsetmmmaxthreadcharacteristicsw", handle_av_set_task),
    ("avsetmmthreadcharacteristicsa", handle_av_set_task),
    ("avsetmmthreadcharacteristicsw", handle_av_set_task),
    ("avsetmmthreadpriority", handle_av_set_priority),
    // MMDEVAPI.dll / AUDIOSES.dll
    ("activateaudiointerfaceasync", handle_e_nointerface),
    ("dllcanunloadnow", handle_s_ok),
    ("dllgetclassobject", handle_e_nointerface),
    // DSOUND.dll
    ("directsoundcapturecreate", handle_ds_nodriver),
    ("directsoundcapturecreate8", handle_ds_nodriver),
    ("directsoundcaptureenumeratea", handle_s_ok),
    ("directsoundcaptureenumeratew", handle_s_ok),
    ("directsoundcreate", handle_ds_nodriver),
    ("directsoundcreate8", handle_ds_nodriver),
    ("directsoundenumeratea", handle_s_ok),
    ("directsoundenumeratew", handle_s_ok),
    ("getdeviceid", handle_ds_nodriver),
}

/// Dispatch an `AVRT.dll` / `MMDEVAPI.dll` / `AUDIOSES.dll` / `DSOUND.dll` export.
pub fn dispatch_audio(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `HANDLE AvSetMmThreadCharacteristicsW/A(LPCWSTR TaskName, LPDWORD TaskIndex)`
fn handle_av_set_task(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _task_name = ctx.engine.read_rcx()?;
    let task_idx_ptr = ctx.engine.read_rdx()?;
    if task_idx_ptr != 0 {
        write_u32(&mut *ctx.engine, task_idx_ptr, 1)?;
    }
    let handle = ctx.state.audio().alloc_task();
    ctx.finish(handle)
}

/// `BOOL AvRevertMmThreadCharacteristics(HANDLE AvrtHandle)`
fn handle_av_revert(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let removed = ctx.state.audio().avrt_tasks.remove(&handle).is_some();
    ctx.finish(u64::from(removed))
}

/// `BOOL AvSetMmThreadPriority(HANDLE AvrtHandle, AVRT_PRIORITY Priority)`
fn handle_av_set_priority(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let prio = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "AvSetMmThreadPriority")?;
    let ok = if let Some(slot) = ctx.state.audio().avrt_tasks.get_mut(&handle) {
        *slot = prio;
        true
    } else {
        false
    };
    ctx.finish(u64::from(ok))
}

fn handle_s_ok(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

fn handle_e_nointerface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOINTERFACE)
}

fn handle_ds_nodriver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rdx()?;
    if out_ptr != 0 {
        drop(write_u64(&mut *ctx.engine, out_ptr, 0));
    }
    ctx.finish(DSERR_NODRIVER)
}
