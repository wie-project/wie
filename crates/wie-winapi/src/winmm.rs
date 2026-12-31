use anyhow::{Context, Result};

use crate::guest_memory::write_u64 as write_guest_u64;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The MCI driver services (`mciGetDriverData`, `mciDriverNotify`,
/// `mciLoadCommandResource`, …) a device driver calls back into winmm.
pub(crate) mod mci;
/// The `mmio*` RIFF file I/O the MCI codecs read their media through.
pub(crate) mod mmio;
/// `waveIn*`: recording.
mod wave_in;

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
    /// The `WAVEHDR` that finished playing (0 for a timer).
    pub header_va: u64,
    /// The guest got that header back already, and may have freed it.
    pub returned: bool,
}

impl DueTimer {
    /// The message a wave device reports this completion with.
    #[must_use]
    pub const fn wave_message(&self) -> u32 {
        if self.handle == wave_in::WAVE_IN_HANDLE {
            WIM_DATA
        } else {
            WOM_DONE
        }
    }

    /// A plain `timeSetEvent` due timer.
    #[must_use]
    pub fn time_event(handle: u64, callback_va: u64, user_data: u64) -> Self {
        Self {
            handle,
            callback_va,
            user_data,
            kind: DueTimerKind::TimeEvent,
            header_va: 0,
            returned: false,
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
    /// What the wave-in device records from, while it runs on a host device.
    microphone: Option<crate::audio_out::Microphone>,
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
#[derive(Debug, Clone)]
struct WinmmTimerRecord {
    handle: u64,
    delay_ms: u32,
    callback_va: u64,
    user_data: u64,
    due_tick_ms: u32,
    periodic: bool,
    kind: DueTimerKind,
    /// The `WAVEHDR` that finishes playing then (0 for a timer).
    header_va: u64,
    /// The length of its buffer.
    frames: u64,
    /// The guest got that header back already, and may have freed it.
    returned: bool,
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
        while let Some(stored_timer) = self.timers.get(index) {
            if self.is_ready(stored_timer, now_tick) {
                let periodic = stored_timer.periodic;
                due_timers.extend(self.take_timer(index));
                if !periodic {
                    continue;
                }
            }
            index = index.saturating_add(1);
        }
        due_timers
    }

    /// Pop the next due timer, if any, for `now_tick`.
    ///
    /// Like [`Self::pop_due_timers`] but drains at most one entry — the
    /// pump's per-quantum dispatch uses this to honour the reentrancy rule
    /// (one callback per boundary).
    pub fn pop_next_due_timer(&mut self, now_tick: u32) -> Option<DueTimer> {
        let index = self
            .timers
            .iter()
            .position(|stored_timer| self.is_ready(stored_timer, now_tick))?;
        self.take_timer(index)
    }

    /// The timer at `index`, now due: armed again if it is periodic, else gone.
    fn take_timer(&mut self, index: usize) -> Option<DueTimer> {
        let stored_timer = self.timers.get_mut(index)?;
        let due_timer = DueTimer {
            handle: stored_timer.handle,
            callback_va: stored_timer.callback_va,
            user_data: stored_timer.user_data,
            kind: stored_timer.kind,
            header_va: stored_timer.header_va,
            returned: stored_timer.returned,
        };
        if stored_timer.periodic {
            stored_timer.due_tick_ms = stored_timer.due_tick_ms.wrapping_add(stored_timer.delay_ms);
        } else {
            self.timers.remove(index);
        }
        Some(due_timer)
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
const WOM_DONE: u32 = 0x3BD;
/// `WIM_DATA`: a wave-in buffer is full.
const WIM_DATA: u32 = 0x3C0;
/// `WHDR_DONE` — the WAVEHDR flag marking a buffer as played out.
pub const WHDR_DONE: u32 = 0x0000_0001;
/// `WHDR_INQUEUE` — the WAVEHDR flag while the buffer is queued for playback.
pub const WHDR_INQUEUE: u32 = 0x0000_0010;
/// `WHDR_PREPARED` — set between `waveOutPrepareHeader` and its undoing.
const WHDR_PREPARED: u32 = 0x0000_0002;
/// `WAVE_FORMAT_QUERY` — `waveOutOpen` only asks about the format.
const WAVE_FORMAT_QUERY: u64 = 1;
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `WAVERR_BADFORMAT` — the device cannot play the format.
const WAVERR_BADFORMAT: u64 = 32;
/// `WAVERR_STILLPLAYING` — the device still has the buffer.
const WAVERR_STILLPLAYING: u64 = 33;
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
    /// `wFormatTag`, or what an extensible format's `SubFormat` stands for.
    pub tag: u16,
    pub channels: u16,
    pub samples_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
}

impl WaveFormat {
    /// What the host sink makes of it, `None` when it cannot play it.
    fn pcm(&self) -> Option<crate::audio_out::PcmFormat> {
        crate::audio_out::PcmFormat::from_wave(
            self.tag,
            self.channels,
            self.samples_per_sec,
            self.bits_per_sample,
        )
    }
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
    /// Frames written since the device was opened or reset.
    frames_written: u64,
    /// When the device last started on an empty queue.
    started_tick: u32,
    /// `frames_written` at that point.
    started_frames: u64,
    /// When `waveOutPause` stopped the device.
    paused_tick: Option<u32>,
}

impl WaveOutRecord {
    /// When the last written buffer ends.
    fn end_tick(&self) -> u32 {
        let frames = self.frames_written.saturating_sub(self.started_frames);
        let ms = frames.saturating_mul(1000) / u64::from(self.format.samples_per_sec.max(1));
        self.started_tick
            .wrapping_add(u32::try_from(ms).unwrap_or(u32::MAX))
    }

    /// Frames played since the device was opened or reset.
    fn position(&self, now_tick: u32) -> u64 {
        let played_ms = self
            .paused_tick
            .unwrap_or(now_tick)
            .wrapping_sub(self.started_tick);
        let rate = u64::from(self.format.samples_per_sec);
        let played = u64::from(played_ms).saturating_mul(rate) / 1000;
        self.started_frames
            .saturating_add(played)
            .min(self.frames_written)
    }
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
            frames_written: 0,
            started_tick: 0,
            started_frames: 0,
            paused_tick: None,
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

    /// Whether `timer` stands for a buffer of a paused device.
    fn is_held(&self, timer: &WinmmTimerRecord) -> bool {
        timer.kind == DueTimerKind::WaveOutDone
            && !timer.returned
            && self
                .wave_outs
                .iter()
                .any(|r| r.handle == timer.handle && r.paused_tick.is_some())
    }

    /// Whether `timer` is due. The microphone's own pace says when a buffer it
    /// fills is: it is not quite that of the clock.
    fn is_ready(&self, timer: &WinmmTimerRecord, now_tick: u32) -> bool {
        match self.ms_to_record(timer) {
            Some(ms) => ms == 0,
            None => is_due_tick(now_tick, timer.due_tick_ms) && !self.is_held(timer),
        }
    }

    /// How long the microphone still needs for the buffer of `timer`, `None`
    /// when `timer` waits for the clock.
    fn ms_to_record(&self, timer: &WinmmTimerRecord) -> Option<u32> {
        let microphone = self.microphone.as_ref()?;
        if timer.handle != wave_in::WAVE_IN_HANDLE
            || timer.kind != DueTimerKind::WaveOutDone
            || timer.returned
        {
            return None;
        }
        // The buffers before this one take their share first.
        let needed = self
            .timers
            .iter()
            .filter(|r| r.handle == timer.handle && r.kind == timer.kind && !r.returned)
            .take_while(|r| r.header_va != timer.header_va)
            .fold(timer.frames, |sum, r| sum.saturating_add(r.frames));
        Some(microphone.ms_until(needed))
    }

    /// Queue the buffer of `header_va`, `frames` long, behind those that `handle`
    /// still has to play. Its `WOM_DONE` is due when it ends.
    ///
    /// Reuses the timer table: the pump polls the same queue at safe
    /// boundaries, and the `DueTimerKind::WaveOutDone` kind selects the
    /// `waveOutProc` ABI (`rcx=hwo, rdx=WOM_DONE, r8=dwInstance`).
    pub fn queue_wave_out_buffer(
        &mut self,
        handle: u64,
        header_va: u64,
        frames: u64,
        now_tick: u32,
    ) {
        let Some(record) = self.wave_outs.iter_mut().find(|r| r.handle == handle) else {
            return;
        };
        let now_tick = record.paused_tick.unwrap_or(now_tick);
        if is_due_tick(now_tick, record.end_tick()) {
            record.started_tick = now_tick;
            record.started_frames = record.frames_written;
        }
        record.frames_written = record.frames_written.saturating_add(frames);
        let entry = WinmmTimerRecord {
            handle,
            delay_ms: 0,
            callback_va: record.callback_va,
            user_data: record.user_data,
            due_tick_ms: record.end_tick(),
            periodic: false,
            kind: DueTimerKind::WaveOutDone,
            header_va,
            frames,
            returned: false,
        };
        self.timers.push(entry);
    }

    /// Stop the clock of `handle`, or let it go on. `false` for an unknown handle.
    fn pause_wave_out(&mut self, handle: u64, paused: bool, now_tick: u32) -> bool {
        let Some(record) = self.wave_outs.iter_mut().find(|r| r.handle == handle) else {
            return false;
        };
        if paused {
            record.paused_tick.get_or_insert(now_tick);
        } else if let Some(since) = record.paused_tick.take() {
            let pause = now_tick.wrapping_sub(since);
            record.started_tick = record.started_tick.wrapping_add(pause);
            for timer in self
                .timers
                .iter_mut()
                .filter(|r| r.kind == DueTimerKind::WaveOutDone && r.handle == handle)
            {
                timer.due_tick_ms = timer.due_tick_ms.wrapping_add(pause);
            }
        }
        true
    }

    /// Stop `handle` and start over (`waveOutReset`, which also ends a pause).
    ///
    /// Returns the `WAVEHDR`s it still had, for the caller to mark: the guest
    /// may free them before their `WOM_DONE`, due now, is delivered.
    #[must_use]
    pub fn reset_wave_out(&mut self, handle: u64, now_tick: u32) -> Vec<u64> {
        let mut headers = Vec::new();
        for timer in self
            .timers
            .iter_mut()
            .filter(|r| r.kind == DueTimerKind::WaveOutDone && r.handle == handle)
        {
            timer.due_tick_ms = now_tick;
            if !std::mem::replace(&mut timer.returned, true) {
                headers.push(timer.header_va);
            }
        }
        if let Some(record) = self.wave_outs.iter_mut().find(|r| r.handle == handle) {
            record.frames_written = 0;
            record.started_frames = 0;
            record.started_tick = now_tick;
            record.paused_tick = None;
        }
        headers
    }

    /// Give up the buffer `handle` is busy with; its completion is due now.
    fn return_first_buffer(&mut self, handle: u64, now_tick: u32) -> Option<u64> {
        let timer = self
            .timers
            .iter_mut()
            .find(|r| r.kind == DueTimerKind::WaveOutDone && r.handle == handle && !r.returned)?;
        timer.due_tick_ms = now_tick;
        timer.returned = true;
        Some(timer.header_va)
    }

    /// Whether `handle` still has a buffer of the guest's.
    fn is_wave_out_busy(&self, handle: u64) -> bool {
        self.timers
            .iter()
            .any(|r| r.kind == DueTimerKind::WaveOutDone && r.handle == handle && !r.returned)
    }

    /// Forget `handle` and what it had queued.
    fn close_wave_out(&mut self, handle: u64) {
        self.timers
            .retain(|r| !(r.kind == DueTimerKind::WaveOutDone && r.handle == handle));
        self.wave_outs.retain(|r| r.handle != handle);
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
            .filter(|r| !self.is_held(r))
            .map(|r| {
                self.ms_to_record(r)
                    .unwrap_or_else(|| r.due_tick_ms.wrapping_sub(now_tick))
            })
            .filter(|delta| *delta < 0x8000_0000)
            .min()
    }

    /// Whether any timer/WOM_DONE entry is due right now.
    #[must_use]
    pub fn peek_due(&self, now_tick: u32) -> bool {
        self.timers.iter().any(|r| self.is_ready(r, now_tick))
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

/// `MMRESULT joyGetDevCapsW` / `joyGetPosEx`: no legacy winmm joystick attached.
fn handle_joy_unplugged(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const JOYERR_UNPLUGGED: u64 = 167;
    ctx.finish(JOYERR_UNPLUGGED)
}

crate::soft_dispatch::soft_exports! {
    ("closedriver", handle_driver_noop),
    ("defdriverproc", handle_def_driver_proc),
    ("joygetdevcapsw", handle_joy_unplugged),
    ("joygetposex", handle_joy_unplugged),
    ("mcidrivernotify", mci::handle_mci_driver_notify),
    ("mcifreecommandresource", mci::handle_mci_free_command_resource),
    ("mcigetdriverdata", mci::handle_mci_get_driver_data),
    ("mciloadcommandresource", mci::handle_mci_load_command_resource),
    ("mcisendcommanda", handle_mci_not_supported),
    ("mcisendcommandw", handle_mci_not_supported),
    ("mcisetdriverdata", mci::handle_mci_set_driver_data),
    ("midiinclose", handle_midi_no_driver),
    ("midiingetdevcapsa", handle_midi_no_driver),
    ("midiingetdevcapsw", handle_midi_in_get_dev_caps_w),
    ("midiingeterrortexta", handle_midi_out_get_error_text_a),
    ("midiingetnumdevs", handle_midi_in_get_num_devs),
    ("midiinopen", handle_midi_no_driver),
    ("midiinstart", handle_midi_no_driver),
    ("midiinstop", handle_midi_no_driver),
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
    ("mixerclose", handle_mixer_no_driver),
    ("mixergetcontroldetailsw", handle_mixer_no_driver),
    ("mixergetdevcapsw", handle_mixer_no_driver),
    ("mixergetid", handle_mixer_no_driver),
    ("mixergetlinecontrolsw", handle_mixer_no_driver),
    ("mixergetlineinfow", handle_mixer_no_driver),
    ("mixeropen", handle_mixer_no_driver),
    ("mixersetcontroldetails", handle_mixer_no_driver),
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
    ("timegetdevcaps", handle_time_get_dev_caps),
    ("timekillevent", handle_time_kill_event),
    ("timesetevent", handle_time_set_event),
    ("waveinaddbuffer", wave_in::handle_wave_in_add_buffer),
    ("waveinclose", wave_in::handle_wave_in_close),
    ("waveingetdevcapsw", wave_in::handle_wave_in_get_dev_caps::<true>),
    ("waveingeterrortextw", handle_wave_out_get_error_text_w),
    ("waveingetnumdevs", wave_in::handle_wave_in_get_num_devs),
    ("waveinmessage", handle_wave_out_message),
    ("waveinopen", wave_in::handle_wave_in_open),
    ("waveinprepareheader", handle_wave_out_prepare_header),
    ("waveinreset", wave_in::handle_wave_in_reset),
    ("waveinstart", wave_in::handle_wave_in_start),
    ("waveinstop", wave_in::handle_wave_in_stop),
    ("waveinunprepareheader", handle_wave_out_unprepare_header),
    ("waveoutclose", handle_wave_out_close),
    ("waveoutgetdevcapsw", handle_wave_out_get_dev_caps::<true>),
    ("waveoutgeterrortextw", handle_wave_out_get_error_text_w),
    ("waveoutgetnumdevs", handle_wave_out_get_num_devs),
    ("waveoutgetposition", handle_wave_out_get_position),
    ("waveoutgetvolume", handle_wave_out_get_volume),
    ("waveoutmessage", handle_wave_out_message),
    ("waveoutopen", handle_wave_out_open),
    ("waveoutpause", handle_wave_out_pause),
    ("waveoutprepareheader", handle_wave_out_prepare_header),
    ("waveoutreset", handle_wave_out_reset),
    ("waveoutrestart", handle_wave_out_restart),
    ("waveoutsetvolume", handle_wave_out_set_volume),
    ("waveoutunprepareheader", handle_wave_out_unprepare_header),
    ("waveoutwrite", handle_wave_out_write),
    ("midiinaddbuffer", handle_midi_no_driver),
    ("midiinmessage", handle_midi_no_driver),
    ("midiinprepareheader", handle_midi_no_driver),
    ("midiinreset", handle_midi_no_driver),
    ("midiinunprepareheader", handle_midi_no_driver),
    ("midioutclose", handle_midi_no_driver),
    ("midioutlongmsg", handle_midi_no_driver),
    ("midioutmessage", handle_midi_no_driver),
    ("midioutopen", handle_midi_no_driver),
    ("playsounda", handle_play_sound),
    ("playsoundw", handle_play_sound),
    ("waveingetdevcapsa", wave_in::handle_wave_in_get_dev_caps::<false>),
    ("waveoutgetdevcapsa", handle_wave_out_get_dev_caps::<false>),
    ("waveoutgeterrortexta", handle_midi_out_get_error_text_a),
    ("waveoutgetid", handle_wave_out_get_id),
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
        header_va: 0,
        frames: 0,
        returned: false,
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
    open_wave(ctx, WAVE_OUT_HANDLE)
}

/// Open the wave device `handle`, in either direction: both take the same
/// arguments.
fn open_wave(ctx: &mut HandlerContext<'_>, handle: u64) -> Result<WinApiHandlerResult> {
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
    // dwInstance (5th) and fdwOpen (6th) are stack arguments; a missing or
    // unreadable slot degrades to instance 0 / CALLBACK_NULL.
    let dw_instance = arg(engine, 4).unwrap_or(0);
    let fdw_open = arg(engine, 5).unwrap_or(0);

    // A query asks whether the format would do and opens nothing.
    let is_query = fdw_open & WAVE_FORMAT_QUERY != 0;
    if phwo == 0 && !is_query {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }

    // Parse the guest's WAVEFORMATEX (18 bytes): wFormatTag, nChannels,
    // nSamplesPerSec, nAvgBytesPerSec, nBlockAlign, wBitsPerSample, cbSize.
    // A missing/short format degrades to the CD-quality default so the
    // playback cadence stays sane.
    let format = read_wave_format(engine, format_va).unwrap_or(WaveFormat {
        tag: WAVE_FORMAT_PCM,
        channels: 2,
        samples_per_sec: 44_100,
        block_align: 4,
        bits_per_sample: 16,
    });
    if format.pcm().is_none() {
        return ctx.finish(WAVERR_BADFORMAT);
    }
    if is_query {
        return ctx.finish(MMSYSERR_NOERROR);
    }
    state.winmm().register_wave_out(
        handle,
        format,
        callback,
        dw_instance,
        fdw_open & CALLBACK_TYPEMASK,
    );

    write_guest_u64(engine, phwo, handle).context("failed to write the wave device's handle")?;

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
    let mut tag = u16::from_le_bytes([bytes[0], bytes[1]]);
    if tag == WAVE_FORMAT_EXTENSIBLE {
        // `SubFormat` is a GUID that starts with the tag it stands for.
        let mut sub_format = [0_u8; 2];
        engine
            .mem_read(format_va.checked_add(24)?, &mut sub_format)
            .ok()?;
        tag = u16::from_le_bytes(sub_format);
    }
    let channels = u16::from_le_bytes([bytes[2], bytes[3]]);
    let samples_per_sec = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let block_align = u16::from_le_bytes([bytes[12], bytes[13]]);
    let bits_per_sample = u16::from_le_bytes([bytes[14], bytes[15]]);
    if channels == 0 || samples_per_sec == 0 {
        return None;
    }
    Some(WaveFormat {
        tag,
        channels,
        samples_per_sec,
        block_align,
        bits_per_sample,
    })
}

/// Set and clear flags of the `WAVEHDR` at `header_va`; returns the old ones.
fn update_wave_header(
    engine: &mut dyn wie_cpu::CpuEngine,
    header_va: u64,
    set: u32,
    clear: u32,
) -> Result<u32> {
    const WAVEHDR_DWFLAGS: u64 = 24;
    let flags_va = header_va.saturating_add(WAVEHDR_DWFLAGS);
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(flags_va, &mut bytes)
        .context("failed to read WAVEHDR.dwFlags")?;
    let flags = u32::from_le_bytes(bytes);
    engine
        .mem_write(flags_va, &((flags & !clear) | set).to_le_bytes())
        .context("failed to update WAVEHDR.dwFlags")?;
    Ok(flags)
}

/// Hand the buffer of `header_va` back to the guest: it was played.
fn finish_wave_header(engine: &mut dyn wie_cpu::CpuEngine, header_va: u64) {
    // A guest that freed the header without waiting for it gets no answer.
    if header_va != 0
        && let Err(error) = update_wave_header(engine, header_va, WHDR_DONE, WHDR_INQUEUE)
    {
        tracing::debug!(%error, header_va, "waveOut: finished buffer is gone");
    }
}

/// Hand back the buffer of a due [`DueTimerKind::WaveOutDone`], recorded into if
/// its device is the microphone.
pub fn finish_wave_buffer(
    engine: &mut dyn wie_cpu::CpuEngine,
    winmm: &mut WinmmState,
    due: &DueTimer,
) {
    if due.returned {
        return;
    }
    if due.handle == wave_in::WAVE_IN_HANDLE
        && let Err(error) = wave_in::fill(engine, winmm, due.header_va)
    {
        tracing::debug!(%error, header_va = due.header_va, "waveIn: buffer is gone");
    }
    finish_wave_header(engine, due.header_va);
}

/// The clock the timers and the wave-out devices run on.
fn tick_now() -> u32 {
    u32::try_from(crate::kernel32::clock::tick_count_32() & u64::from(u32::MAX)).unwrap_or(0)
}

/// Handles `WINMM.dll!waveOutClose`: `WAVERR_STILLPLAYING` until every buffer
/// was handed back.
pub fn handle_wave_out_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let wave_out = ctx.engine.read_rcx()?;
    if state.winmm().is_wave_out_busy(wave_out) {
        return ctx.finish(WAVERR_STILLPLAYING);
    }
    state.winmm().close_wave_out(wave_out);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutPrepareHeader`.
pub fn handle_wave_out_prepare_header(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let header_va = engine
        .read_rdx()
        .context("failed to read RDX for waveOutPrepareHeader")?;
    if header_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    update_wave_header(engine, header_va, WHDR_PREPARED, 0)?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutUnprepareHeader`: `WAVERR_STILLPLAYING` for a
/// buffer the device still has.
pub fn handle_wave_out_unprepare_header(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let header_va = engine
        .read_rdx()
        .context("failed to read RDX for waveOutUnprepareHeader")?;
    if header_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    if update_wave_header(engine, header_va, 0, 0)? & WHDR_INQUEUE != 0 {
        return ctx.finish(WAVERR_STILLPLAYING);
    }
    update_wave_header(engine, header_va, 0, WHDR_PREPARED)?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutWrite`.
///
/// The buffer's PCM bytes land in the playback sink *and* the host audio sink
/// ([`crate::audio_out`]). The header stays `WHDR_INQUEUE` until the device's
/// clock is past the buffer's end; the pump then marks it `WHDR_DONE` and
/// delivers the `WOM_DONE`.
pub fn handle_wave_out_write(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WAVEHDR_LDATA: u64 = 0;
    const WAVEHDR_DWBUFFERLENGTH: u64 = 8;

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
    let Some(format) = state.winmm().wave_out_format(wave_out) else {
        return ctx.finish(MMSYSERR_INVALHANDLE);
    };
    if let Some(pcm_format) = format.pcm() {
        state.audio().sink().submit_pcm(
            crate::audio_out::Stream::Winmm,
            &pcm_buffer,
            pcm_format,
            (1.0, 1.0),
        );
    }

    update_wave_header(engine, header_va, WHDR_INQUEUE, WHDR_DONE)?;
    let frames = u64::from(buffer_length) / u64::from(format.block_align.max(1));
    state
        .winmm()
        .queue_wave_out_buffer(wave_out, header_va, frames, tick_now());
    wake_the_primary(state);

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
const MMSYSERR_NODRIVER: u64 = 6;

/// Handles `WINMM.dll!waveOutGetDevCapsW` — the single fake wave-out device's
/// capabilities (kept consistent with `waveOutGetNumDevs` = 1).
pub fn handle_wave_out_get_dev_caps<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (caps_va, size) = (ctx.engine.read_rdx()?, ctx.engine.read_r8()? & 0xffff_ffff);
    if caps_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    write_wave_caps::<WIDE>(ctx, caps_va, size, "WIE Virtual Audio")?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// Write the first `size` bytes of a `WAVEOUTCAPS`, or of the `WAVEINCAPS` that
/// is the same without the last field: `wMid`, `wPid`, `vDriverVersion`,
/// `szPname[32]`, `dwFormats`, `wChannels`, `wReserved1`, `dwSupport`.
fn write_wave_caps<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
    caps_va: u64,
    size: u64,
    name: &str,
) -> Result<()> {
    let mut caps = vec![0_u8; 8];
    if WIDE {
        caps.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        caps.resize(72, 0);
    } else {
        caps.extend_from_slice(name.as_bytes());
        caps.resize(40, 0);
    }
    caps.extend_from_slice(&0xFFFF_u32.to_le_bytes()); // every WAVE_FORMAT_*
    caps.extend_from_slice(&2_u32.to_le_bytes()); // stereo
    caps.extend_from_slice(&0_u32.to_le_bytes());
    let size = usize::try_from(size).unwrap_or(0).min(caps.len());
    ctx.engine
        .mem_write(caps_va, caps.get(..size).unwrap_or(&caps))
        .context("failed to write the wave device's description")
}

/// `PlaySoundW(name, module, flags)`.
///
/// shortcut: silent, play the file when a program's sounds are missed.
fn handle_play_sound(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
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

/// Handles the `WINMM.dll!mixer*` family — no mixer driver, so
/// every operation fails with `MMSYSERR_NODRIVER`.
pub fn handle_mixer_no_driver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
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

/// Handles `WINMM.dll!waveOutPause`.
pub fn handle_wave_out_pause(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    pause_wave_out(ctx, true)
}

/// Handles `WINMM.dll!waveOutRestart`.
pub fn handle_wave_out_restart(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    pause_wave_out(ctx, false)
}

/// Stop the device in RCX, or let it go on where it stopped.
fn pause_wave_out(ctx: &mut HandlerContext<'_>, paused: bool) -> Result<WinApiHandlerResult> {
    let wave_out = ctx.engine.read_rcx()?;
    let state = &mut *ctx.state;
    if !state.winmm().pause_wave_out(wave_out, paused, tick_now()) {
        return ctx.finish(MMSYSERR_INVALHANDLE);
    }
    state
        .audio()
        .sink()
        .set_paused(crate::audio_out::Stream::Winmm, paused);
    wake_the_primary(state);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutGetPosition(hwo, MMTIME *, cb)`.
pub fn handle_wave_out_get_position(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const TIME_MS: u32 = 1;
    const TIME_SAMPLES: u32 = 2;
    const TIME_BYTES: u32 = 4;

    let engine = &mut *ctx.engine;
    let wave_out = engine.read_rcx()?;
    let time_va = engine.read_rdx()?;
    if time_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    let winmm = ctx.state.winmm();
    let Some(record) = winmm.wave_outs.iter().find(|r| r.handle == wave_out) else {
        return ctx.finish(MMSYSERR_INVALHANDLE);
    };
    let frames = record.position(tick_now());
    let rate = u64::from(record.format.samples_per_sec.max(1));
    let asked = crate::guest_memory::read_u32(engine, time_va)?;
    let (kind, value) = match asked {
        TIME_MS => (TIME_MS, frames.saturating_mul(1000) / rate),
        TIME_SAMPLES => (TIME_SAMPLES, frames),
        // What a driver answers instead of a format it does not count in.
        _ => (
            TIME_BYTES,
            frames.saturating_mul(u64::from(record.format.block_align)),
        ),
    };
    // The counters are 32 bits wide and wrap.
    let value = u32::try_from(value & u64::from(u32::MAX))?;
    engine.mem_write(time_va, &kind.to_le_bytes())?;
    engine.mem_write(time_va.saturating_add(4), &value.to_le_bytes())?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// The error text for the common `MMSYSERR_*` codes.
fn mmsys_error_text(error_code: u64) -> &'static str {
    match error_code {
        MMSYSERR_NOERROR => "No error.",
        MMSYSERR_INVALPARAM => "Invalid parameter.",
        MMSYSERR_NODRIVER => "No device driver is present.",
        WAVERR_BADFORMAT => "The specified format is not supported.",
        WAVERR_STILLPLAYING => "Media data is still playing.",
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

/// `MMRESULT waveOutGetID(HWAVEOUT hwo, LPUINT puDeviceID)`.
fn handle_wave_out_get_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    crate::guest_memory::write_u32(ctx.engine, out, 0)?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutReset`: silence at once, and every buffer back.
pub fn handle_wave_out_reset(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let wave_out = ctx.engine.read_rcx()?;
    let state = &mut *ctx.state;
    for header_va in state.winmm().reset_wave_out(wave_out, tick_now()) {
        finish_wave_header(ctx.engine, header_va);
    }
    state.audio().sink().clear(crate::audio_out::Stream::Winmm);
    wake_the_primary(state);
    ctx.finish(MMSYSERR_NOERROR)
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

/// Handles `WINMM.dll!timeGetDevCaps(TIMECAPS *, cb)`: 1 ms to 1000 s.
pub fn handle_time_get_dev_caps(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let (caps_va, size) = (engine.read_rcx()?, engine.read_rdx()? & 0xffff_ffff);
    if caps_va == 0 || size < 8 {
        return ctx.finish(TIMERR_NOCANDO);
    }
    engine.mem_write(caps_va, &1_u32.to_le_bytes())?;
    engine.mem_write(caps_va.saturating_add(4), &1_000_000_u32.to_le_bytes())?;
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

/// Handles `WINMM.dll!mciSendCommandA/W` — no MCI devices are open, so return
/// `MCIERR_UNSUPPORTED_FUNCTION` (274).
fn handle_mci_not_supported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const MCIERR_UNSUPPORTED_FUNCTION: u64 = 274;
    ctx.finish(MCIERR_UNSUPPORTED_FUNCTION)
}

/// Handles `WINMM.dll!waveOutGetVolume(hwo, pdwVolume)`: reports full stereo
/// volume (`0xFFFF_FFFF`).
fn handle_wave_out_get_volume(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_va = ctx.engine.read_rdx()?;
    if out_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    ctx.engine.mem_write(out_va, &u32::MAX.to_le_bytes())?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveOutSetVolume(hwo, dwVolume)`: accepted as a no-op.
fn handle_wave_out_set_volume(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(MMSYSERR_NOERROR)
}
