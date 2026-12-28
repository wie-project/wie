//! Handles modern non-graphics Windows audio & multimedia host builtins:
//! `AVRT.dll`, `MMDEVAPI.dll`, `AUDIOSES.dll`, and `DSOUND.dll`.
//!
//! Host strategy: pure Rust (zero `unsafe`).
//! * `AVRT.dll` (MMCSS) tracks live task handles so audio threads
//!   (`AvSetMmThreadCharacteristicsW/A`, `AvSetMmThreadPriority`,
//!   `AvRevertMmThreadCharacteristics`) succeed cleanly.
//! * `DSOUND.dll` exposes real guest COM objects (`IDirectSound8` and
//!   `IDirectSoundBuffer8`) with backing guest-heap PCM buffers, `Lock`/`Unlock`,
//!   `Play`/`Stop`, position tracking, volume/pan/frequency state, and caps.
//!   `Unlock` hands the written region to the host sink
//!   ([`crate::audio_out`]), that buffer's volume and pan becoming the channel
//!   gains, so an effect plays on the speakers; bytes written before `Play`
//!   wait for it and are flushed on the call.
//! * `MMDEVAPI.dll` / `AUDIOSES.dll` implement the full WASAPI render pipeline
//!   (`DllGetClassObject` -> `IClassFactory` -> `IMMDeviceEnumerator` ->
//!   `IMMDeviceCollection` / `IMMDevice` -> `IPropertyStore` / `IAudioClient` ->
//!   `IAudioRenderClient`) backed by a 48 kHz stereo float32 virtual render endpoint.
//!   `IAudioClient::Start` starts the host device and every
//!   `IAudioRenderClient::ReleaseBuffer` hands its frames to the same sink.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use foldhash::{HashMap, HashMapExt};

mod session;

