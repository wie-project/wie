use anyhow::{Context, Result};

use crate::guest_memory::write_u64 as write_guest_u64;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The MCI driver services (`mciGetDriverData`, `mciDriverNotify`,
/// `mciLoadCommandResource`, …) a device driver calls back into winmm.
pub(crate) mod mci;
/// The `mmio*` RIFF file I/O the MCI codecs read their media through.
pub(crate) mod mmio;

/// `timeSetEvent` handles start here and count up — never 0, the documented
/// failure value.
const TIMER_HANDLE_BASE: u64 = 0x5500_0001;
/// The single fake wave-out handle `waveOutOpen` writes to `*phwo`.
const WAVE_OUT_HANDLE: u64 = 0x5500_0101;

/// `TIMERR_NOERROR` — `timeKillEvent` success.
const TIMERR_NOERROR: u64 = 0;
/// `TIMERR_NOCANDO` — `timeKillEvent` could not find the timer.
const TIMERR_NOCANDO: u64 = 97;
/// `MMSYSERR_NOERROR` — wave-out success.
const MMSYSERR_NOERROR: u64 = 0;
/// `MMSYSERR_INVALPARAM` — a required NULL pointer was passed.
const MMSYSERR_INVALPARAM: u64 = 11;

/// `TIME_ONESHOT` — `timeSetEvent` fires once.
const TIME_ONESHOT: u32 = 0x0000;
/// `TIME_PERIODIC` — `timeSetEvent` fires repeatedly.
const TIME_PERIODIC: u32 = 0x0001;

/// A due multimedia timer ready to fire.
///
/// Returned by [`WinmmState::pop_due_timers`]; the pump turns each into a
/// [`crate::GuestCallbackRequest`] for the guest `LPTIMECALLBACK`, or — for a
/// `waveOut` completion whose device was opened with a window or event
/// callback — a queued window message / event signal instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueTimerKind {
    /// A `timeSetEvent` timer (`LPTIMECALLBACK`, uMsg = 0).
    TimeEvent,
    /// A completed `waveOutWrite` buffer (`waveOutProc`, uMsg = `WOM_DONE`).
    WaveOutDone,
}

/// How a `waveOut` device was opened (`fdwOpen & CALLBACK_TYPEMASK`).
///
/// Mirrors the Windows `CALLBACK_*` constants. The pump dispatches a due
/// `WOM_DONE` differently per kind: `Function` invokes the guest `waveOutProc`
/// through the callback bridge, `Window` posts `MM_WOM_*` to the callback
/// HWND, `Event` signals the callback event, and `Null` delivers nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveOutCallbackKind {
    /// `CALLBACK_NULL` — no callback, nothing delivered.
    Null,
    /// `CALLBACK_FUNCTION` — `dwCallback` is a guest function pointer.
    Function,
    /// `CALLBACK_WINDOW` — `dwCallback` is an HWND that receives `MM_WOM_*`.
    Window,
    /// `CALLBACK_EVENT` — `dwCallback` is an event handle, signaled per
    /// completion.
    Event,
}

