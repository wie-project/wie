//! Host audio output: the one sink every WIE audio DLL hands its PCM to, and
//! the CoreAudio device that plays it on macOS.
//!
//! # Why one sink
//!
//! `winmm`, `dsound`, `mmdevapi`/WASAPI and `xaudio2` used to each keep their
//! own copy of the audio they were given — a `waveOut` byte sink, a play cursor
//! that advanced on polls, a mixer whose block was dropped, a frame counter. A
//! guest therefore saw a device that accepts audio and never makes a sound.
//! This module is the device: every API converts its own stream to the host bus
//! ([`OUTPUT_SAMPLE_RATE`], stereo, `f32`) and pushes it into one of four
//! [`Stream`] queues; the device pulls the sum of those queues on its own
//! real-time clock.
//!
//! # What is real
//!
//! * Format conversion is real: unsigned 8-bit, signed 16/32-bit and 32-bit
//!   float all decode to `f32`, mono is upmixed to both channels, and a stream
//!   at another rate is linearly resampled to the bus rate with a per-stream
//!   phase, so consecutive pushes form one continuous resampled stream.
//! * Mixing is real: [`Inner::pull`] sums every stream's next frames, which is
//!   what lets `dsound` effects and an `xaudio2` soundtrack play at once.
//! * Playback is real on macOS: [`coreaudio`] runs an `AudioQueue` output unit
//!   whose callback pulls from this mixer, so guest audio reaches the speakers.
//!
//! # What it is not
//!
//! * No DSP, no clipping: a sum above `1.0` is handed to the device as-is.
//! * Linear interpolation only. Resampling by a large ratio is decimation and
//!   aliases; the ratio is clamped so one input frame can never generate an
//!   unbounded number of output frames.
//! * Headless is a first-class mode, not a failure: [`AudioSink::null`] and the
//!   default under `cfg!(test)` keep every frame in memory so a test — or a
//!   container with no output device — never touches CoreAudio and never hangs.
//!   `WIE_AUDIO=null` selects the same mode for a real session; without it, a
//!   host device that fails to open falls back to it silently.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

#[cfg(target_os = "macos")]
mod coreaudio;
mod microphone;

pub use microphone::Microphone;

/// No host audio API to reach on this target: [`coreaudio::open`] always
/// answers `None`, so the sink keeps the frames in memory exactly like
/// [`AudioSink::null`] does.
#[cfg(not(target_os = "macos"))]
mod coreaudio {
    use std::sync::{Arc, Mutex};

    use super::Inner;

    /// Never constructed: the stub's [`open`] always answers `None`.
    #[derive(Debug)]
    pub(super) struct Device;

    /// No host audio API on this target.
    pub(super) fn open(_inner: Arc<Mutex<Inner>>) -> Option<Device> {
        None
    }

    /// Never constructed either.
    #[derive(Debug)]
    pub(super) struct Input;

    /// No host audio API on this target.
    pub(super) fn open_input(
        _format: super::PcmFormat,
        _captured: Arc<Mutex<super::microphone::Captured>>,
    ) -> Option<Input> {
        None
    }
}

/// Sample rate of the host bus. Every stream is resampled to it before mixing.
pub const OUTPUT_SAMPLE_RATE: u32 = 48_000;
/// Channels of the host bus: interleaved left, right.
pub const OUTPUT_CHANNELS: usize = 2;