use crate::audio_out::{
    AudioSink, PcmFormat, Stream, WAVE_FORMAT_IEEE_FLOAT, dsound_pan_gains, dsound_volume_gain,
};
use crate::fake_va::HostComIface;
use crate::guest_memory::{
    read_bytes, read_u32, read_u64, write_bytes, write_u16, write_u32, write_u64,
};
use crate::host_com::{IID_ICLASSFACTORY, IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::sync_obj::EventObject;
use crate::win64_args::arg;
use crate::{HandlerContext, KernelObject, WinApiHandlerResult};

const S_OK: u64 = 0;
const S_FALSE: u64 = 1;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;
const STG_E_ACCESSDENIED: u64 = 0x8003_0005;
const DSERR_NODRIVER: u64 = 0x8878_0078;
const FIRST_AVRT_HANDLE: u64 = 0x5600_0001;

/// `CLSID_MMDeviceEnumerator` = `{BCDE0395-E52F-467C-8E3D-C4579291692E}`.
pub(crate) const CLSID_MMDEVICE_ENUMERATOR: [u8; 16] = [
    0x95, 0x03, 0xDE, 0xBC, 0x2F, 0xE5, 0x7C, 0x46, 0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E,
];

/// `IID_IMMDeviceEnumerator` = `{A95664D2-9614-4F35-A746-DE8DB63617E6}`.
pub(crate) const IID_IMMDEVICE_ENUMERATOR: [u8; 16] = [
    0xD2, 0x64, 0x56, 0xA9, 0x14, 0x96, 0x35, 0x4F, 0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6,
];

/// `IID_IAudioClient` = `{1CB9AD4C-DBFA-4C32-B178-C2F568A703B2}`.
pub(crate) const IID_IAUDIO_CLIENT: [u8; 16] = [
    0x4C, 0xAD, 0xB9, 0x1C, 0xFA, 0xDB, 0x32, 0x4C, 0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2,
];

/// `IID_IAudioRenderClient` = `{F294ACFC-3146-4483-A7BF-ADDCA7C260E2}`.
pub(crate) const IID_IAUDIO_RENDER_CLIENT: [u8; 16] = [
    0xFC, 0xAC, 0x94, 0xF2, 0x46, 0x31, 0x83, 0x44, 0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2,
];

/// `IID_IDirectSound` = `{279AFA83-4981-11CE-A521-0020AF0BE560}`.
const IID_IDIRECTSOUND: [u8; 16] = [
    0x83, 0xFA, 0x9A, 0x27, 0x81, 0x49, 0xCE, 0x11, 0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60,
];

/// `IID_IDirectSound8` = `{C50A7E93-F395-4834-9EF6-7FA99DE50966}`.
const IID_IDIRECTSOUND8: [u8; 16] = [
    0x93, 0x7E, 0x0A, 0xC5, 0x95, 0xF3, 0x34, 0x48, 0x9E, 0xF6, 0x7F, 0xA9, 0x9D, 0xE5, 0x09, 0x66,
];

/// `IID_IDirectSoundBuffer` = `{279AFA85-4981-11CE-A521-0020AF0BE560}`.
const IID_IDIRECTSOUNDBUFFER: [u8; 16] = [
    0x85, 0xFA, 0x9A, 0x27, 0x81, 0x49, 0xCE, 0x11, 0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60,
];

/// `IID_IDirectSoundBuffer8` = `{6825A449-7524-4D82-920F-50E36AB3AB1E}`.
const IID_IDIRECTSOUNDBUFFER8: [u8; 16] = [
    0x49, 0xA4, 0x25, 0x68, 0x24, 0x75, 0x82, 0x4D, 0x92, 0x0F, 0x50, 0xE3, 0x6A, 0xB3, 0xAB, 0x1E,
];

/// Virtual WIE audio endpoint GUID.
const WIE_DEFAULT_AUDIO_GUID: [u8; 16] = [
    0x57, 0x49, 0x45, 0x01, 0xA0, 0xD1, 0x11, 0x4E, 0x90, 0x01, 0x00, 0xAA, 0x00, 0x57, 0x49, 0x45,
];

const DEFAULT_SAMPLE_RATE: u32 = 48_000;
const DEFAULT_CHANNELS: u16 = 2;
const DEFAULT_BITS_PER_SAMPLE: u16 = 32;
/// More frames asked for than the buffer has free (audioclient.h).
const AUDCLNT_E_BUFFER_TOO_LARGE: u64 = 0x8889_0006;
const DEFAULT_WASAPI_BUFFER_FRAMES: u32 = 4800; // 100 ms @ 48 kHz
/// `WAVE_FORMAT_EXTENSIBLE` — `GetMixFormat`'s tag, which `Initialize` may be
/// handed straight back.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// PCM this many bytes of `dsound` content written before `Play` may be held
/// for it (1 MiB, ~5.5 s of CD audio): enough for the "fill, then play" shape
/// and bounded so a guest that only ever writes cannot grow the host.
const PRELOAD_CAP: usize = 1024 * 1024;

#[derive(Debug, Clone)]
struct DSoundDevice {
    refcount: u32,
    speaker_config: u32,
}

#[derive(Debug, Clone)]
struct DSoundBuffer {
    refcount: u32,
    guest_pcm_va: u64,
    buffer_bytes: u32,
    flags: u32,
    playing: bool,
    looping: bool,
    play_cursor: u32,
    volume: i32,
    pan: i32,
    frequency: u32,
    channels: u16,
    bits_per_sample: u16,
    format_tag: u16,
    total_bytes_written: u64,
    /// PCM unlocked while the buffer was stopped, waiting for `Play`.
    preload: Vec<u8>,
}

#[derive(Debug, Clone)]
struct WasapiClient {
    refcount: u32,
    buffer_frames: u32,
    bytes_per_frame: u32,
    /// `WAVEFORMATEX::wFormatTag` from `Initialize` (or the mix format's).
    format_tag: u16,
    /// `WAVEFORMATEX::nChannels` from `Initialize`.
    channels: u16,
    /// `WAVEFORMATEX::nSamplesPerSec` from `Initialize`.
    sample_rate: u32,
    /// `WAVEFORMATEX::wBitsPerSample` from `Initialize`.
    bits_per_sample: u16,
    started: bool,
    event_handle: u64,
    /// Keeps the thread that sets `event_handle` going, while the stream plays.
    pulse: Option<Arc<()>>,
    render_buf_va: u64,
    frames_rendered: u64,
    /// Frames written and not played yet, as of `counted_at`.
    queued_frames: u32,
    counted_at: Instant,
}

impl WasapiClient {
    /// `GetCurrentPadding`: what is still queued at `now`. The clock plays the
    /// frames, not the device, so that a run without a device paces the same.
    fn padding(&mut self, now: Instant) -> u32 {
        let elapsed = now.saturating_duration_since(self.counted_at);
        if !self.started {
            self.counted_at = now;
            return self.queued_frames;
        }
        // The device takes the frames of one 10 ms period at a time, as on
        // Windows: a program that polls would else write them one by one.
        let periods = u32::try_from(elapsed.as_millis() / 10).unwrap_or(u32::MAX);
        let played = periods.saturating_mul(self.sample_rate / 100);
        if played < self.queued_frames {
            self.queued_frames -= played;
            self.counted_at += Duration::from_millis(10) * periods;
        } else {
            self.queued_frames = 0;
            self.counted_at = now;
        }
        self.queued_frames
    }
}

/// Set `event` once per 10 ms device period, from one period after `started`,
/// until the returned token or the event is dropped.
fn pulse(event: &Arc<EventObject>, started: Instant) -> std::io::Result<Arc<()>> {
    let token = Arc::new(());
    let (playing, event) = (Arc::downgrade(&token), Arc::downgrade(event));
    drop(
        std::thread::Builder::new()
            .name("wie-audio-pulse".into())
            .spawn(move || {
                let mut due = started;
                loop {
                    due += Duration::from_millis(10);
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    let (Some(_), Some(event)) = (playing.upgrade(), event.upgrade()) else {
                        return;
                    };
                    event.set();
                }
            })?,
    );
    Ok(token)
}

/// Live handle and COM object tables for `avrt.dll`, `mmdevapi.dll`,
/// `audioses.dll`, and `dsound.dll`, plus the host sink every one of them
/// plays through.
#[derive(Debug)]
pub struct AudioState {
    avrt_tasks: HashMap<u64, u32>,
    next_handle: u64,
    dsound_devices: HashMap<u64, DSoundDevice>,
    dsound_buffers: HashMap<u64, DSoundBuffer>,
    com_refcounts: HashMap<u64, u32>,
    wasapi_clients: HashMap<u64, WasapiClient>,
    render_client_to_audio_client: HashMap<u64, u64>,
    clock_to_audio_client: HashMap<u64, u64>,
    /// `ISimpleAudioVolume`: 0 to 1, for all the program plays through WASAPI.
    session_volume: f32,
    session_muted: bool,
    sink: AudioSink,
}

impl Default for AudioState {
    fn default() -> Self {
        Self {
            avrt_tasks: HashMap::new(),
            next_handle: FIRST_AVRT_HANDLE,
            dsound_devices: HashMap::new(),
            dsound_buffers: HashMap::new(),
            com_refcounts: HashMap::new(),
            wasapi_clients: HashMap::new(),
            render_client_to_audio_client: HashMap::new(),
            clock_to_audio_client: HashMap::new(),
            session_volume: 1.0,
            session_muted: false,
            sink: AudioSink::default(),
        }
    }
}

impl AudioState {
    /// The host sink `dsound` and WASAPI play through.
    ///
    /// One sink for the whole session: `winmm` and `xaudio2` reach the same one
    /// through their own handlers, which is what makes two APIs' output mix
    /// instead of taking turns.
    pub fn sink(&mut self) -> &mut AudioSink {
        &mut self.sink
    }

    fn alloc_task(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        self.avrt_tasks.insert(h, 0);
        h
    }

    fn add_ref_generic(&mut self, obj: u64) -> u32 {
        let rc = self.com_refcounts.entry(obj).or_insert(1);
        *rc = rc.saturating_add(1);
        *rc
    }

    fn release_generic(&mut self, obj: u64) -> u32 {
        let Some(rc) = self.com_refcounts.get_mut(&obj) else {
            return 0;
        };
        *rc = rc.saturating_sub(1);
        let remaining = *rc;
        if remaining == 0 {
            self.com_refcounts.remove(&obj);
            self.clock_to_audio_client.remove(&obj);
        }
        remaining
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
    ("activateaudiointerfaceasync", handle_e_notimpl),
    ("dllcanunloadnow", handle_s_ok),
    ("dllgetclassobject", handle_mmdevapi_get_class_object),
    // DSOUND.dll
    ("directsoundcapturecreate", handle_ds_nodriver),
    ("directsoundcapturecreate8", handle_ds_nodriver),
    ("directsoundcaptureenumeratea", handle_s_ok),
    ("directsoundcaptureenumeratew", handle_s_ok),
    ("directsoundcreate", handle_directsound_create),
    ("directsoundcreate8", handle_directsound_create),
    ("directsoundenumeratea", handle_s_ok),
    ("directsoundenumeratew", handle_s_ok),
    ("getdeviceid", handle_get_device_id),
}

/// Dispatch an `AVRT.dll` / `MMDEVAPI.dll` / `AUDIOSES.dll` / `DSOUND.dll`
/// flat export or host COM vtable slot.
pub fn dispatch_audio(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        return dispatch_audio_com(ctx, prefix, slot);
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── AVRT.dll ──────────────────────────────────────────────────────────────────

fn handle_av_set_task(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _task_name = ctx.engine.read_rcx()?;
    let task_idx_ptr = ctx.engine.read_rdx()?;
    if task_idx_ptr != 0 {
        write_u32(&mut *ctx.engine, task_idx_ptr, 1)?;
    }
    let handle = ctx.state.audio().alloc_task();
    ctx.finish(handle)
}

fn handle_av_revert(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let removed = ctx.state.audio().avrt_tasks.remove(&handle).is_some();
    ctx.finish(u64::from(removed))
}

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

// ── DSOUND.dll flat exports ───────────────────────────────────────────────────

/// How a `dsound` buffer's PCM is handed to the host sink: its own format, and
/// its `SetVolume`/`SetPan` state as the two channel gains.
///
/// `None` when the buffer's format is one the sink cannot decode (24-bit, a
/// float width it does not take), which drops the audio rather than playing
/// noise at the wrong bit depth.
fn dsound_play_format(buffer: &DSoundBuffer) -> Option<(PcmFormat, (f32, f32))> {
    let format = PcmFormat::from_wave(
        buffer.format_tag,
        buffer.channels,
        buffer.frequency,
        buffer.bits_per_sample,
    )?;
    let volume = dsound_volume_gain(buffer.volume);
    let (left, right) = dsound_pan_gains(buffer.pan);
    Some((format, (volume * left, volume * right)))
}

/// `HRESULT DirectSoundCreate[8](LPCGUID pcGuidDevice, LPDIRECTSOUND8 *ppDS, LPUNKNOWN pUnkOuter)`
fn handle_directsound_create(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_ds = ctx.engine.read_rdx()?;
    if pp_ds == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let obj = alloc_host_com_object(&mut *ctx.engine, ctx.state, HostComIface::DirectSound8, 12)?;
    if obj == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.audio().dsound_devices.insert(
        obj,
        DSoundDevice {
            refcount: 1,
            speaker_config: 2, // DSSPEAKER_STEREO
        },
    );
    write_u64(&mut *ctx.engine, pp_ds, obj)?;
    ctx.finish(S_OK)
}

/// `HRESULT GetDeviceID(LPCGUID pGuidSrc, LPGUID pGuidDest)`
fn handle_get_device_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dest = ctx.engine.read_rdx()?;
    if dest == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    write_bytes(&mut *ctx.engine, dest, &WIE_DEFAULT_AUDIO_GUID)?;
    ctx.finish(S_OK)
}

fn handle_ds_nodriver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rdx()?;
    if out_ptr != 0 {
        drop(write_u64(&mut *ctx.engine, out_ptr, 0));
    }
    ctx.finish(DSERR_NODRIVER)
}

// ── MMDEVAPI.dll flat exports ─────────────────────────────────────────────────

/// `HRESULT DllGetClassObject(REFCLSID rclsid, REFIID riid, LPVOID *ppv)`
fn handle_mmdevapi_get_class_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let clsid_ptr = ctx.engine.read_rcx()?;
    let riid_ptr = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if clsid_ptr == 0 || riid_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut clsid = [0u8; 16];
    let mut riid = [0u8; 16];
    read_bytes(&mut *ctx.engine, clsid_ptr, &mut clsid)?;
    read_bytes(&mut *ctx.engine, riid_ptr, &mut riid)?;
    if clsid != CLSID_MMDEVICE_ENUMERATOR {
        return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
    }
    if riid != IID_ICLASSFACTORY && riid != IID_IUNKNOWN {
        return ctx.finish(E_NOINTERFACE);
    }
    let factory = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::AudioClassFactory,
        5,
    )?;
    if factory == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.audio().com_refcounts.insert(factory, 1);
    write_u64(&mut *ctx.engine, ppv, factory)?;
    ctx.finish(S_OK)
}