impl WaveOutCallbackKind {
    /// Parse the callback-kind bits of `fdwOpen` (`CALLBACK_TYPEMASK`).
    #[must_use]
    pub const fn from_fdw_open(fdw_open: u64) -> Self {
        match fdw_open & CALLBACK_TYPEMASK {
            CALLBACK_FUNCTION => Self::Function,
            CALLBACK_WINDOW => Self::Window,
            CALLBACK_EVENT => Self::Event,
            _ => Self::Null,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueTimer {
    /// Timer handle (`uTimerID`) or the wave-out handle for [`DueTimerKind::WaveOutDone`].
    pub handle: u64,
    /// Guest callback VA (`fptc` / `dwCallback`).
    pub callback_va: u64,
    /// User data (`dwUser` / `dwInstance`).
    pub user_data: u64,
    /// Which guest-callback ABI to dispatch with.
    pub kind: DueTimerKind,
}

impl DueTimer {
    /// A plain `timeSetEvent` due timer.
    #[must_use]
    pub fn time_event(handle: u64, callback_va: u64, user_data: u64) -> Self {
        Self {
            handle,
            callback_va,
            user_data,
            kind: DueTimerKind::TimeEvent,
        }
    }
}

/// WINMM timer/audio handle tables (`timeSetEvent`, `waveOut*`), owned by
/// this module and heap-allocated on first load via `DllId::Winmm`.
#[derive(Debug, Default)]
pub struct WinmmState {
    /// Next `timeSetEvent` handle (0 = unseeded; the first alloc starts at
    /// [`TIMER_HANDLE_BASE`]).
    next_timer_handle: u64,
    /// Live multimedia timers, keyed by their handle.
    timers: Vec<WinmmTimerRecord>,
    /// Open wave-out devices, keyed by handle.
    wave_outs: Vec<WaveOutRecord>,
    /// The `timeBeginPeriod`-requested minimum timer period (ms; 0 = none).
    /// The pump uses it (and the due-timer wheel) to bound its park waits, so
    /// guest timer cadence does not depend on being mid-pump.
    min_period_ms: u32,
    /// PCM bytes submitted through `waveOutWrite` (the playback sink). Bounded:
    /// past [`PLAYBACK_SINK_CAP`] new bytes are dropped (the cadence, not the
    /// content, drives the guest).
    playback_sink: Vec<u8>,
    /// Open `mmio*` files, keyed by handle — see [`mmio`].
    mmio_files: Vec<mmio::MmioFile>,
    /// Next `mmio*` handle (0 = unseeded; the first open starts at
    /// [`mmio::MMIO_HANDLE_BASE`]).
    next_mmio_handle: u64,
    /// Command-table handles handed out by `mciLoadCommandResource` — see
    /// [`mci`].
    mci_resource_tables: Vec<u64>,
    /// Next `mciLoadCommandResource` handle (0 = unseeded).
    next_mci_resource_table: u64,
    /// Per-device driver data (`mciSetDriverData` / `mciGetDriverData`).
    mci_driver_data: Vec<(u64, u64)>,
}

/// One live `timeSetEvent` registration.
///
/// Each timer stores its absolute `due_tick_ms` (wrapping `u32` ms since
/// session epoch) and whether it is periodic. The pump polls
/// [`WinmmState::pop_due_timers`] at safe boundaries (host stops and the
/// `WaitingForMessage` idle point) and dispatches due callbacks as guest
/// `LPTIMECALLBACK` invocations. While a timer callback runs, remaining due
/// timers wait for the next boundary (reentrancy guard in the pump checks
/// `pending_callbacks`); a callback that itself calls `timeSetEvent` naturally
/// enqueues a future record.
///
/// `due_tick_ms` uses wrapping `u32` addition so the 49.7-day `GetTickCount`
/// wrap is transparent (`wrapping_add` / `wrapping_sub` with the 0x8000_0000
/// half-range test).
#[derive(Debug)]
struct WinmmTimerRecord {
    handle: u64,
    delay_ms: u32,
    callback_va: u64,
    user_data: u64,
    due_tick_ms: u32,
    periodic: bool,
    kind: DueTimerKind,
}

impl WinmmState {
    /// Return and remove due timers for `now_tick`.
    ///
    /// One-shot timers are removed; periodic timers are re-armed
    /// (`due_tick_ms += delay_ms`) and remain live. The caller should dispatch
    /// at most one callback per boundary while `pending_callbacks` is non-empty
    /// (see pump reentrancy rule) — remaining due timers will be returned on
    /// the next poll.
    pub fn pop_due_timers(&mut self, now_tick: u32) -> Vec<DueTimer> {
        let mut due_timers = Vec::new();
        let mut index = 0;
        while index < self.timers.len() {
            let is_due = {
                let stored_timer = match self.timers.get(index) {
                    Some(r) => r,
                    None => break,
                };
                is_due_tick(now_tick, stored_timer.due_tick_ms)
            };
            if is_due {
                let periodic = self.timers.get(index).is_some_and(|r| r.periodic);
                let delay = self.timers.get(index).map_or(0, |r| r.delay_ms);
                let handle = self.timers.get(index).map_or(0, |r| r.handle);
                let callback_va = self.timers.get(index).map_or(0, |r| r.callback_va);
                let user_data = self.timers.get(index).map_or(0, |r| r.user_data);
                let kind = self
                    .timers
                    .get(index)
                    .map_or(DueTimerKind::TimeEvent, |r| r.kind);
                due_timers.push(DueTimer {
                    handle,
                    callback_va,
                    user_data,
                    kind,
                });
                if periodic {
                    if let Some(stored_timer) = self.timers.get_mut(index) {
                        stored_timer.due_tick_ms = stored_timer.due_tick_ms.wrapping_add(delay);
                    }
                    index = index.saturating_add(1);
                } else if index < self.timers.len() {
                    self.timers.remove(index);
                } else {
                    break;
                }
            } else {
                index = index.saturating_add(1);
            }
        }
        due_timers
    }

    /// Pop the next due timer, if any, for `now_tick`.
    ///
    /// Like [`Self::pop_due_timers`] but drains at most one entry — the
    /// pump's per-quantum dispatch uses this to honour the reentrancy rule
    /// (one callback per boundary).
    pub fn pop_next_due_timer(&mut self, now_tick: u32) -> Option<DueTimer> {
        let mut due_index: Option<usize> = None;
        for (idx, stored_timer) in self.timers.iter().enumerate() {
            if is_due_tick(now_tick, stored_timer.due_tick_ms) {
                due_index = Some(idx);
                break;
            }
        }
        let idx = due_index?;
        let stored_timer = self.timers.get(idx)?.clone();
        // Clone fields before mutation.
        let due_timer = DueTimer {
            handle: stored_timer.handle,
            callback_va: stored_timer.callback_va,
            user_data: stored_timer.user_data,
            kind: stored_timer.kind,
        };
        if stored_timer.periodic {
            if let Some(slot) = self.timers.get_mut(idx) {
                slot.due_tick_ms = slot.due_tick_ms.wrapping_add(stored_timer.delay_ms);
            }
        } else if idx < self.timers.len() {
            self.timers.remove(idx);
        }
        Some(due_timer)
    }
}

impl Clone for WinmmTimerRecord {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle,
            delay_ms: self.delay_ms,
            callback_va: self.callback_va,
            user_data: self.user_data,
            due_tick_ms: self.due_tick_ms,
            periodic: self.periodic,
            kind: self.kind,
        }
    }
}

/// Whether `due` is in the past relative to `now` in wrapping `u32` time.
///
/// The half-range test matches Windows `GetTickCount` wrap handling: a due
/// time is considered reached when `now - due < 0x8000_0000`.
fn is_due_tick(now: u32, due: u32) -> bool {
    now.wrapping_sub(due) < 0x8000_0000
}

/// `WOM_DONE` — "the wave-out buffer returned to the guest".
pub const WOM_DONE: u32 = 0x3BD;
/// `WHDR_DONE` — the WAVEHDR flag marking a buffer as played out.
pub const WHDR_DONE: u32 = 0x0000_0001;
/// `WHDR_INQUEUE` — the WAVEHDR flag while the buffer is queued for playback.
pub const WHDR_INQUEUE: u32 = 0x0000_0010;
/// `CALLBACK_TYPEMASK` — the fdwOpen callback-kind selector.
const CALLBACK_TYPEMASK: u64 = 0x0007_0000;
/// `CALLBACK_FUNCTION` — dwCallback is a guest function pointer.
const CALLBACK_FUNCTION: u64 = 0x0003_0000;
/// `CALLBACK_WINDOW` — dwCallback is an HWND that receives `MM_WOM_*`.
const CALLBACK_WINDOW: u64 = 0x0001_0000;
/// `CALLBACK_EVENT` — dwCallback is an event handle, signaled per completion.
const CALLBACK_EVENT: u64 = 0x0005_0000;
/// Playback sink cap: 8 MiB of submitted PCM (see `WinmmState::playback_sink`).
const PLAYBACK_SINK_CAP: usize = 8 * 1024 * 1024;

/// The `WAVEFORMATEX` a wave-out was opened with (the fields the playback
/// cadence math needs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaveFormat {
    pub channels: u16,
    pub samples_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
}