/// Frames one stream may queue before its oldest frames are dropped — two
/// seconds, past which a guest is not playing audio as much as describing it.
const MAX_QUEUED_FRAMES: usize = OUTPUT_SAMPLE_RATE as usize * 2;
/// Samples the verification capture keeps: one second of stereo.
const CAPTURE_SAMPLES: usize = OUTPUT_SAMPLE_RATE as usize * OUTPUT_CHANNELS;
/// Largest resampling ratio, in input frames per output frame. Clamping keeps
/// one pushed frame from generating an unbounded number of output frames.
const MAX_STEP: f64 = 1024.0;
/// Smallest resampling ratio. The reciprocal of [`MAX_STEP`], for the same
/// reason.
const MIN_STEP: f64 = 1.0 / 1024.0;
/// `WAVE_FORMAT_IEEE_FLOAT` — the format tag that means "these bits are a
/// float", whatever the bit count says.
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WIE_AUDIO` values that select the in-memory sink.
const NULL_SETTINGS: [&str; 4] = ["null", "none", "0", "off"];
/// `DSBPAN_LEFT` / `DSBVOLUME_MIN` magnitudes, the `dsound` scale: volume in
/// hundredths of a decibel (0 = full scale, -10000 = silence) and pan in
/// hundredths of a percent (0 = centre, ±10000 = hard left/right).
const DSOUND_VOLUME_MIN: i32 = -10_000;
/// Hard-pan magnitude (`DSBPAN_RIGHT`).
const DSOUND_PAN_RANGE: i32 = 10_000;

/// Which guest API a queued stream came from.
///
/// One queue per API rather than one per voice or buffer: a `dsound` effect and
/// an `xaudio2` soundtrack are two streams mixed together, while two `xaudio2`
/// voices are already mixed by `xaudio2`'s own engine before they arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// `winmm.dll` `waveOutWrite`.
    Winmm,
    /// `dsound.dll` `IDirectSoundBuffer8::Unlock` / `Play`.
    Dsound,
    /// `mmdevapi.dll` `IAudioRenderClient::ReleaseBuffer`.
    Wasapi,
    /// `xaudio2_*.dll` `IXAudio2`'s mixed quantum.
    Xaudio2,
}

/// Number of [`Stream`] variants, i.e. the mixer's queue count.
const STREAM_COUNT: usize = 4;

impl Stream {
    /// Index of this stream's queue.
    const fn index(self) -> usize {
        match self {
            Self::Winmm => 0,
            Self::Dsound => 1,
            Self::Wasapi => 2,
            Self::Xaudio2 => 3,
        }
    }
}

/// How one sample of a guest stream is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleKind {
    /// Unsigned 8-bit, offset by 128.
    U8,
    /// Signed 16-bit little-endian.
    I16,
    /// Signed 32-bit little-endian.
    I32,
    /// IEEE 754 binary32 little-endian.
    F32,
}

impl SampleKind {
    /// Bytes one sample occupies.
    #[must_use]
    pub const fn sample_bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::I16 => 2,
            Self::I32 | Self::F32 => 4,
        }
    }

    /// Decode one little-endian sample to `f32` in `[-1, 1]`.
    ///
    /// A short slice decodes to silence rather than panicking: the caller
    /// walked a guest buffer whose length came from the guest.
    fn decode(self, bytes: &[u8]) -> f32 {
        match self {
            Self::U8 => (f32::from(bytes.first().copied().unwrap_or(0x80)) - 128.0) / 128.0,
            Self::I16 => {
                let lo = bytes.first().copied().unwrap_or(0);
                let hi = bytes.get(1).copied().unwrap_or(0);
                f32::from(i16::from_le_bytes([lo, hi])) / 32_768.0
            }
            Self::I32 => {
                let mut raw = [0u8; 4];
                for (slot, byte) in raw.iter_mut().zip(bytes.iter().take(4)) {
                    *slot = *byte;
                }
                i32::from_le_bytes(raw) as f32 / 2_147_483_648.0
            }
            Self::F32 => {
                let mut raw = [0u8; 4];
                for (slot, byte) in raw.iter_mut().zip(bytes.iter().take(4)) {
                    *slot = *byte;
                }
                f32::from_le_bytes(raw)
            }
        }
    }
}

/// A guest stream's format: enough to decode it and resample it to the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Interleaved channel count.
    pub channels: u16,
    /// How one sample is encoded.
    pub kind: SampleKind,
}

impl PcmFormat {
    /// A format from its three parts.
    #[must_use]
    pub const fn new(sample_rate: u32, channels: u16, kind: SampleKind) -> Self {
        Self {
            sample_rate,
            channels,
            kind,
        }
    }

    /// A `WAVEFORMATEX`-shaped format, or `None` when WIE cannot decode that
    /// combination (a 24-bit sample, or a 64-bit float).
    #[must_use]
    pub fn from_wave(
        format_tag: u16,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
    ) -> Option<Self> {
        let is_float = format_tag == WAVE_FORMAT_IEEE_FLOAT;
        let kind = match (is_float, bits_per_sample) {
            (true, 32) => SampleKind::F32,
            (false, 8) => SampleKind::U8,
            (false, 16) => SampleKind::I16,
            (false, 32) => SampleKind::I32,
            _ => return None,
        };
        if channels == 0 || sample_rate == 0 {
            return None;
        }
        Some(Self::new(sample_rate, channels, kind))
    }
}

/// The resampling phase of one stream, carried between pushes so a stream
/// resampled in pieces stays continuous.
#[derive(Debug, Clone, Default)]
struct Resampler {
    /// Position of the next output frame, in input frames, in `[0, 1)`
    /// measured from `previous` toward the frame being pushed.
    phase: f64,
    /// The previous input frame, the left side of an interpolated pair.
    previous: [f32; 2],
    /// Whether `previous` holds a frame yet.
    seeded: bool,
}

impl Resampler {
    /// Push one stereo input frame, appending the output frames it produces.
    ///
    /// A stream already at [`OUTPUT_SAMPLE_RATE`] takes the exact 1:1 path, so
    /// the common case neither interpolates nor loses a frame. Any other rate
    /// interpolates from the previous frame; the first frame of a resampled
    /// stream only seeds the interpolator, which costs one frame of latency on
    /// such a stream and nothing on a 48 kHz one.
    fn push(&mut self, frame: [f32; 2], step: f64, out: &mut Vec<f32>) {
        if (step - 1.0).abs() < f64::EPSILON {
            self.seeded = true;
            self.previous = frame;
            self.phase = 0.0;
            out.extend_from_slice(&frame);
            return;
        }
        if !self.seeded {
            // Nothing to interpolate from yet.
            self.seeded = true;
            self.previous = frame;
            self.phase = 0.0;
            return;
        }
        let step = step.clamp(MIN_STEP, MAX_STEP);
        let mut phase = self.phase;
        while phase < 1.0 {
            let t = phase as f32;
            out.push(self.previous[0] + (frame[0] - self.previous[0]) * t);
            out.push(self.previous[1] + (frame[1] - self.previous[1]) * t);
            phase += step;
        }
        self.phase = phase - 1.0;
        self.previous = frame;
    }
}

/// One stream's queue of bus-rate stereo frames.
#[derive(Debug, Default)]
struct StreamQueue {
    /// Interleaved stereo `f32` at [`OUTPUT_SAMPLE_RATE`], oldest first.
    pending: VecDeque<f32>,
    /// The resampling state of this stream's incoming format.
    resampler: Resampler,
    /// Frames this stream has ever handed to the sink.
    frames_received: u64,
    /// Frames this stream's queue dropped because the guest outran the device.
    frames_dropped: u64,
    /// The device skips it.
    paused: bool,
}

impl StreamQueue {
    /// Append already-converted bus frames, dropping the oldest on overflow.
    fn enqueue(&mut self, frames: &[f32]) {
        let limit = MAX_QUEUED_FRAMES * OUTPUT_CHANNELS;
        // A push larger than the whole queue keeps only its newest frames.
        let frames = frames
            .get(frames.len().saturating_sub(limit)..)
            .unwrap_or(&[]);
        self.frames_received = self
            .frames_received
            .saturating_add((frames.len() / OUTPUT_CHANNELS) as u64);
        self.pending.extend(frames.iter().copied());
        while self.pending.len() > limit {
            if self.pending.pop_front().is_none() {
                break;
            }
            if self.pending.pop_front().is_none() {
                break;
            }
            self.frames_dropped = self.frames_dropped.saturating_add(1);
        }
    }
}

/// The shared mixer: four stream queues, the device's own counters, and the
/// verification capture.
#[derive(Debug, Default)]
struct Inner {
    /// One queue per [`Stream`], indexed by [`Stream::index`].
    streams: [StreamQueue; STREAM_COUNT],
    /// Frames the device has pulled.
    frames_played: u64,
    /// Frames the device pulled while every queue was empty.
    frames_silent: u64,
    /// The most recent [`CAPTURE_SAMPLES`] mixed samples, for tests.
    capture: Vec<f32>,
}

impl Inner {
    /// One stream's queue.
    fn stream(&mut self, stream: Stream) -> &mut StreamQueue {
        &mut self.streams[stream.index()]
    }

    /// Record mixed samples for the verification capture (bounded).
    fn capture(&mut self, samples: &[f32]) {
        let room = CAPTURE_SAMPLES.saturating_sub(self.capture.len());
        if room == 0 {
            return;
        }
        let take = room.min(samples.len());
        if let Some(slice) = samples.get(..take) {
            self.capture.extend_from_slice(slice);
        }
    }

    /// Sum every stream into `out` and advance the device's counters.
    ///
    /// This is the device's clock: the CoreAudio callback calls it once per
    /// buffer, and so do the tests. A stream with fewer frames than `out`
    /// holds contributes what it has — the mixer never invents silence *per
    /// stream*, it only leaves the tail caller-provided zeros in place.
    fn pull(&mut self, out: &mut [f32]) {
        let frames = out.len() / OUTPUT_CHANNELS;
        for slot in out.iter_mut() {
            *slot = 0.0;
        }
        let mut silent = true;
        for stream in self.streams.iter_mut().filter(|stream| !stream.paused) {
            if !stream.pending.is_empty() {
                silent = false;
            }
            for slot in out.iter_mut() {
                let Some(sample) = stream.pending.pop_front() else {
                    break;
                };
                *slot += sample;
            }
        }
        if silent {
            self.frames_silent = self.frames_silent.saturating_add(frames as u64);
        }
        self.frames_played = self.frames_played.saturating_add(frames as u64);
        self.capture(out);
    }

    /// Frames queued across every stream.
    fn frames_pending(&self) -> usize {
        self.streams.iter().map(|s| s.pending.len()).sum::<usize>() / OUTPUT_CHANNELS
    }

    /// Frames every stream dropped because the guest outran the device.
    fn frames_dropped(&self) -> u64 {
        self.streams.iter().map(|s| s.frames_dropped).sum()
    }
}

/// Which backend a sink was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Try the host device; keep the frames in memory if none opens.
    Host,
    /// Never touch a host device.
    Null,
}

/// The sink's backend, opened on first use.
#[derive(Debug)]
enum Backend {
    /// Nothing opened yet — a sink that is never given audio never opens a
    /// device, so an app that only queries device capabilities stays silent.
    Pending,
    /// The in-memory sink: [`AudioSink::null`], `WIE_AUDIO=null`, a test, a
    /// non-Apple host, or a host device that failed to open.
    Null,
    /// A real output device. Held for its `Drop` — disposing the queue — and
    /// never read, because there is nothing to ask a running device.
    #[expect(
        dead_code,
        reason = "the opened device is kept alive for its Drop, not queried"
    )]
    Active(coreaudio::Device),
}

/// A snapshot of the sink's work, for tests and diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioStats {
    /// Frames the device has pulled.
    pub frames_played: u64,
    /// Frames the device pulled while every queue was empty.
    pub frames_silent: u64,
    /// Frames queued but not played yet.
    pub frames_pending: usize,
    /// Frames dropped because a guest stream outran the device.
    pub frames_dropped: u64,
}

/// The shared host audio sink.
///
/// Cheap to hold and safe to share: the device's callback and the guest
/// handlers reach the same mixer through an `Arc<Mutex<..>>`, and opening the
/// device is deferred until the first frame is submitted.
#[derive(Debug)]
pub struct AudioSink {
    /// The mixer, shared with the device callback.
    inner: Arc<Mutex<Inner>>,
    /// The backend, opened on first use.
    backend: Mutex<Backend>,
    /// What the sink was asked for.
    mode: Mode,
}

impl Default for AudioSink {
    /// The sink an audio DLL gets: the host device, or the in-memory sink when
    /// running under `cfg!(test)` or when `WIE_AUDIO` asks for it.
    fn default() -> Self {
        Self::from_setting(std::env::var("WIE_AUDIO").ok().as_deref(), cfg!(test))
    }
}

impl AudioSink {
    /// The in-memory sink: every frame is converted and mixed, nothing is
    /// opened, and nothing can block. This is what tests and headless
    /// environments run.
    #[must_use]
    pub fn null() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            backend: Mutex::new(Backend::Null),
            mode: Mode::Null,
        }
    }

    /// A sink selected by a `WIE_AUDIO`-shaped setting.
    ///
    /// `null`/`none`/`0`/`off` (case-insensitive) mean the in-memory sink;
    /// anything else means the host device. With no setting, a test build also
    /// takes the in-memory sink, so `cargo nextest` never opens a device.
    #[must_use]
    fn from_setting(setting: Option<&str>, under_test: bool) -> Self {
        match mode_from_setting(setting, under_test) {
            Mode::Null => Self::null(),
            Mode::Host => Self {
                inner: Arc::new(Mutex::new(Inner::default())),
                backend: Mutex::new(Backend::Pending),
                mode: Mode::Host,
            },
        }
    }

    /// The mixer lock. A poisoned lock still holds usable audio queues, so it
    /// is recovered rather than propagated: this path runs on the device's
    /// real-time thread, where panicking is not an option.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether this sink is the in-memory one.
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.mode == Mode::Null
    }

    /// Open the host device if the sink has one and has not opened it yet.
    ///
    /// Called by every submit and by the APIs that have an explicit "start"
    /// (`IAudioClient::Start`). Idempotent, and a host device that fails to
    /// open leaves the sink in-memory for the rest of the session.
    pub fn start(&self) {
        let mut backend = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*backend, Backend::Pending) {
            return;
        }
        if self.mode == Mode::Null {
            *backend = Backend::Null;
            return;
        }
        match coreaudio::open(Arc::clone(&self.inner)) {
            Some(device) => *backend = Backend::Active(device),
            None => {
                tracing::warn!(
                    "no host audio output device: WIE audio stays in memory (set WIE_AUDIO=null to silence this)"
                );
                *backend = Backend::Null;
            }
        }
    }

    /// Submit one guest stream's bytes.
    ///
    /// `gain` scales the left and right channels, which is where `dsound`'s
    /// volume and pan land. A format the sink cannot decode
    /// ([`PcmFormat::from_wave`] answers `None` for it) is dropped by the
    /// caller, not here.
    pub fn submit_pcm(&self, stream: Stream, bytes: &[u8], format: PcmFormat, gain: (f32, f32)) {
        if bytes.is_empty() {
            return;
        }
        let mut inner = self.lock();
        let queue = inner.stream(stream);
        let converted = convert(bytes, format, gain, &mut queue.resampler);
        queue.enqueue(&converted);
        inner.capture(&converted);
        drop(inner);
        self.start();
    }

    /// Submit frames already on the host bus (48 kHz stereo `f32`), which is
    /// what `xaudio2`'s engine mixes.
    pub fn submit_stereo(&self, stream: Stream, frames: &[f32]) {
        if frames.is_empty() {
            return;
        }
        let mut inner = self.lock();
        let queue = inner.stream(stream);
        queue.enqueue(frames);
        inner.capture(frames);
        drop(inner);
        self.start();
    }

    /// Hold `stream` where it is, or let it go on.
    pub fn set_paused(&self, stream: Stream, paused: bool) {
        self.lock().stream(stream).paused = paused;
    }

    /// Drop what `stream` has not played, and end a pause.
    pub fn clear(&self, stream: Stream) {
        let mut inner = self.lock();
        let queue = inner.stream(stream);
        queue.pending.clear();
        queue.resampler = Resampler::default();
        queue.paused = false;
    }

    /// The mixer's counters.
    #[must_use]
    pub fn stats(&self) -> AudioStats {
        let inner = self.lock();
        AudioStats {
            frames_played: inner.frames_played,
            frames_silent: inner.frames_silent,
            frames_pending: inner.frames_pending(),
            frames_dropped: inner.frames_dropped(),
        }
    }

    /// Take the mixed samples captured since the last call.
    ///
    /// A verification surface: it lets a test assert that a `winmm` buffer, a
    /// `dsound` unlock, a WASAPI release or an `xaudio2` quantum reached the
    /// device, without a device.
    #[must_use]
    pub fn drain_capture(&self) -> Vec<f32> {
        let mut inner = self.lock();
        std::mem::take(&mut inner.capture)
    }

    /// Play `out` from the mixer — the device callback's operation through
    /// [`Inner::pull`], and how a test plays what was submitted.
    #[cfg(test)]
    fn pull(&self, out: &mut [f32]) {
        self.lock().pull(out);
    }
}

/// Which backend a `WIE_AUDIO`-shaped setting asks for.
fn mode_from_setting(setting: Option<&str>, under_test: bool) -> Mode {
    match setting {
        Some(value) => {
            let value = value.trim().to_ascii_lowercase();
            if NULL_SETTINGS.contains(&value.as_str()) {
                Mode::Null
            } else {
                Mode::Host
            }
        }
        None if under_test => Mode::Null,
        None => Mode::Host,
    }
}

/// Convert `bytes` of `format` into interleaved stereo `f32` frames at
/// [`OUTPUT_SAMPLE_RATE`], applying `gain` to the left and right channels.
///
/// Channels past the second are dropped (front left/right are the bus), a mono
/// stream feeds both channels, and the resampler's phase carries over from the
/// previous call so a stream pushed in pieces stays continuous.
fn convert(
    bytes: &[u8],
    format: PcmFormat,
    gain: (f32, f32),
    resampler: &mut Resampler,
) -> Vec<f32> {
    let channels = usize::from(format.channels);
    let sample_bytes = format.kind.sample_bytes();
    let frame_bytes = channels.saturating_mul(sample_bytes);
    if channels == 0 || frame_bytes == 0 {
        return Vec::new();
    }
    let rate = format.sample_rate.max(1);
    let step = f64::from(rate) / f64::from(OUTPUT_SAMPLE_RATE);
    let mut out = Vec::with_capacity(bytes.len() / frame_bytes * OUTPUT_CHANNELS + 2);
    for frame in bytes.chunks_exact(frame_bytes) {
        let left = frame
            .get(..sample_bytes)
            .map_or(0.0, |sample| format.kind.decode(sample));
        let right = if channels > 1 {
            frame
                .get(sample_bytes..sample_bytes.saturating_mul(2))
                .map_or(left, |sample| format.kind.decode(sample))
        } else {
            left
        };
        resampler.push([left * gain.0, right * gain.1], step, &mut out);
    }
    out
}

/// `dsound`'s volume scale to a linear gain.
///
/// `SetVolume` takes hundredths of a decibel: `0` is full scale and
/// [`DSOUND_VOLUME_MIN`] is silence. A value past the documented floor would
/// be quieter than silent, so it is clamped there.
#[must_use]
pub fn dsound_volume_gain(volume: i32) -> f32 {
    if volume >= 0 {
        return 1.0;
    }
    let centibels = volume.clamp(DSOUND_VOLUME_MIN, 0);
    10f32.powf(centibels as f32 / 2000.0)
}

/// `dsound`'s pan to a `(left, right)` gain pair.
///
/// `SetPan` takes hundredths of a percent: `0` is centred, `-10000` is left and
/// `+10000` is right. The law is DirectSound's own linear fade — the channel
/// being panned away from attenuates toward silence while the other keeps unity
/// gain — so a hard pan leaves one channel silent, a centre pan leaves both
/// untouched, and no pan setting ever boosts a channel past unity (which would
/// clip a full-scale sample).
#[must_use]
pub fn dsound_pan_gains(pan: i32) -> (f32, f32) {
    let position =
        f64::from(pan.clamp(-DSOUND_PAN_RANGE, DSOUND_PAN_RANGE)) / f64::from(DSOUND_PAN_RANGE);
    if position >= 0.0 {
        ((1.0 - position) as f32, 1.0)
    } else {
        (1.0, (1.0 + position) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 48 kHz mono/stereo stream of `i16` samples.
    fn i16_bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn u8_pcm_is_converted_to_unit_float() {
        let mut resampler = Resampler::default();
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 1, SampleKind::U8);
        let out = convert(&[0, 128, 255], format, (1.0, 1.0), &mut resampler);
        assert_eq!(out.len(), 6, "mono upmixes to two channels: {out:?}");
        assert!((out[0] + 1.0).abs() < 1e-6, "{out:?}");
        assert!((out[1] + 1.0).abs() < 1e-6, "mono reaches both: {out:?}");
        assert!(out[2].abs() < 1e-6, "{out:?}");
        assert!((out[4] - 127.0 / 128.0).abs() < 1e-3, "{out:?}");
    }

    #[test]
    fn i16_stereo_keeps_its_channels() {
        let mut resampler = Resampler::default();
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 2, SampleKind::I16);
        let out = convert(
            &i16_bytes(&[16_384, -16_384, 32_767, 0]),
            format,
            (1.0, 1.0),
            &mut resampler,
        );
        assert_eq!(out.len(), 4, "two IR frames are four samples: {out:?}");
        assert!((out[0] - 0.5).abs() < 1e-4, "{out:?}");
        assert!((out[1] + 0.5).abs() < 1e-4, "{out:?}");
        assert!((out[2] - 0.999_97).abs() < 1e-3, "{out:?}");
        assert!(out[3].abs() < 1e-6, "{out:?}");
    }

    #[test]
    fn f32_passes_through_unchanged() {
        let mut resampler = Resampler::default();
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 2, SampleKind::F32);
        let bytes: Vec<u8> = [0.25f32, -0.75]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let out = convert(&bytes, format, (1.0, 1.0), &mut resampler);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!((out[0] - 0.25).abs() < 1e-6, "{out:?}");
        assert!((out[1] + 0.75).abs() < 1e-6, "{out:?}");
    }

    #[test]
    fn a_24_khz_source_is_resampled_to_the_bus_rate() {
        let mut resampler = Resampler::default();
        let format = PcmFormat::new(24_000, 1, SampleKind::I16);
        let samples: Vec<i16> = (0..48).map(|_| 16_384).collect();
        let out = convert(&i16_bytes(&samples), format, (1.0, 1.0), &mut resampler);
        // 48 frames in at half the bus rate is ~96 frames out; the interpolator
        // yields one pair fewer than the ratio implies because it has no left
        // neighbour for the first frame.
        assert!(
            (93..=96).contains(&(out.len() / OUTPUT_CHANNELS)),
            "{} frames out",
            out.len() / OUTPUT_CHANNELS
        );
        assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-3), "{out:?}");
    }

    #[test]
    fn a_stream_resampled_in_pieces_stays_continuous() {
        let format = PcmFormat::new(24_000, 1, SampleKind::I16);
        let mut resampler = Resampler::default();
        let first = convert(&i16_bytes(&[16_384; 8]), format, (1.0, 1.0), &mut resampler);
        let second = convert(&i16_bytes(&[16_384; 8]), format, (1.0, 1.0), &mut resampler);
        let mut whole = Resampler::default();
        let joined = convert(&i16_bytes(&[16_384; 16]), format, (1.0, 1.0), &mut whole);
        assert!(
            (first.len() + second.len()).abs_diff(joined.len()) <= 2,
            "{} + {} vs {}",
            first.len(),
            second.len(),
            joined.len()
        );
    }

    #[test]
    fn gain_scales_each_channel() {
        let mut resampler = Resampler::default();
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 2, SampleKind::I16);
        let out = convert(
            &i16_bytes(&[16_384, 16_384]),
            format,
            (0.5, 0.25),
            &mut resampler,
        );
        assert!((out[0] - 0.25).abs() < 1e-4, "{out:?}");
        assert!((out[1] - 0.125).abs() < 1e-4, "{out:?}");
    }

    #[test]
    fn dsound_volume_maps_decibels_to_linear_gain() {
        assert!((dsound_volume_gain(0) - 1.0).abs() < 1e-6);
        assert!(dsound_volume_gain(DSOUND_VOLUME_MIN).abs() < 1e-3);
        assert!(
            dsound_volume_gain(-20_000).abs() < 1e-3,
            "clamped to the floor"
        );
        // -600 centibels is -6 dB, i.e. half amplitude.
        assert!((dsound_volume_gain(-600) - 0.5).abs() < 1e-2);
    }

    #[test]
    fn dsound_pan_fades_the_far_channel_and_leaves_the_near_one_whole() {
        assert_eq!(dsound_pan_gains(0), (1.0, 1.0));
        let (left, right) = dsound_pan_gains(-DSOUND_PAN_RANGE);
        assert_eq!((left, right), (1.0, 0.0), "hard left");
        let (left, right) = dsound_pan_gains(DSOUND_PAN_RANGE);
        assert_eq!((left, right), (0.0, 1.0), "hard right");
        let (left, right) = dsound_pan_gains(5_000);
        assert!((left - 0.5).abs() < 1e-6 && right == 1.0, "{left} {right}");
        let (left, right) = dsound_pan_gains(-5_000);
        assert!(left == 1.0 && (right - 0.5).abs() < 1e-6, "{left} {right}");
    }

    #[test]
    fn two_streams_are_summed_by_the_mixer() {
        let sink = AudioSink::null();
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 2, SampleKind::F32);
        let left: Vec<u8> = [0.25f32, 0.0]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        sink.submit_pcm(Stream::Winmm, &left, format, (1.0, 1.0));
        sink.submit_pcm(Stream::Dsound, &left, format, (1.0, 1.0));
        let mut out = [0.0f32; 2];
        sink.pull(&mut out);
        assert!((out[0] - 0.5).abs() < 1e-6, "{out:?}");
        assert!(out[1].abs() < 1e-6, "{out:?}");
        let stats = sink.stats();
        assert_eq!(stats.frames_played, 1);
        assert_eq!(stats.frames_silent, 0);
        assert_eq!(stats.frames_pending, 0);
    }

    #[test]
    fn an_empty_mixer_pulls_silence_and_counts_it() {
        let sink = AudioSink::null();
        let mut out = [1.0f32; 4];
        sink.pull(&mut out);
        assert_eq!(out, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(sink.stats().frames_silent, 2);
    }

    #[test]
    fn a_queue_that_overflows_drops_its_oldest_frames() {
        let sink = AudioSink::null();
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 1, SampleKind::F32);
        let bytes: Vec<u8> = (0..MAX_QUEUED_FRAMES + 10)
            .flat_map(|_| 0.5f32.to_le_bytes())
            .collect();
        sink.submit_pcm(Stream::Wasapi, &bytes, format, (1.0, 1.0));
        assert_eq!(sink.stats().frames_pending, MAX_QUEUED_FRAMES);
    }

    #[test]
    fn the_null_sink_captures_what_it_was_given() {
        let sink = AudioSink::null();
        assert!(sink.is_null());
        assert!(sink.drain_capture().is_empty());
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 1, SampleKind::I16);
        sink.submit_pcm(Stream::Xaudio2, &i16_bytes(&[16_384]), format, (1.0, 1.0));
        let captured = sink.drain_capture();
        assert_eq!(captured.len(), 2, "one stereo frame: {captured:?}");
        assert!((captured[0] - 0.5).abs() < 1e-4, "{captured:?}");
        assert!(sink.drain_capture().is_empty(), "draining clears it");
    }

    #[test]
    fn the_setting_selects_the_backend() {
        assert_eq!(mode_from_setting(Some("null"), false), Mode::Null);
        assert_eq!(mode_from_setting(Some(" OFF "), false), Mode::Null);
        assert_eq!(mode_from_setting(Some("coreaudio"), false), Mode::Host);
        assert_eq!(mode_from_setting(None, true), Mode::Null);
        assert_eq!(mode_from_setting(None, false), Mode::Host);
        assert!(AudioSink::from_setting(Some("null"), false).is_null());
    }

    /// The real CoreAudio path, against whatever output device the host has.
    ///
    /// Ignored by default: `cargo nextest` must never open (or play on) an
    /// output device, and a headless runner has none to open. Run it by hand
    /// with `cargo nextest run -p wie-winapi --run-ignored ignored-only -E
    /// 'test(the_host_sink)'` to prove the queue's callback is pulling from the
    /// mixer on a machine that has speakers.
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "opens the host audio output device"]
    fn the_host_sink_pulls_from_a_real_device() {
        let sink = AudioSink::from_setting(Some("host"), false);
        assert!(!sink.is_null(), "an explicit host setting opens a device");
        sink.start();
        let format = PcmFormat::new(OUTPUT_SAMPLE_RATE, 1, SampleKind::I16);
        // 50 ms of a quiet tone: audible enough to prove the path, quiet enough
        // to run on a desktop without being a nuisance.
        let tone: Vec<u8> = (0..OUTPUT_SAMPLE_RATE / 20)
            .flat_map(|_| 328_i16.to_le_bytes())
            .collect();
        sink.submit_pcm(Stream::Wasapi, &tone, format, (1.0, 1.0));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let stats = sink.stats();
        assert!(
            stats.frames_played > 0,
            "the device's callback must pull from the mixer: {stats:?}"
        );
    }

    #[test]
    fn a_format_wie_cannot_decode_is_rejected() {
        assert!(PcmFormat::from_wave(1, 2, 44_100, 16).is_some());
        assert!(PcmFormat::from_wave(3, 2, 48_000, 32).is_some());
        assert!(PcmFormat::from_wave(1, 2, 48_000, 24).is_none(), "24-bit");
        assert!(PcmFormat::from_wave(3, 2, 48_000, 64).is_none(), "f64");
        assert!(
            PcmFormat::from_wave(1, 0, 48_000, 16).is_none(),
            "no channels"
        );
    }
}