fn handle_s_ok(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

fn handle_e_notimpl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

// ── COM dispatch router ───────────────────────────────────────────────────────

fn dispatch_audio_com(
    ctx: &mut HandlerContext<'_>,
    prefix: &str,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let res = match prefix {
        "IDirectSound8" => dispatch_dsound_device(ctx, slot)?,
        "IDirectSoundBuffer8" => dispatch_dsound_buffer(ctx, slot)?,
        "IAudioClassFactory" => dispatch_audio_class_factory(ctx, slot)?,
        "IMMDeviceEnumerator" => dispatch_mmdev_enumerator(ctx, slot)?,
        "IMMDeviceCollection" => dispatch_mmdev_collection(ctx, slot)?,
        "IMMDevice" => dispatch_mmdev_device(ctx, slot)?,
        "IPropertyStore" => dispatch_property_store(ctx, slot)?,
        "IAudioClient" => dispatch_audio_client(ctx, slot)?,
        "IAudioRenderClient" => dispatch_audio_render_client(ctx, slot)?,
        "IAudioClock" => session::clock(ctx, slot)?,
        "ISimpleAudioVolume" => session::simple_volume(ctx, slot)?,
        "IAudioSessionManager" => session::session_manager(ctx, slot)?,
        "IAudioSessionControl" => session::session_control(ctx, slot)?,
        "IAudioEndpointVolume" => session::endpoint_volume(ctx, slot)?,
        _ => return Ok(None),
    };
    Ok(Some(res))
}

// ── IDirectSound8 (12 slots) ──────────────────────────────────────────────────

fn dispatch_dsound_device(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 0: QueryInterface(this, riid, ppv)
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN || iid == IID_IDIRECTSOUND || iid == IID_IDIRECTSOUND8 {
                    if let Some(dev) = ctx.state.audio().dsound_devices.get_mut(&this) {
                        dev.refcount = dev.refcount.saturating_add(1);
                    }
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(E_NOINTERFACE)
        }
        // 1: AddRef
        1 => {
            let rc = ctx
                .state
                .audio()
                .dsound_devices
                .get_mut(&this)
                .map_or(1, |d| {
                    d.refcount = d.refcount.saturating_add(1);
                    d.refcount
                });
            ctx.finish(u64::from(rc))
        }
        // 2: Release
        2 => {
            let rc = if let Some(d) = ctx.state.audio().dsound_devices.get_mut(&this) {
                d.refcount = d.refcount.saturating_sub(1);
                d.refcount
            } else {
                0
            };
            if rc == 0 {
                ctx.state.audio().dsound_devices.remove(&this);
            }
            ctx.finish(u64::from(rc))
        }
        // 3: CreateSoundBuffer(this, pcDSBufferDesc, ppDSBuffer, pUnkOuter)
        3 => {
            let desc_ptr = ctx.engine.read_rdx()?;
            let pp_buf = ctx.engine.read_r8()?;
            if desc_ptr == 0 || pp_buf == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            // DSBUFFERDESC (64-bit): dwSize@0, dwFlags@4, dwBufferBytes@8, dwReserved@12, lpwfxFormat@16
            let flags = read_u32(&mut *ctx.engine, desc_ptr + 4)?;
            let mut buffer_bytes = read_u32(&mut *ctx.engine, desc_ptr + 8)?;
            if buffer_bytes == 0 {
                buffer_bytes = 32_768; // Primary buffer default size
            }
            let wfx_ptr = crate::guest_memory::read_u64(&mut *ctx.engine, desc_ptr + 16)?;
            let (format_tag, channels, frequency, bits_per_sample) = if wfx_ptr != 0 {
                let tag = crate::guest_memory::read_u16(&mut *ctx.engine, wfx_ptr)?;
                let ch = crate::guest_memory::read_u16(&mut *ctx.engine, wfx_ptr + 2)?;
                let rate = read_u32(&mut *ctx.engine, wfx_ptr + 4)?;
                let bits = crate::guest_memory::read_u16(&mut *ctx.engine, wfx_ptr + 14)?;
                (
                    tag,
                    if ch == 0 { 2 } else { ch },
                    if rate == 0 { DEFAULT_SAMPLE_RATE } else { rate },
                    if bits == 0 { 16 } else { bits },
                )
            } else {
                (1, 2, DEFAULT_SAMPLE_RATE, 16)
            };

            let pcm_va = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(&mut *ctx.engine, u64::from(buffer_bytes));
            if pcm_va == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let buf_obj = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DirectSoundBuffer8,
                22,
            )?;
            if buf_obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().dsound_buffers.insert(
                buf_obj,
                DSoundBuffer {
                    refcount: 1,
                    guest_pcm_va: pcm_va,
                    buffer_bytes,
                    flags,
                    playing: false,
                    looping: false,
                    play_cursor: 0,
                    volume: 0,
                    pan: 0,
                    frequency,
                    channels,
                    bits_per_sample,
                    format_tag,
                    total_bytes_written: 0,
                    preload: Vec::new(),
                },
            );
            write_u64(&mut *ctx.engine, pp_buf, buf_obj)?;
            ctx.finish(S_OK)
        }
        // 4: GetCaps(this, pDSCaps)
        4 => {
            let caps_ptr = ctx.engine.read_rdx()?;
            if caps_ptr == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let mut caps = [0u8; 96];
            caps[0..4].copy_from_slice(&96u32.to_le_bytes()); // dwSize
            // DSCAPS_PRIMARYMONO | PRIMARYSTEREO | PRIMARY8BIT | PRIMARY16BIT | CONTINUOUSRATE | SECONDARY*
            caps[4..8].copy_from_slice(&0x0000_0F1Fu32.to_le_bytes()); // dwFlags
            caps[8..12].copy_from_slice(&100u32.to_le_bytes()); // dwMinSecondarySampleRate
            caps[12..16].copy_from_slice(&200_000u32.to_le_bytes()); // dwMaxSecondarySampleRate
            caps[16..20].copy_from_slice(&1u32.to_le_bytes()); // dwPrimaryBuffers
            write_bytes(&mut *ctx.engine, caps_ptr, &caps)?;
            ctx.finish(S_OK)
        }
        // 5: DuplicateSoundBuffer(this, pOriginal, ppDuplicate)
        5 => {
            let orig = ctx.engine.read_rdx()?;
            let pp_dup = ctx.engine.read_r8()?;
            if pp_dup == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let Some(mut cloned) = ctx.state.audio().dsound_buffers.get(&orig).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            cloned.refcount = 1;
            let dup = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DirectSoundBuffer8,
                22,
            )?;
            if dup == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().dsound_buffers.insert(dup, cloned);
            write_u64(&mut *ctx.engine, pp_dup, dup)?;
            ctx.finish(S_OK)
        }
        // 6: SetCooperativeLevel, 7: Compact, 10: Initialize
        6 | 7 | 10 => ctx.finish(S_OK),
        // 8: GetSpeakerConfig(this, pdwSpeakerConfig)
        8 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let cfg = ctx
                .state
                .audio()
                .dsound_devices
                .get(&this)
                .map_or(2, |d| d.speaker_config);
            write_u32(&mut *ctx.engine, out, cfg)?;
            ctx.finish(S_OK)
        }
        // 9: SetSpeakerConfig(this, dwSpeakerConfig)
        9 => {
            let cfg = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetSpeakerConfig")?;
            if let Some(d) = ctx.state.audio().dsound_devices.get_mut(&this) {
                d.speaker_config = cfg;
            }
            ctx.finish(S_OK)
        }
        // 11: VerifyCertification(this, pdwCertified)
        11 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                write_u32(&mut *ctx.engine, out, 0)?; // DS_CERTIFIED
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDirectSoundBuffer8 (22 slots) ────────────────────────────────────────────