/// One open wave-out device (the fake `WAVE_OUT_HANDLE`).
#[derive(Debug, Clone)]
struct WaveOutRecord {
    handle: u64,
    format: WaveFormat,
    /// `dwCallback` (a guest function VA under `CALLBACK_FUNCTION`).
    callback_va: u64,
    /// `dwInstance` (passed back as `dwInstance` in `waveOutProc`).
    user_data: u64,
    /// The fdwOpen callback kind (v1 dispatches only `CALLBACK_FUNCTION`).
    callback_kind: u64,
}

impl WinmmState {
    /// Register an opened wave-out device (upsert by handle).
    pub fn register_wave_out(
        &mut self,
        handle: u64,
        format: WaveFormat,
        callback_va: u64,
        user_data: u64,
        callback_kind: u64,
    ) {
        let record = WaveOutRecord {
            handle,
            format,
            callback_va,
            user_data,
            callback_kind,
        };
        match self.wave_outs.iter_mut().find(|r| r.handle == handle) {
            Some(slot) => *slot = record,
            None => self.wave_outs.push(record),
        }
    }

    /// The wave-out's format, if the handle is open.
    #[must_use]
    pub fn wave_out_format(&self, handle: u64) -> Option<WaveFormat> {
        self.wave_outs
            .iter()
            .find(|r| r.handle == handle)
            .map(|r| r.format)
    }

    /// A read-only view of an open wave-out's record fields:
    /// `(format, callback_va, user_data, callback_kind)`.
    #[must_use]
    pub fn wave_out_record(&self, handle: u64) -> Option<(WaveFormat, u64, u64, u64)> {
        self.wave_outs
            .iter()
            .find(|r| r.handle == handle)
            .map(|r| (r.format, r.callback_va, r.user_data, r.callback_kind))
    }

    /// Queue a `WOM_DONE` completion for `handle` at `now + delay_ms`.
    ///
    /// Reuses the timer table: the pump polls the same queue at safe
    /// boundaries, and the `DueTimerKind::WaveOutDone` kind selects the
    /// `waveOutProc` ABI (`rcx=hwo, rdx=WOM_DONE, r8=dwInstance`).
    pub fn queue_wave_out_done(&mut self, handle: u64, delay_ms: u32, now_tick: u32) {
        let Some(record) = self.wave_outs.iter().find(|r| r.handle == handle) else {
            return;
        };
        let entry = WinmmTimerRecord {
            handle,
            delay_ms: 0,
            callback_va: record.callback_va,
            user_data: record.user_data,
            due_tick_ms: now_tick.wrapping_add(delay_ms),
            periodic: false,
            kind: DueTimerKind::WaveOutDone,
        };
        self.timers.push(entry);
    }

    /// Drop all pending `WOM_DONE` completions for `handle`
    /// (`waveOutReset` / `waveOutClose` semantics).
    pub fn reset_wave_out(&mut self, handle: u64) {
        self.timers
            .retain(|r| !(r.kind == DueTimerKind::WaveOutDone && r.handle == handle));
    }

    /// The `timeBeginPeriod` minimum period (ms; 0 = never requested).
    #[must_use]
    pub fn timer_period_ms(&self) -> u32 {
        self.min_period_ms
    }

    /// Milliseconds until the next timer/WOM_DONE entry is due, for the
    /// pump's timed parks. `None` when nothing is queued.
    #[must_use]
    pub fn next_due_in_ms(&self, now_tick: u32) -> Option<u32> {
        self.timers
            .iter()
            .map(|r| r.due_tick_ms.wrapping_sub(now_tick))
            .filter(|delta| *delta < 0x8000_0000)
            .min()
    }

    /// Whether any timer/WOM_DONE entry is due right now.
    #[must_use]
    pub fn peek_due(&self, now_tick: u32) -> bool {
        self.timers
            .iter()
            .any(|r| is_due_tick(now_tick, r.due_tick_ms))
    }

    /// Append submitted PCM to the playback sink (bounded — see
    /// [`PLAYBACK_SINK_CAP`]).
    pub fn push_playback_bytes(&mut self, bytes: &[u8]) {
        if self.playback_sink.len().saturating_add(bytes.len()) > PLAYBACK_SINK_CAP {
            return;
        }
        self.playback_sink.extend_from_slice(bytes);
    }

    /// The submitted PCM bytes so far (test/verification accessor).
    #[must_use]
    pub fn playback_sink(&self) -> &[u8] {
        &self.playback_sink
    }
}

#[cfg(test)]
impl WinmmState {
    /// Test-only projection of the live timer table: `(handle, delay_ms,
    /// callback_va, user_data)` per registration.
    pub(crate) fn timer_records(&self) -> Vec<(u64, u32, u64, u64)> {
        self.timers
            .iter()
            .map(|t| (t.handle, t.delay_ms, t.callback_va, t.user_data))
            .collect()
    }