fn dispatch_dsound_buffer(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 0: QueryInterface
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN
                    || iid == IID_IDIRECTSOUNDBUFFER
                    || iid == IID_IDIRECTSOUNDBUFFER8
                {
                    if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                        b.refcount = b.refcount.saturating_add(1);
                    }
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(E_NOINTERFACE)
        }
        // 1: AddRef
        1 => {
            let rc = ctx
                .state
                .audio()
                .dsound_buffers
                .get_mut(&this)
                .map_or(1, |b| {
                    b.refcount = b.refcount.saturating_add(1);
                    b.refcount
                });
            ctx.finish(u64::from(rc))
        }
        // 2: Release
        2 => {
            let rc = if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                b.refcount = b.refcount.saturating_sub(1);
                b.refcount
            } else {
                0
            };
            if rc == 0 {
                ctx.state.audio().dsound_buffers.remove(&this);
            }
            ctx.finish(u64::from(rc))
        }
        // 3: GetCaps(this, pDSBufferCaps)
        3 => {
            let caps_ptr = ctx.engine.read_rdx()?;
            if caps_ptr == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let (flags, size) = ctx
                .state
                .audio()
                .dsound_buffers
                .get(&this)
                .map_or((0, 0), |b| (b.flags, b.buffer_bytes));
            write_u32(&mut *ctx.engine, caps_ptr, 20)?; // dwSize
            write_u32(&mut *ctx.engine, caps_ptr + 4, flags)?;
            write_u32(&mut *ctx.engine, caps_ptr + 8, size)?;
            write_u32(&mut *ctx.engine, caps_ptr + 12, 0)?;
            write_u32(&mut *ctx.engine, caps_ptr + 16, 0)?;
            ctx.finish(S_OK)
        }
        // 4: GetCurrentPosition(this, pdwCurrentPlayCursor, pdwCurrentWriteCursor)
        4 => {
            let play_ptr = ctx.engine.read_rdx()?;
            let write_ptr = ctx.engine.read_r8()?;
            let (play_pos, write_pos) =
                if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                    if b.playing && b.buffer_bytes > 0 {
                        // Advance play cursor modestly on poll so streaming loops make progress.
                        let step = (b.buffer_bytes / 16).max(64);
                        b.play_cursor = b.play_cursor.wrapping_add(step) % b.buffer_bytes;
                    }
                    let w = if b.buffer_bytes > 0 {
                        (b.play_cursor + 256) % b.buffer_bytes
                    } else {
                        0
                    };
                    (b.play_cursor, w)
                } else {
                    (0, 0)
                };
            if play_ptr != 0 {
                write_u32(&mut *ctx.engine, play_ptr, play_pos)?;
            }
            if write_ptr != 0 {
                write_u32(&mut *ctx.engine, write_ptr, write_pos)?;
            }
            ctx.finish(S_OK)
        }
        // 5: GetFormat(this, pwfxFormat, dwSizeAllocated, pdwSizeWritten)
        5 => {
            let wfx_ptr = ctx.engine.read_rdx()?;
            let alloc_sz = crate::kernel32::low_u32(ctx.engine.read_r8()?, "GetFormat")?;
            let written_ptr = ctx.engine.read_r9()?;
            if written_ptr != 0 {
                write_u32(&mut *ctx.engine, written_ptr, 18)?;
            }
            if wfx_ptr != 0 && alloc_sz >= 18 {
                let (tag, ch, rate, bits) = ctx
                    .state
                    .audio()
                    .dsound_buffers
                    .get(&this)
                    .map_or((1, 2, DEFAULT_SAMPLE_RATE, 16), |b| {
                        (b.format_tag, b.channels, b.frequency, b.bits_per_sample)
                    });
                let block_align = ch.saturating_mul(bits / 8);
                let avg_bps = rate.saturating_mul(u32::from(block_align));
                write_u16(&mut *ctx.engine, wfx_ptr, tag)?;
                write_u16(&mut *ctx.engine, wfx_ptr + 2, ch)?;
                write_u32(&mut *ctx.engine, wfx_ptr + 4, rate)?;
                write_u32(&mut *ctx.engine, wfx_ptr + 8, avg_bps)?;
                write_u16(&mut *ctx.engine, wfx_ptr + 12, block_align)?;
                write_u16(&mut *ctx.engine, wfx_ptr + 14, bits)?;
                write_u16(&mut *ctx.engine, wfx_ptr + 16, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 6: GetVolume(this, plVolume)
        6 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                let v = ctx
                    .state
                    .audio()
                    .dsound_buffers
                    .get(&this)
                    .map_or(0, |b| b.volume);
                write_u32(&mut *ctx.engine, out, v as u32)?;
            }
            ctx.finish(S_OK)
        }
        // 7: GetPan(this, plPan)
        7 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                let p = ctx
                    .state
                    .audio()
                    .dsound_buffers
                    .get(&this)
                    .map_or(0, |b| b.pan);
                write_u32(&mut *ctx.engine, out, p as u32)?;
            }
            ctx.finish(S_OK)
        }
        // 8: GetFrequency(this, pdwFrequency)
        8 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                let f = ctx
                    .state
                    .audio()
                    .dsound_buffers
                    .get(&this)
                    .map_or(DEFAULT_SAMPLE_RATE, |b| b.frequency);
                write_u32(&mut *ctx.engine, out, f)?;
            }
            ctx.finish(S_OK)
        }
        // 9: GetStatus(this, pdwStatus)
        9 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                let status = ctx
                    .state
                    .audio()
                    .dsound_buffers
                    .get(&this)
                    .map_or(0u32, |b| {
                        let mut s = 0u32;
                        if b.playing {
                            s |= 1; // DSBSTATUS_PLAYING
                        }
                        if b.looping {
                            s |= 4; // DSBSTATUS_LOOPING
                        }
                        s
                    });
                write_u32(&mut *ctx.engine, out, status)?;
            }
            ctx.finish(S_OK)
        }
        // 10: Initialize, 20: Restore
        10 | 20 => ctx.finish(S_OK),
        // 11: Lock(this, dwOffset, dwBytes, ppvAudioPtr1, pdwAudioBytes1, ppvAudioPtr2, pdwAudioBytes2, dwFlags)
        11 => {
            let offset = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "Lock")?;
            let req_bytes = crate::kernel32::low_u32(ctx.engine.read_r8()?, "Lock")?;
            let pp1 = ctx.engine.read_r9()?;
            let pb1 = arg(&mut *ctx.engine, 4)?;
            let pp2 = arg(&mut *ctx.engine, 5)?;
            let pb2 = arg(&mut *ctx.engine, 6)?;
            let flags = crate::kernel32::low_u32(arg(&mut *ctx.engine, 7)?, "Lock")?;
            let Some((base_va, total)) = ctx
                .state
                .audio()
                .dsound_buffers
                .get(&this)
                .map(|b| (b.guest_pcm_va, b.buffer_bytes))
            else {
                return ctx.finish(E_INVALIDARG);
            };
            let lock_len = if (flags & 2) != 0 || req_bytes > total {
                total
            } else {
                req_bytes
            };
            let start = if total > 0 { offset % total } else { 0 };
            let first = lock_len.min(total.saturating_sub(start));
            let second = lock_len.saturating_sub(first);
            if pp1 != 0 {
                write_u64(
                    &mut *ctx.engine,
                    pp1,
                    base_va.saturating_add(u64::from(start)),
                )?;
            }
            if pb1 != 0 {
                write_u32(&mut *ctx.engine, pb1, first)?;
            }
            if pp2 != 0 {
                write_u64(&mut *ctx.engine, pp2, if second > 0 { base_va } else { 0 })?;
            }
            if pb2 != 0 {
                write_u32(&mut *ctx.engine, pb2, second)?;
            }
            ctx.finish(S_OK)
        }
        // 12: Play(this, dwReserved1, dwPriority, dwFlags)
        12 => {
            let flags = crate::kernel32::low_u32(ctx.engine.read_r9()?, "Play")?;
            let preload = ctx.state.audio().dsound_buffers.get_mut(&this).map(|b| {
                b.playing = true;
                b.looping = (flags & 1) != 0; // DSBPLAY_LOOPING
                std::mem::take(&mut b.preload)
            });
            // Content unlocked while the buffer was stopped plays now, which is
            // the "fill the buffer, then Play it" shape every `dsound` guest
            // uses.
            if let Some(pcm) = preload.filter(|pcm| !pcm.is_empty())
                && let Some((format, gain)) = ctx
                    .state
                    .audio()
                    .dsound_buffers
                    .get(&this)
                    .and_then(dsound_play_format)
            {
                ctx.state
                    .audio()
                    .sink()
                    .submit_pcm(Stream::Dsound, &pcm, format, gain);
            }
            ctx.finish(S_OK)
        }
        // 13: SetCurrentPosition(this, dwNewPosition)
        13 => {
            let pos = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetCurrentPosition")?;
            if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this)
                && b.buffer_bytes > 0
            {
                b.play_cursor = pos % b.buffer_bytes;
            }
            ctx.finish(S_OK)
        }
        // 14: SetFormat(this, pcfxFormat)
        14 => {
            let wfx_ptr = ctx.engine.read_rdx()?;
            if wfx_ptr != 0 {
                let tag = crate::guest_memory::read_u16(&mut *ctx.engine, wfx_ptr)?;
                let ch = crate::guest_memory::read_u16(&mut *ctx.engine, wfx_ptr + 2)?;
                let rate = read_u32(&mut *ctx.engine, wfx_ptr + 4)?;
                let bits = crate::guest_memory::read_u16(&mut *ctx.engine, wfx_ptr + 14)?;
                if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                    b.format_tag = tag;
                    if ch != 0 {
                        b.channels = ch;
                    }
                    if rate != 0 {
                        b.frequency = rate;
                    }
                    if bits != 0 {
                        b.bits_per_sample = bits;
                    }
                }
            }
            ctx.finish(S_OK)
        }
        // 15: SetVolume
        15 => {
            let v = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetVolume")? as i32;
            if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                b.volume = v;
            }
            ctx.finish(S_OK)
        }
        // 16: SetPan
        16 => {
            let p = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetPan")? as i32;
            if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                b.pan = p;
            }
            ctx.finish(S_OK)
        }
        // 17: SetFrequency
        17 => {
            let f = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetFrequency")?;
            if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this)
                && f != 0
            {
                b.frequency = f;
            }
            ctx.finish(S_OK)
        }
        // 18: Stop
        18 => {
            if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                b.playing = false;
            }
            ctx.finish(S_OK)
        }
        // 19: Unlock(this, pvAudioPtr1, dwAudioBytes1, pvAudioPtr2, dwAudioBytes2)
        19 => {
            let ptr1 = ctx.engine.read_rdx()?;
            let bytes1 = crate::kernel32::low_u32(ctx.engine.read_r8()?, "Unlock")?;
            let ptr2 = ctx.engine.read_r9()?;
            let bytes2 = crate::kernel32::low_u32(arg(&mut *ctx.engine, 4)?, "Unlock")?;
            let Some(buffer) = ctx.state.audio().dsound_buffers.get(&this) else {
                return ctx.finish(S_OK);
            };
            let playing = buffer.playing;
            let total = buffer.buffer_bytes;
            let play_format = dsound_play_format(buffer);
            let mut pcm = Vec::new();
            for (region, length) in [(ptr1, bytes1), (ptr2, bytes2)] {
                if region == 0 || length == 0 {
                    continue;
                }
                let length = length.min(total).max(1);
                let mut chunk = vec![0u8; length as usize];
                read_bytes(&mut *ctx.engine, region, &mut chunk)?;
                pcm.extend_from_slice(&chunk);
            }
            if let Some(b) = ctx.state.audio().dsound_buffers.get_mut(&this) {
                b.total_bytes_written = b
                    .total_bytes_written
                    .saturating_add(u64::from(bytes1))
                    .saturating_add(u64::from(bytes2));
                if !b.playing {
                    // Nothing is playing yet: hold the content for `Play`
                    // rather than playing it early.
                    let room = PRELOAD_CAP.saturating_sub(b.preload.len());
                    let keep = room.min(pcm.len());
                    if let Some(pending) = pcm.get(..keep) {
                        b.preload.extend_from_slice(pending);
                    }
                }
            }
            if playing && let Some((format, gain)) = play_format {
                ctx.state
                    .audio()
                    .sink()
                    .submit_pcm(Stream::Dsound, &pcm, format, gain);
            }
            ctx.finish(S_OK)
        }
        // 21: SetFX / AcquireResources / GetObjectInPath
        _ => ctx.finish(S_OK),
    }
}