    /// Test-only projection including `due_tick_ms` and `periodic`.
    #[cfg(test)]
    pub(crate) fn timer_records_full(&self) -> Vec<(u64, u32, u64, u64, u32, bool)> {
        self.timers
            .iter()
            .map(|t| {
                (
                    t.handle,
                    t.delay_ms,
                    t.callback_va,
                    t.user_data,
                    t.due_tick_ms,
                    t.periodic,
                )
            })
            .collect()
    }
}

crate::soft_dispatch::soft_exports! {
    ("closedriver", handle_driver_noop),
    ("defdriverproc", handle_def_driver_proc),
    ("mcidrivernotify", mci::handle_mci_driver_notify),
    ("mcifreecommandresource", mci::handle_mci_free_command_resource),
    ("mcigetdriverdata", mci::handle_mci_get_driver_data),
    ("mciloadcommandresource", mci::handle_mci_load_command_resource),
    ("mcisetdriverdata", mci::handle_mci_set_driver_data),
    ("midiingetdevcapsw", handle_midi_in_get_dev_caps_w),
    ("midiingetnumdevs", handle_midi_in_get_num_devs),
    ("midioutgetdevcapsa", handle_midi_no_driver),
    ("midioutgetdevcapsw", handle_midi_out_get_dev_caps_w),
    ("midioutgeterrortexta", handle_midi_out_get_error_text_a),
    ("midioutgetnumdevs", handle_midi_out_get_num_devs),
    ("midioutprepareheader", handle_midi_no_driver),
    ("midioutreset", handle_midi_no_driver),
    ("midioutsetvolume", handle_midi_no_driver),
    ("midioutshortmsg", handle_midi_no_driver),
    ("midioutunprepareheader", handle_midi_no_driver),
    ("midistreamclose", handle_midi_no_driver),
    ("midistreamopen", handle_midi_no_driver),
    ("midistreamout", handle_midi_no_driver),
    ("midistreampause", handle_midi_no_driver),
    ("midistreamproperty", handle_midi_no_driver),
    ("midistreamrestart", handle_midi_no_driver),
    ("midistreamstop", handle_midi_no_driver),
    ("mmioascend", mmio::handle_mmio_ascend),
    ("mmioclose", mmio::handle_mmio_close),
    ("mmiodescend", mmio::handle_mmio_descend),
    ("mmioopenw", mmio::handle_mmio_open_w),
    ("mmioread", mmio::handle_mmio_read),
    ("mmioseek", mmio::handle_mmio_seek),
    ("opendriver", handle_driver_noop),
    ("senddrivermessage", handle_driver_noop),
    ("timebeginperiod", handle_time_begin_end_period),
    ("timeendperiod", handle_time_begin_end_period),
    ("timekillevent", handle_time_kill_event),
    ("timesetevent", handle_time_set_event),
    ("waveinaddbuffer", handle_wave_in_no_driver),
    ("waveinclose", handle_wave_in_no_driver),
    ("waveingetdevcapsw", handle_wave_in_no_driver),
    ("waveingetnumdevs", handle_wave_in_get_num_devs),
    ("waveinmessage", handle_wave_in_no_driver),
    ("waveinopen", handle_wave_in_no_driver),
    ("waveinprepareheader", handle_wave_in_no_driver),
    ("waveinreset", handle_wave_in_no_driver),
    ("waveinstart", handle_wave_in_no_driver),
    ("waveinunprepareheader", handle_wave_in_no_driver),
    ("waveoutclose", handle_wave_out_close),
    ("waveoutgetdevcapsw", handle_wave_out_get_dev_caps_w),
    ("waveoutgeterrortextw", handle_wave_out_get_error_text_w),
    ("waveoutgetnumdevs", handle_wave_out_get_num_devs),
    ("waveoutmessage", handle_wave_out_message),
    ("waveoutopen", handle_wave_out_open),
    ("waveoutpause", handle_wave_out_pause),
    ("waveoutprepareheader", handle_wave_out_prepare_header),
    ("waveoutreset", handle_wave_out_reset),
    ("waveoutrestart", handle_wave_out_restart),
    ("waveoutunprepareheader", handle_wave_out_unprepare_header),
    ("waveoutwrite", handle_wave_out_write),
}

/// Dispatch a `WINMM.dll` export by name (case-insensitive) — the string
/// path for APIs beyond the dense `timeGetTime` row.
#[cfg(test)]
pub fn dispatch_winmm_extra(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// Handles `WINMM.dll!timeSetEvent`.
///
/// Signature: `MMRESULT timeSetEvent(UINT uDelay, UINT uResolution,
/// LPTIMECALLBACK fptc, DWORD_PTR dwUser, UINT fuEvent)`. Allocates a handle
/// from [`TIMER_HANDLE_BASE`] upward in [`WinmmState`], records the
/// registration with `due_tick_ms = now.wrapping_add(delay)` and `periodic`
/// from `TIME_PERIODIC` in `fuEvent` (the 5th Win64 stack arg at
/// `[rsp+0x28]`), and returns the handle (nonzero). The host has no timer
/// thread — the pump polls `pop_due_timers(now)` at safe boundaries and
/// dispatches the guest `LPTIMECALLBACK` (`uTimerID, uMsg=0, dwUser, 0, 0`).
pub fn handle_time_set_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let delay_raw = engine
        .read_rcx()
        .context("failed to read RCX for timeSetEvent")?;
    let _resolution_raw = engine
        .read_rdx()
        .context("failed to read RDX for timeSetEvent")?;
    let callback_va = engine
        .read_r8()
        .context("failed to read R8 for timeSetEvent")?;
    let user_data = engine
        .read_r9()
        .context("failed to read R9 for timeSetEvent")?;

    let delay_ms = u32::try_from(delay_raw).context("timeSetEvent delay does not fit u32")?;

    // 5th Win64 arg `fuEvent` (like PeekMessage's wRemoveMsg); an unreadable
    // slot degrades to the one-shot default.
    let flags = arg(engine, 4)
        .ok()
        .and_then(|raw| u32::try_from(raw & 0xffff_ffff).ok())
        .unwrap_or(TIME_ONESHOT);
    let periodic = (flags & TIME_PERIODIC) != 0;

    let now_raw = crate::kernel32::clock::tick_count_32();
    let now = u32::try_from(now_raw & u64::from(u32::MAX)).unwrap_or(0);
    let due_tick_ms = now.wrapping_add(delay_ms);

    let winmm = state.winmm();
    if winmm.next_timer_handle == 0 {
        winmm.next_timer_handle = TIMER_HANDLE_BASE;
    }
    let handle = winmm.next_timer_handle;
    winmm.next_timer_handle = winmm.next_timer_handle.saturating_add(1);
    winmm.timers.push(WinmmTimerRecord {
        handle,
        delay_ms,
        callback_va,
        user_data,
        due_tick_ms,
        periodic,
        kind: DueTimerKind::TimeEvent,
    });
    wake_the_primary(state);

    ctx.finish(handle)
}

/// The primary thread runs the timer callbacks, and may be asleep until a later
/// one.
fn wake_the_primary(state: &crate::WinApiState) {
    let primary_tid = state.lock_message_queue().primary_tid;
    state.wake_hub().send_to(primary_tid);
}

/// Handles `WINMM.dll!timeKillEvent`.
///
/// Signature: `MMRESULT timeKillEvent(UINT uTimerID)`. Removes the timer from
/// the table; returns `TIMERR_NOERROR` when found, else `TIMERR_NOCANDO`.
pub fn handle_time_kill_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let timer_id = engine
        .read_rcx()
        .context("failed to read RCX for timeKillEvent")?;

    let winmm = state.winmm();
    let removed = winmm.timers.iter().any(|timer| timer.handle == timer_id);
    if removed {
        winmm.timers.retain(|timer| timer.handle != timer_id);
    }

    let return_value = if removed {
        TIMERR_NOERROR
    } else {
        TIMERR_NOCANDO
    };

    ctx.finish(return_value)
}

/// Handles `WINMM.dll!waveOutOpen`.
///
/// Signature: `MMRESULT waveOutOpen(LPHWAVEOUT phwo, UINT uDeviceID,
/// LPCWAVEFORMATEX pwfx, DWORD_PTR dwCallback, DWORD_PTR dwInstance,
/// DWORD fdwOpen)`. Writes the fake [`WAVE_OUT_HANDLE`] to `*phwo`; returns
/// `MMSYSERR_NOERROR`, or `MMSYSERR_INVALPARAM` for a NULL `phwo`.
pub fn handle_wave_out_open(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let phwo = engine
        .read_rcx()
        .context("failed to read RCX for waveOutOpen")?;
    let _device_id = engine
        .read_rdx()
        .context("failed to read RDX for waveOutOpen")?;
    let format_va = engine
        .read_r8()
        .context("failed to read R8 for waveOutOpen")?;
    let callback = engine
        .read_r9()
        .context("failed to read R9 for waveOutOpen")?;
    // fdwOpen (5th) and dwInstance (6th) are stack arguments; a missing or
    // unreadable slot degrades to CALLBACK_NULL / instance 0.
    let fdw_open = arg(engine, 4).unwrap_or(0);
    let dw_instance = arg(engine, 5).unwrap_or(0);

    if phwo == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }

    // Parse the guest's WAVEFORMATEX (18 bytes): wFormatTag, nChannels,
    // nSamplesPerSec, nAvgBytesPerSec, nBlockAlign, wBitsPerSample, cbSize.
    // A missing/short format degrades to the CD-quality default so the
    // playback cadence stays sane.
    let format = read_wave_format(engine, format_va).unwrap_or(WaveFormat {
        channels: 2,
        samples_per_sec: 44_100,
        block_align: 4,
        bits_per_sample: 16,
    });
    state.winmm().register_wave_out(
        WAVE_OUT_HANDLE,
        format,
        callback,
        dw_instance,
        fdw_open & CALLBACK_TYPEMASK,
    );

    write_guest_u64(engine, phwo, WAVE_OUT_HANDLE).context("failed to write wave-out handle")?;

    ctx.finish(MMSYSERR_NOERROR)
}

/// Parse a guest `WAVEFORMATEX` (18 bytes). `None` when the pointer is NULL
/// or the bytes cannot be read.
fn read_wave_format(engine: &mut dyn wie_cpu::CpuEngine, format_va: u64) -> Option<WaveFormat> {
    if format_va == 0 {
        return None;
    }
    let mut bytes = [0_u8; 18];
    engine.mem_read(format_va, &mut bytes).ok()?;
    let channels = u16::from_le_bytes([bytes[2], bytes[3]]);
    let samples_per_sec = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let block_align = u16::from_le_bytes([bytes[12], bytes[13]]);
    let bits_per_sample = u16::from_le_bytes([bytes[14], bytes[15]]);
    if channels == 0 || samples_per_sec == 0 {
        return None;
    }
    Some(WaveFormat {
        channels,
        samples_per_sec,
        block_align,
        bits_per_sample,
    })
}

/// Acknowledge a wave-out call whose `n_args` register arguments are all
/// ignored, returning `MMSYSERR_NOERROR`.
fn ack_no_error(ctx: &mut HandlerContext<'_>, n_args: u32) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    match n_args {
        1 => {
            let _arg0 = engine.read_rcx()?;
        }
        3 => {
            let _arg0 = engine.read_rcx()?;
            let _arg1 = engine.read_rdx()?;
            let _arg2 = engine.read_r8()?;
        }
        _ => {}
    }
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutClose`.
///
/// The fake device needs no teardown; always `MMSYSERR_NOERROR`.
pub fn handle_wave_out_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let wave_out = ctx.engine.read_rcx()?;
    state.winmm().reset_wave_out(wave_out);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutPrepareHeader`.