// ── WASAPI COM objects ────────────────────────────────────────────────────────

/// What `IAudioRenderClient::ReleaseBuffer` hands to the host sink: the guest
/// buffer the frames are in, how many bytes they occupy, and their format.
///
/// `None` when the render client has no buffer yet (an app that released
/// before `GetBuffer`), when the format is one the sink cannot decode, or when
/// the guest asked to release more frames than the client's buffer holds.
fn wasapi_release_region(
    audio: &AudioState,
    render_client: u64,
    frames: u32,
) -> Option<(u64, usize, PcmFormat)> {
    let client_va = *audio.render_client_to_audio_client.get(&render_client)?;
    let client = audio.wasapi_clients.get(&client_va)?;
    if client.render_buf_va == 0 || frames == 0 {
        return None;
    }
    let format = PcmFormat::from_wave(
        client.format_tag,
        client.channels,
        client.sample_rate,
        client.bits_per_sample,
    )?;
    let frame_bytes = usize::try_from(client.bytes_per_frame.max(1)).ok()?;
    let available = usize::try_from(client.buffer_frames)
        .ok()?
        .saturating_mul(frame_bytes)
        .max(frame_bytes);
    let length = usize::try_from(frames)
        .ok()?
        .saturating_mul(frame_bytes)
        .min(available);
    Some((client.render_buf_va, length, format))
}