///
/// Validates the header pointer (NULL → `MMSYSERR_INVALPARAM`) and otherwise
/// acknowledges the header without inspecting it.
pub fn handle_wave_out_prepare_header(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _hwo = engine
        .read_rcx()
        .context("failed to read RCX for waveOutPrepareHeader")?;
    let header_va = engine
        .read_rdx()
        .context("failed to read RDX for waveOutPrepareHeader")?;
    let _header_len = engine
        .read_r8()
        .context("failed to read R8 for waveOutPrepareHeader")?;

    let return_value = if header_va == 0 {
        MMSYSERR_INVALPARAM
    } else {
        MMSYSERR_NOERROR
    };

    ctx.finish(return_value)
}

/// Handles `WINMM.dll!waveOutUnprepareHeader`.
///
/// Nothing was prepared; always `MMSYSERR_NOERROR`.
pub fn handle_wave_out_unprepare_header(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ack_no_error(ctx, 3)
}

/// Handles `WINMM.dll!waveOutWrite`.
///
/// Wave 5 slice 1: the buffer's PCM bytes land in the playback sink *and* the
/// host audio sink ([`crate::audio_out`]), the header is marked `WHDR_DONE`
/// immediately (polling guests see completion right away — the documented v1
/// approximation), and a `WOM_DONE` completion is queued at `now +
/// buffer_duration_ms` so CALLBACK_FUNCTION guests get a real-time playback
/// cadence (the pump dispatches it through the same boundary machinery as
/// `timeSetEvent`).
pub fn handle_wave_out_write(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WAVEHDR_LDATA: u64 = 0;
    const WAVEHDR_DWBUFFERLENGTH: u64 = 8;
    const WAVEHDR_DWFLAGS: u64 = 24;

    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let wave_out = engine
        .read_rcx()
        .context("failed to read RCX for waveOutWrite")?;
    let header_va = engine
        .read_rdx()
        .context("failed to read RDX for waveOutWrite")?;

    if header_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    let mut len_bytes = [0_u8; 4];
    engine
        .mem_read(
            header_va.saturating_add(WAVEHDR_DWBUFFERLENGTH),
            &mut len_bytes,
        )
        .context("failed to read WAVEHDR.dwBufferLength")?;
    let buffer_length = u32::from_le_bytes(len_bytes);
    if buffer_length == 0 {
        return ctx.finish(MMSYSERR_NOERROR);
    }
    let mut lp_bytes = [0_u8; 8];
    engine
        .mem_read(header_va.saturating_add(WAVEHDR_LDATA), &mut lp_bytes)
        .context("failed to read WAVEHDR.lpData")?;
    let data_va = u64::from_le_bytes(lp_bytes);

    // Sink the PCM (bounded) for verification / a future host audio backend.
    let mut pcm_buffer = vec![0_u8; usize::try_from(u64::from(buffer_length)).unwrap_or(0)];
    if data_va != 0 {
        engine
            .mem_read(data_va, &mut pcm_buffer)
            .context("failed to read WAVEHDR.lpData contents")?;
    }
    state.winmm().push_playback_bytes(&pcm_buffer);

    // Play it: the host sink converts the device's format and mixes it with
    // every other stream, so `waveOutWrite` reaches the speakers instead of
    // only filling a verification buffer.
    if let Some(format) = state.winmm().wave_out_format(wave_out)
        && let Some(pcm_format) = crate::audio_out::PcmFormat::from_wave(
            // `waveOut` devices are PCM only; `WAVE_FORMAT_PCM` is the tag.
            1,
            format.channels,
            format.samples_per_sec,
            format.bits_per_sample,
        )
    {
        state.audio().sink().submit_pcm(
            crate::audio_out::Stream::Winmm,
            &pcm_buffer,
            pcm_format,
            (1.0, 1.0),
        );
    }

    // Mark the header DONE (and not INQUEUE) — the polling-guest contract.
    let mut flags_bytes = [0_u8; 4];
    if engine
        .mem_read(header_va.saturating_add(WAVEHDR_DWFLAGS), &mut flags_bytes)
        .is_ok()
    {
        let flags = u32::from_le_bytes(flags_bytes) & !WHDR_INQUEUE | WHDR_DONE;
        engine
            .mem_write(
                header_va.saturating_add(WAVEHDR_DWFLAGS),
                &flags.to_le_bytes(),
            )
            .context("failed to update WAVEHDR.dwFlags")?;
    }

    // Timed WOM_DONE for any non-NULL callback kind: duration = frames / rate.
    // The pump routes the due entry per kind (Function -> bridge callback,
    // Window -> MM_WOM_DONE posted to the HWND, Event -> event set).
    if state
        .winmm()
        .wave_out_record(wave_out)
        .is_some_and(|(_, _, _, callback_kind)| {
            WaveOutCallbackKind::from_fdw_open(callback_kind) != WaveOutCallbackKind::Null
        })
    {
        let format = state
            .winmm()
            .wave_out_format(wave_out)
            .unwrap_or(WaveFormat {
                channels: 2,
                samples_per_sec: 44_100,
                block_align: 4,
                bits_per_sample: 16,
            });
        let block_align = u64::from(format.block_align.max(1));
        let frames = u64::from(buffer_length) / block_align;
        let duration_ms =
            u32::try_from(frames.saturating_mul(1000) / u64::from(format.samples_per_sec.max(1)))
                .unwrap_or(0);
        let now = u32::try_from(crate::kernel32::clock::tick_count_32() & u64::from(u32::MAX))
            .unwrap_or(0);
        state
            .winmm()
            .queue_wave_out_done(wave_out, duration_ms, now);
        wake_the_primary(state);
    }

    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutGetNumDevs`.
///
/// One fake device exists so `waveOutOpen(WAVE_MAPPER, …)` succeeds.
pub fn handle_wave_out_get_num_devs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// Handles `WINMM.dll!timeGetTime`.
///
/// B5: returns the same ms-since-session-epoch value the in-guest stub reads
/// from the host-written guest clock table (slot 2), so the host fallback and
/// the stub can never disagree about how much time has passed.
pub fn handle_time_get_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = crate::kernel32::clock::tick_count_32();

    ctx.finish(return_value)
}

/// `MMSYSERR_NODRIVER` — no MIDI / capture device driver is present.
const MMSYSERR_NODRIVER: u64 = 97;

/// Handles `WINMM.dll!waveOutGetDevCapsW` — the single fake wave-out device's
/// capabilities (kept consistent with `waveOutGetNumDevs` = 1).
pub fn handle_wave_out_get_dev_caps_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _device_id = engine
        .read_rcx()
        .context("failed to read RCX for waveOutGetDevCapsW")?;
    let caps_va = engine
        .read_rdx()
        .context("failed to read RDX for waveOutGetDevCapsW")?;
    let _caps_size = engine
        .read_r8()
        .context("failed to read R8 for waveOutGetDevCapsW")?;
    if caps_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    // WAVEOUTCAPSW (84 bytes): wMid@0, wPid@2, vDriverVersion@4, dwFormats@8,
    // wChannels@12, wReserved1@14, dwSupport@16, wszPname[32]@20.
    let mut caps = [0_u8; 84];
    caps[8..12].copy_from_slice(&0xFFFF_u32.to_le_bytes()); // all WAVE_FORMAT_* bits
    caps[12..14].copy_from_slice(&2_u16.to_le_bytes()); // stereo
    let name = "WIE Virtual Audio";
    for (i, b) in name.encode_utf16().enumerate() {
        let offset = 20 + i * 2;
        if offset + 2 <= caps.len() {
            caps[offset..offset + 2].copy_from_slice(&b.to_le_bytes());
        }
    }
    engine
        .mem_write(caps_va, &caps)
        .context("failed to write WAVEOUTCAPSW")?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// `MMSYSERR_NOTSUPPORTED` — the driver does not implement the message.
const MMSYSERR_NOTSUPPORTED: u64 = 8;
/// `DRVM_MAPPER_PREFERRED_GET` (`DRVM_MAPPER` 0x2000 + 21): the wave mapper's
/// preferred device id into `dw1`, its status flags into `dw2`.
const DRVM_MAPPER_PREFERRED_GET: u64 = 0x2015;

/// Handles `WINMM.dll!waveOutMessage(hwo, msg, dw1, dw2)`.
///
/// The one output device is the mapper's preferred one, which is what
/// PortAudio's MME host asks for to pick its default; every other driver
/// message is unsupported, as a driver that does not know it answers.
pub fn handle_wave_out_message(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let message = engine.read_rdx()?;
    let device_va = engine.read_r8()?;
    let flags_va = engine.read_r9()?;
    if message & 0xffff_ffff != DRVM_MAPPER_PREFERRED_GET {
        return ctx.finish(MMSYSERR_NOTSUPPORTED);
    }
    if device_va == 0 || flags_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    engine.mem_write(device_va, &0_u32.to_le_bytes())?;
    engine.mem_write(flags_va, &0_u32.to_le_bytes())?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// Shared no-driver tail: the register arguments are consumed and ignored,
/// then `MMSYSERR_NODRIVER` reports the missing device.
fn no_driver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _arg0 = engine.read_rcx()?;
    let _arg1 = engine.read_rdx()?;
    let _arg2 = engine.read_r8()?;
    let _arg3 = engine.read_r9()?;
    ctx.finish(MMSYSERR_NODRIVER)
}

/// Handles the `WINMM.dll!waveIn*` family — no capture device driver, so
/// every operation fails with `MMSYSERR_NODRIVER`.
pub fn handle_wave_in_no_driver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    no_driver(ctx)
}

/// Handles the `WINMM.dll!midiOut*` / `midiStream*` families — no MIDI device
/// driver, so every operation fails with `MMSYSERR_NODRIVER`.
pub fn handle_midi_no_driver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    no_driver(ctx)
}

/// `MMSYSERR_BADDEVICEID` — the device id is past the number of devices.
const MMSYSERR_BADDEVICEID: u64 = 2;
/// `MMSYSERR_INVALHANDLE` — the handle names no open device.
const MMSYSERR_INVALHANDLE: u64 = 5;

/// `sizeof(MIDIINCAPSW)` on x86-64: `wMid`, `wPid`, `vDriverVersion`,
/// `szPname[32]`, `dwSupport`.
const MIDIINCAPSW_SIZE: u64 = 76;
/// `sizeof(MIDIOUTCAPSW)` on x86-64: `wMid`, `wPid`, `vDriverVersion`,
/// `szPname[32]`, `wTechnology`, `wVoices`, `wNotes`, `wChannelMask`,
/// `dwSupport`.
const MIDIOUTCAPSW_SIZE: u64 = 84;

/// Handles `WINMM.dll!midiInGetNumDevs` — no capture devices, so zero, which is
/// the null result Windows reports on a machine with no MIDI input.
pub fn handle_midi_in_get_num_devs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Handles `WINMM.dll!midiOutGetNumDevs` — no output devices, so zero.
///
/// `dmusic.dll` enumerates ports through this pair, and zero devices is the
/// answer that matches the rest of the surface (`waveIn`/`midiOut*` all report
/// no driver): a guest sees an empty port list rather than a device it cannot
/// then open.
pub fn handle_midi_out_get_num_devs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Shared `midiInGetDevCapsW` / `midiOutGetDevCapsW` body.
///
/// Windows validates the output buffer (`MMSYSERR_INVALPARAM`) and then the
/// device id against the device count (`MMSYSERR_BADDEVICEID`). WIE has zero
/// MIDI devices, so every id — including `MIDI_MAPPER` — is out of range and
/// nothing is written.
fn midi_get_dev_caps(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    caps_size: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _device_id = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let caps_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api_name}"))?;
    let caps_len = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api_name}"))?;

    let return_value = if caps_va == 0 || (caps_len & u64::from(u32::MAX)) < caps_size {
        MMSYSERR_INVALPARAM
    } else {
        MMSYSERR_BADDEVICEID
    };
    ctx.finish(return_value)
}

/// Handles `WINMM.dll!midiInGetDevCapsW`.
pub fn handle_midi_in_get_dev_caps_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    midi_get_dev_caps(ctx, "midiInGetDevCapsW", MIDIINCAPSW_SIZE)
}

/// Handles `WINMM.dll!midiOutGetDevCapsW`.
pub fn handle_midi_out_get_dev_caps_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    midi_get_dev_caps(ctx, "midiOutGetDevCapsW", MIDIOUTCAPSW_SIZE)
}

/// Handles `WINMM.dll!waveOutPause` / `waveOutRestart`.
///
/// Signature: `MMRESULT waveOutPause(HWAVEOUT hwo)`. The fake device has no PCM
/// queue to suspend (like `waveOutReset`, which drops only the queued `WOM_DONE`
/// completions), so a valid handle is acknowledged with
/// `MMSYSERR_NOERROR`; a handle that was never opened reports
/// `MMSYSERR_INVALHANDLE`, as on Windows.
pub fn handle_wave_out_pause(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wave_out_transport(ctx, "waveOutPause")
}

/// Handles `WINMM.dll!waveOutRestart`.
pub fn handle_wave_out_restart(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wave_out_transport(ctx, "waveOutRestart")
}

/// Shared `waveOutPause` / `waveOutRestart` body: validate the device handle.
fn wave_out_transport(ctx: &mut HandlerContext<'_>, api_name: &str) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let wave_out = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api_name}"))?;
    let return_value = if ctx.state.winmm().wave_out_record(wave_out).is_some() {
        MMSYSERR_NOERROR
    } else {
        MMSYSERR_INVALHANDLE
    };
    ctx.finish(return_value)
}

/// The error text for the common `MMSYSERR_*` codes.
fn mmsys_error_text(error_code: u64) -> &'static str {
    match error_code {
        MMSYSERR_NOERROR => "No error.",
        MMSYSERR_INVALPARAM => "Invalid parameter.",
        MMSYSERR_NODRIVER => "No device driver is present.",
        _ => "Unknown error.",
    }
}

/// Shared `waveOutGetErrorTextW` / `midiOutGetErrorTextA` body: look up the
/// error text and write it with `write` (UTF-16 vs ANSI).
fn get_error_text(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    write: fn(&mut dyn wie_cpu::CpuEngine, u64, usize, &str) -> anyhow::Result<usize>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let error_code = engine.read_rcx()?;
    let text_va = engine.read_rdx()?;
    let text_len = engine.read_r8()?;
    if text_va != 0 {
        write(
            engine,
            text_va,
            usize::try_from(text_len).unwrap_or(0),
            mmsys_error_text(error_code),
        )
        .with_context(|| format!("failed to write {api_name} buffer"))?;
    }
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutGetErrorTextW` — writes the error text for the
/// common codes into the guest buffer.
pub fn handle_wave_out_get_error_text_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_error_text(
        ctx,
        "waveOutGetErrorTextW",
        crate::guest_string::write_utf16_c_string,
    )
}