fn handle_generic_iunknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
    extra_iid: Option<&[u8; 16]>,
) -> Result<Option<WinApiHandlerResult>> {
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                let matches = iid == IID_IUNKNOWN || extra_iid.is_some_and(|e| iid == *e);
                if matches {
                    ctx.state.audio().add_ref_generic(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        1 => {
            let rc = ctx.state.audio().add_ref_generic(this);
            Ok(Some(ctx.finish(u64::from(rc))?))
        }
        2 => {
            let rc = ctx.state.audio().release_generic(this);
            Ok(Some(ctx.finish(u64::from(rc))?))
        }
        _ => Ok(None),
    }
}

fn dispatch_audio_class_factory(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_generic_iunknown(ctx, this, slot, Some(&IID_ICLASSFACTORY))? {
        return Ok(r);
    }
    match slot {
        // 3: CreateInstance(this, pUnkOuter, riid, ppvObject)
        3 => {
            let riid_ptr = ctx.engine.read_r8()?;
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid != IID_IMMDEVICE_ENUMERATOR && iid != IID_IUNKNOWN {
                    return ctx.finish(E_NOINTERFACE);
                }
            }
            let enumerator = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::MMDeviceEnumerator,
                8,
            )?;
            if enumerator == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().com_refcounts.insert(enumerator, 1);
            write_u64(&mut *ctx.engine, ppv, enumerator)?;
            ctx.finish(S_OK)
        }
        // 4: LockServer
        4 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

fn dispatch_mmdev_enumerator(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_generic_iunknown(ctx, this, slot, Some(&IID_IMMDEVICE_ENUMERATOR))? {
        return Ok(r);
    }
    match slot {
        // 3: EnumAudioEndpoints(this, dataFlow, dwStateMask, ppDevices)
        3 => {
            let pp_devices = ctx.engine.read_r9()?;
            if pp_devices == 0 {
                return ctx.finish(E_POINTER);
            }
            let coll = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::MMDeviceCollection,
                5,
            )?;
            if coll == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().com_refcounts.insert(coll, 1);
            write_u64(&mut *ctx.engine, pp_devices, coll)?;
            ctx.finish(S_OK)
        }
        // 4: GetDefaultAudioEndpoint(this, dataFlow, role, ppEndpoint)
        4 => {
            let pp_ep = ctx.engine.read_r9()?;
            if pp_ep == 0 {
                return ctx.finish(E_POINTER);
            }
            let dev =
                alloc_host_com_object(&mut *ctx.engine, ctx.state, HostComIface::MMDevice, 7)?;
            if dev == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().com_refcounts.insert(dev, 1);
            write_u64(&mut *ctx.engine, pp_ep, dev)?;
            ctx.finish(S_OK)
        }
        // 5: GetDevice(this, pwstrId, ppDevice)
        5 => {
            let pp_dev = ctx.engine.read_r8()?;
            if pp_dev == 0 {
                return ctx.finish(E_POINTER);
            }
            let dev =
                alloc_host_com_object(&mut *ctx.engine, ctx.state, HostComIface::MMDevice, 7)?;
            if dev == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().com_refcounts.insert(dev, 1);
            write_u64(&mut *ctx.engine, pp_dev, dev)?;
            ctx.finish(S_OK)
        }
        // 6: RegisterEndpointNotificationCallback, 7: UnregisterEndpointNotificationCallback
        6 | 7 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

fn dispatch_mmdev_collection(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_generic_iunknown(ctx, this, slot, None)? {
        return Ok(r);
    }
    match slot {
        // 3: GetCount(this, pcDevices)
        3 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, out, 1)?;
            ctx.finish(S_OK)
        }
        // 4: Item(this, nDevice, ppDevice)
        4 => {
            let idx =
                crate::kernel32::low_u32(ctx.engine.read_rdx()?, "IMMDeviceCollection::Item")?;
            let pp_dev = ctx.engine.read_r8()?;
            if pp_dev == 0 {
                return ctx.finish(E_POINTER);
            }
            if idx != 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let dev =
                alloc_host_com_object(&mut *ctx.engine, ctx.state, HostComIface::MMDevice, 7)?;
            if dev == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().com_refcounts.insert(dev, 1);
            write_u64(&mut *ctx.engine, pp_dev, dev)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

fn dispatch_mmdev_device(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_generic_iunknown(ctx, this, slot, None)? {
        return Ok(r);
    }
    match slot {
        // 3: Activate(this, iid, dwClsCtx, pActivationParams, ppInterface)
        3 => {
            let iid_ptr = ctx.engine.read_rdx()?;
            let pp_iface = arg(&mut *ctx.engine, 4)?;
            if pp_iface == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, pp_iface, 0)?;
            if iid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, iid_ptr, &mut iid)?;
                if iid == session::IID_AUDIO_SESSION_MANAGER {
                    return session::hand_out(ctx, HostComIface::AudioSessionManager, pp_iface);
                }
                if iid == session::IID_AUDIO_ENDPOINT_VOLUME {
                    return session::hand_out(ctx, HostComIface::AudioEndpointVolume, pp_iface);
                }
                if iid != IID_IAUDIO_CLIENT && iid != IID_IUNKNOWN {
                    return ctx.finish(E_NOINTERFACE);
                }
            }
            let client =
                alloc_host_com_object(&mut *ctx.engine, ctx.state, HostComIface::AudioClient, 15)?;
            if client == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().wasapi_clients.insert(
                client,
                WasapiClient {
                    refcount: 1,
                    buffer_frames: DEFAULT_WASAPI_BUFFER_FRAMES,
                    bytes_per_frame: u32::from(DEFAULT_CHANNELS)
                        * u32::from(DEFAULT_BITS_PER_SAMPLE / 8),
                    // The endpoint's own format is the mix format: 32-bit
                    // IEEE float. `Initialize` overrides it when the guest
                    // asks for something else.
                    format_tag: WAVE_FORMAT_IEEE_FLOAT,
                    channels: DEFAULT_CHANNELS,
                    sample_rate: DEFAULT_SAMPLE_RATE,
                    bits_per_sample: DEFAULT_BITS_PER_SAMPLE,
                    started: false,
                    event_handle: 0,
                    pulse: None,
                    render_buf_va: 0,
                    frames_rendered: 0,
                    queued_frames: 0,
                    counted_at: Instant::now(),
                },
            );
            write_u64(&mut *ctx.engine, pp_iface, client)?;
            ctx.finish(S_OK)
        }
        // 4: OpenPropertyStore(this, stgmAccess, ppProperties)
        4 => {
            let pp_props = ctx.engine.read_r8()?;
            if pp_props == 0 {
                return ctx.finish(E_POINTER);
            }
            let store =
                alloc_host_com_object(&mut *ctx.engine, ctx.state, HostComIface::PropertyStore, 8)?;
            if store == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().com_refcounts.insert(store, 1);
            write_u64(&mut *ctx.engine, pp_props, store)?;
            ctx.finish(S_OK)
        }
        // 5: GetId(this, ppstrId)
        5 => {
            let pp_str = ctx.engine.read_rdx()?;
            if pp_str == 0 {
                return ctx.finish(E_POINTER);
            }
            let id_w: Vec<u16> = "{0.0.0.00000000}.{wie-default-audio}\0"
                .encode_utf16()
                .collect();
            let bytes = (id_w.len() * 2) as u64;
            let buf = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(&mut *ctx.engine, bytes);
            if buf == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let raw: Vec<u8> = id_w.iter().flat_map(|c| c.to_le_bytes()).collect();
            write_bytes(&mut *ctx.engine, buf, &raw)?;
            write_u64(&mut *ctx.engine, pp_str, buf)?;
            ctx.finish(S_OK)
        }
        // 6: GetState(this, pdwState)
        6 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, out, 1)?; // DEVICE_STATE_ACTIVE
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

const VT_LPWSTR: u16 = 31;
const VT_BLOB: u16 = 65;
/// The one endpoint's `PKEY_AudioEndpoint_GUID`, stable across runs.
const ENDPOINT_GUID: &str = "{57494500-0000-4000-8000-000000000001}";

/// The `IPropertyStore` keys the default endpoint answers.
enum DeviceProperty {
    FriendlyName,
    EndpointGuid,
    DeviceFormat,
}

/// Match a 20-byte `PROPERTYKEY` (`fmtid` GUID, then `pid`).
fn property_key(raw: &[u8; 20]) -> Option<DeviceProperty> {
    // GUIDs in their in-memory (little-endian Data1..Data3) layout.
    const DEVPKEY_DEVICE: [u8; 16] = [
        0x4e, 0x25, 0x5c, 0xa4, 0x1c, 0xdf, 0xfd, 0x4e, 0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50,
        0xe0,
    ];
    const AUDIO_ENDPOINT: [u8; 16] = [
        0x03, 0xd8, 0xa5, 0x1d, 0x92, 0xd4, 0xdd, 0x4e, 0x8c, 0x23, 0xe0, 0xc0, 0xff, 0xee, 0x7f,
        0x0e,
    ];
    const AUDIO_ENGINE_DEVICE_FORMAT: [u8; 16] = [
        0x4d, 0x06, 0x9f, 0xf1, 0x2c, 0x08, 0x27, 0x4e, 0xbc, 0x73, 0x68, 0x82, 0xa1, 0xbb, 0x8e,
        0x4c,
    ];
    let (fmtid, pid) = raw.split_at(16);
    let pid = u32::from_le_bytes(pid.try_into().ok()?);
    match (fmtid, pid) {
        // PKEY_Device_FriendlyName / PKEY_Device_DeviceDesc
        (f, 14 | 2) if f == DEVPKEY_DEVICE => Some(DeviceProperty::FriendlyName),
        (f, 4) if f == AUDIO_ENDPOINT => Some(DeviceProperty::EndpointGuid),
        (f, 0) if f == AUDIO_ENGINE_DEVICE_FORMAT => Some(DeviceProperty::DeviceFormat),
        _ => None,
    }
}

fn utf16z_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// The shared mix format: `WAVEFORMATEXTENSIBLE` (40 bytes), 48 kHz, 2 ch,
/// 32-bit IEEE float.
fn mix_format_bytes() -> [u8; 40] {
    let block_align: u16 = DEFAULT_CHANNELS * (DEFAULT_BITS_PER_SAMPLE / 8);
    let avg_bps: u32 = DEFAULT_SAMPLE_RATE * u32::from(block_align);
    let mut raw = [0u8; 40];
    raw[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE
    raw[2..4].copy_from_slice(&DEFAULT_CHANNELS.to_le_bytes());
    raw[4..8].copy_from_slice(&DEFAULT_SAMPLE_RATE.to_le_bytes());
    raw[8..12].copy_from_slice(&avg_bps.to_le_bytes());
    raw[12..14].copy_from_slice(&block_align.to_le_bytes());
    raw[14..16].copy_from_slice(&DEFAULT_BITS_PER_SAMPLE.to_le_bytes());
    raw[16..18].copy_from_slice(&22u16.to_le_bytes()); // cbSize
    raw[18..20].copy_from_slice(&DEFAULT_BITS_PER_SAMPLE.to_le_bytes()); // wValidBitsPerSample
    raw[20..24].copy_from_slice(&3u32.to_le_bytes()); // SPEAKER_FRONT_LEFT | RIGHT
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00aa00389b71}
    raw[24..40].copy_from_slice(&[
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
        0x71,
    ]);
    raw
}

fn dispatch_property_store(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_generic_iunknown(ctx, this, slot, None)? {
        return Ok(r);
    }
    match slot {
        // 3: GetCount
        3 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                write_u32(&mut *ctx.engine, out, 1)?;
            }
            ctx.finish(S_OK)
        }
        // 4: GetAt
        4 => ctx.finish(S_OK),
        // 5: GetValue(this, key, pv). The PROPVARIANT's type depends on the
        // key: SDL2 reads PKEY_AudioEngine_DeviceFormat as a VT_BLOB and
        // copies `blob.cbSize` bytes from `blob.pBlobData`, so answering a
        // string there sends it through a null pointer.
        5 => {
            let key = ctx.engine.read_rdx()?;
            let pv = ctx.engine.read_r8()?;
            if pv == 0 || key == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut key_raw = [0u8; 20];
            read_bytes(&mut *ctx.engine, key, &mut key_raw)?;
            // PROPVARIANT is 24 bytes; unknown keys answer VT_EMPTY.
            write_bytes(&mut *ctx.engine, pv, &[0u8; 24])?;
            let (vt, payload): (u16, Vec<u8>) = match property_key(&key_raw) {
                Some(DeviceProperty::FriendlyName) => {
                    (VT_LPWSTR, utf16z_bytes("WIE Default Audio Output"))
                }
                Some(DeviceProperty::EndpointGuid) => (VT_LPWSTR, utf16z_bytes(ENDPOINT_GUID)),
                Some(DeviceProperty::DeviceFormat) => (VT_BLOB, mix_format_bytes().to_vec()),
                None => return ctx.finish(S_OK),
            };
            let buf = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(&mut *ctx.engine, payload.len() as u64);
            if buf == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_bytes(&mut *ctx.engine, buf, &payload)?;
            write_u16(&mut *ctx.engine, pv, vt)?;
            if vt == VT_BLOB {
                // blob: cbSize@8 (u32), pBlobData@16
                write_u32(&mut *ctx.engine, pv + 8, payload.len() as u32)?;
                write_u64(&mut *ctx.engine, pv + 16, buf)?;
            } else {
                // pwszVal@8
                write_u64(&mut *ctx.engine, pv + 8, buf)?;
            }
            ctx.finish(S_OK)
        }
        // 6: SetValue
        6 => ctx.finish(STG_E_ACCESSDENIED),
        // 7: Commit
        7 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

fn dispatch_audio_client(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN || iid == IID_IAUDIO_CLIENT {
                    if let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&this) {
                        c.refcount = c.refcount.saturating_add(1);
                    }
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(E_NOINTERFACE)
        }
        1 => {
            let rc = ctx
                .state
                .audio()
                .wasapi_clients
                .get_mut(&this)
                .map_or(1, |c| {
                    c.refcount = c.refcount.saturating_add(1);
                    c.refcount
                });
            ctx.finish(u64::from(rc))
        }
        2 => {
            let rc = if let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&this) {
                c.refcount = c.refcount.saturating_sub(1);
                c.refcount
            } else {
                0
            };
            if rc == 0 {
                ctx.state.audio().wasapi_clients.remove(&this);
            }
            ctx.finish(u64::from(rc))
        }
        // 3: Initialize(this, ShareMode, StreamFlags, hnsBufferDuration, hnsPeriodicity, pFormat, AudioSessionGuid)
        3 => {
            let fmt_ptr = arg(&mut *ctx.engine, 5)?;
            if fmt_ptr != 0 {
                let block_align = crate::guest_memory::read_u16(&mut *ctx.engine, fmt_ptr + 12)?;
                let tag = crate::guest_memory::read_u16(&mut *ctx.engine, fmt_ptr)?;
                let channels = crate::guest_memory::read_u16(&mut *ctx.engine, fmt_ptr + 2)?;
                let rate = read_u32(&mut *ctx.engine, fmt_ptr + 4)?;
                let bits = crate::guest_memory::read_u16(&mut *ctx.engine, fmt_ptr + 14)?;
                if let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&this) {
                    if block_align != 0 {
                        c.bytes_per_frame = u32::from(block_align);
                    }
                    // WAVE_FORMAT_EXTENSIBLE names its real format in the
                    // sub-format GUID; the sink only needs to know float from
                    // integer, and 32-bit extensible is the mix format's float.
                    c.format_tag = if tag == WAVE_FORMAT_EXTENSIBLE && bits == 32 {
                        WAVE_FORMAT_IEEE_FLOAT
                    } else {
                        tag
                    };
                    if channels != 0 {
                        c.channels = channels;
                    }
                    if rate != 0 {
                        c.sample_rate = rate;
                    }
                    if bits != 0 {
                        c.bits_per_sample = bits;
                    }
                }
            }
            ctx.finish(S_OK)
        }
        // 4: GetBufferSize(this, pNumBufferFrames)
        4 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let frames = ctx
                .state
                .audio()
                .wasapi_clients
                .get(&this)
                .map_or(DEFAULT_WASAPI_BUFFER_FRAMES, |c| c.buffer_frames);
            write_u32(&mut *ctx.engine, out, frames)?;
            ctx.finish(S_OK)
        }
        // 5: GetStreamLatency(this, phnsLatency)
        5 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 100_000)?; // 10 ms in 100ns units
            }
            ctx.finish(S_OK)
        }
        // 6: GetCurrentPadding(this, pNumPaddingFrames)
        6 => {
            let out = ctx.engine.read_rdx()?;
            let padding = ctx
                .state
                .audio()
                .wasapi_clients
                .get_mut(&this)
                .map_or(0, |c| c.padding(Instant::now()));
            if out != 0 {
                write_u32(&mut *ctx.engine, out, padding)?;
            }
            ctx.finish(S_OK)
        }
        // 7: IsFormatSupported(this, ShareMode, pFormat, ppClosestMatch)
        7 => {
            let closest = ctx.engine.read_r9()?;
            if closest != 0 {
                write_u64(&mut *ctx.engine, closest, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 8: GetMixFormat(this, ppDeviceFormat)
        8 => {
            let pp_fmt = ctx.engine.read_rdx()?;
            if pp_fmt == 0 {
                return ctx.finish(E_POINTER);
            }
            let buf = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(&mut *ctx.engine, 40);
            if buf == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let raw = mix_format_bytes();
            write_bytes(&mut *ctx.engine, buf, &raw)?;
            write_u64(&mut *ctx.engine, pp_fmt, buf)?;
            ctx.finish(S_OK)
        }
        // 9: GetDevicePeriod(this, phnsDefaultDevicePeriod, phnsMinimumDevicePeriod)
        9 => {
            let def = ctx.engine.read_rdx()?;
            let min = ctx.engine.read_r8()?;
            if def != 0 {
                write_u64(&mut *ctx.engine, def, 100_000)?; // 10 ms
            }
            if min != 0 {
                write_u64(&mut *ctx.engine, min, 30_000)?; // 3 ms
            }
            ctx.finish(S_OK)
        }
        // 10: Start
        10 => {
            let now = Instant::now();
            let handle = ctx.state.audio().wasapi_clients.get_mut(&this).map(|c| {
                let _ = c.padding(now);
                c.started = true;
                c.event_handle
            });
            if let Some(KernelObject::Event(event)) =
                handle.and_then(|handle| ctx.state.kernel.sync.object(handle))
            {
                let token = match pulse(event, now) {
                    Ok(token) => token,
                    Err(error) => {
                        tracing::warn!(%error, "IAudioClient::Start: no thread for the event");
                        return ctx.finish(E_OUTOFMEMORY);
                    }
                };
                if let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&this) {
                    c.pulse = Some(token);
                }
            }
            // The guest has said "play": open the host device now rather than
            // on the first released buffer, so the first buffer is not late.
            ctx.state.audio().sink().start();
            ctx.finish(S_OK)
        }
        // 11: Stop
        11 => {
            if let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&this) {
                let _ = c.padding(Instant::now());
                c.started = false;
                c.pulse = None;
            }
            ctx.finish(S_OK)
        }
        // 12: Reset
        12 => {
            if let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&this) {
                c.started = false;
                c.pulse = None;
                c.frames_rendered = 0;
                c.queued_frames = 0;
            }
            ctx.finish(S_OK)
        }
        // 13: SetEventHandle(this, eventHandle)
        13 => {
            let ev = ctx.engine.read_rdx()?;
            if let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&this) {
                c.event_handle = ev;
            }
            ctx.finish(S_OK)
        }
        // 14: GetService(this, riid, ppv)
        14 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == session::IID_AUDIO_CLOCK {
                    let done = session::hand_out(ctx, HostComIface::AudioClock, ppv)?;
                    let clock = read_u64(&mut *ctx.engine, ppv)?;
                    ctx.state.audio().clock_to_audio_client.insert(clock, this);
                    return Ok(done);
                }
                if iid == session::IID_SIMPLE_AUDIO_VOLUME {
                    return session::hand_out(ctx, HostComIface::SimpleAudioVolume, ppv);
                }
                if iid == session::IID_AUDIO_SESSION_CONTROL {
                    return session::hand_out(ctx, HostComIface::AudioSessionControl, ppv);
                }
                if iid != IID_IAUDIO_RENDER_CLIENT && iid != IID_IUNKNOWN {
                    return ctx.finish(E_NOINTERFACE);
                }
            }
            let rc_obj = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::AudioRenderClient,
                5,
            )?;
            if rc_obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.audio().com_refcounts.insert(rc_obj, 1);
            ctx.state
                .audio()
                .render_client_to_audio_client
                .insert(rc_obj, this);
            write_u64(&mut *ctx.engine, ppv, rc_obj)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