/// Handles `WINMM.dll!midiOutGetErrorTextA` — writes the error text for the
/// common codes into the guest ANSI buffer.
pub fn handle_midi_out_get_error_text_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_error_text(
        ctx,
        "midiOutGetErrorTextA",
        crate::guest_string::write_ansi_c_string,
    )
}

/// Handles `WINMM.dll!waveOutReset` — the fake device plays nothing, so the
/// reset is a no-op like `waveOutWrite`.
pub fn handle_wave_out_reset(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let wave_out = ctx.engine.read_rcx()?;
    state.winmm().reset_wave_out(wave_out);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveInGetNumDevs` — no capture devices.
pub fn handle_wave_in_get_num_devs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Handles `WINMM.dll!timeBeginPeriod` / `timeEndPeriod`.
///
/// The requested minimum period is recorded on the WINMM state: the runtime
/// pump bounds its park waits by the next due guest timer (clamped to the
/// period when one was requested), so a guest's timer cadence no longer
/// depends on being mid-pump. Returns `TIMERR_NOERROR`.
pub fn handle_time_begin_end_period(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let period = ctx.engine.read_rcx()?;
    let period = u32::try_from(period & u64::from(u32::MAX)).unwrap_or(0);
    if period > 0 {
        state.winmm().min_period_ms = period;
    } else {
        state.winmm().min_period_ms = 0;
    }
    ctx.finish(TIMERR_NOERROR)
}

/// Handles `WINMM.dll!OpenDriver`, `CloseDriver`, and `SendDriverMessage` —
/// no installable multimedia drivers are registered, so return 0 (`NULL` /
/// unhandled per Win32 spec).
pub fn handle_driver_noop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Handles `WINMM.dll!DefDriverProc(dwDriverId, hdrvr, msg, lParam1, lParam2)` —
/// returns `DRV_OK` (1) for standard lifecycle messages (`DRV_LOAD`..=`DRV_FREE`)
/// and 0 for all other messages.
pub fn handle_def_driver_proc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let msg = ctx.engine.read_r8()? & 0xffff_ffff;
    let ret = u64::from(matches!(msg, 1 | 2 | 5 | 6));
    ctx.finish(ret)
}