fn dispatch_audio_render_client(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_generic_iunknown(ctx, this, slot, Some(&IID_IAUDIO_RENDER_CLIENT))? {
        return Ok(r);
    }
    match slot {
        // 3: GetBuffer(this, NumFramesRequested, ppData)
        3 => {
            let num_frames =
                crate::kernel32::low_u32(ctx.engine.read_rdx()?, "IAudioRenderClient::GetBuffer")?;
            let pp_data = ctx.engine.read_r8()?;
            if pp_data == 0 {
                return ctx.finish(E_POINTER);
            }
            let client_va = ctx
                .state
                .audio()
                .render_client_to_audio_client
                .get(&this)
                .copied();
            let (existing_va, needed_bytes) = if let Some(cv) = client_va
                && let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&cv)
            {
                if num_frames > c.buffer_frames.saturating_sub(c.padding(Instant::now())) {
                    write_u64(&mut *ctx.engine, pp_data, 0)?;
                    return ctx.finish(AUDCLNT_E_BUFFER_TOO_LARGE);
                }
                let total = c.buffer_frames.saturating_mul(c.bytes_per_frame.max(4));
                (c.render_buf_va, total as usize)
            } else {
                (0, (num_frames as usize).saturating_mul(8).max(64))
            };
            let buf_va = if existing_va != 0 {
                existing_va
            } else {
                let va = ctx
                    .state
                    .heap_state
                    .heap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .alloc_coherent(&mut *ctx.engine, needed_bytes as u64);
                if va == 0 {
                    return ctx.finish(E_OUTOFMEMORY);
                }
                if let Some(cv) = client_va
                    && let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&cv)
                {
                    c.render_buf_va = va;
                }
                va
            };
            write_u64(&mut *ctx.engine, pp_data, buf_va)?;
            ctx.finish(S_OK)
        }
        // 4: ReleaseBuffer(this, NumFramesWritten, dwFlags)
        4 => {
            let written = crate::kernel32::low_u32(
                ctx.engine.read_rdx()?,
                "IAudioRenderClient::ReleaseBuffer",
            )?;
            if let Some((buffer_va, length, format)) =
                wasapi_release_region(ctx.state.audio(), this, written)
            {
                let mut pcm = vec![0u8; length];
                read_bytes(&mut *ctx.engine, buffer_va, &mut pcm)?;
                let audio = ctx.state.audio();
                let volume = if audio.session_muted {
                    0.0
                } else {
                    audio.session_volume
                };
                audio
                    .sink()
                    .submit_pcm(Stream::Wasapi, &pcm, format, (volume, volume));
            }
            if let Some(cv) = ctx
                .state
                .audio()
                .render_client_to_audio_client
                .get(&this)
                .copied()
                && let Some(c) = ctx.state.audio().wasapi_clients.get_mut(&cv)
            {
                c.frames_rendered = c.frames_rendered.saturating_add(u64::from(written));
                c.queued_frames = c.padding(Instant::now()).saturating_add(written);
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(S_FALSE),
    }
}
