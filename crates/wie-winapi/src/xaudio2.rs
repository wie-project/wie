//! Handles `XAUDIO2_0.dll` … `XAUDIO2_9.dll`, `X3DAUDIO1_0.dll` …
//! `X3DAUDIO1_7.dll`, and `XAPOFX1_1.dll` … `XAPOFX1_5.dll` — the DirectX audio
//! engine, its 3D positional maths, and its effect library (Tier 1).
//!
//! Host strategy: pure Rust (zero `unsafe`, zero C dependencies, no host audio
//! device).
//!
//! ## What is real, and what is honest
//!
//! * `IXAudio2` and its three voice interfaces are real guest COM objects whose
//!   vtable slots are host handlers. Voice creation, `Start`/`Stop`, buffer
//!   submission, `GetState`, volume / per-channel volume / output matrix /
//!   frequency ratio all keep state that reads back through the matching
//!   getters.
//! * The mixer is real: [`XAudio2State::mix_block`] resamples every queued
//!   buffer from the voice's own sample rate and `FrequencyRatio` (linear
//!   interpolation), applies the voice volume, its per-channel volumes and its
//!   output matrix into an interleaved 48 kHz stereo block, advances
//!   `SamplesPlayed` in source frames, and retires buffers as they run out.
//!   The quantum the engine mixes goes to the host sink (`crate::audio_out`),
//!   so an `xaudio2` soundtrack reaches the speakers. The engine still advances
//!   on the guest's own polls — `CommitChanges`, `GetPerformanceData` and
//!   `GetState` each mix and play one quantum — exactly the shape
//!   `crate::audio`'s `IDirectSoundBuffer8::GetCurrentPosition` uses to keep a
//!   streaming guest moving forward.
//! * `X3DAudioCalculate` computes a real 3D result from the guest's
//!   `X3DAUDIO_LISTENER` / `X3DAUDIO_EMITTER`: distance attenuation through the
//!   emitter's volume curve (the DS3D default curve when it supplies none),
//!   inner-radius and cone shaping, an equal-power speaker panning matrix for
//!   the destination channel mask, the delay implied by the speed of sound, and
//!   the Doppler pitch ratio.
//! * `X3DAudioInitialize` writes a handle whose payload is WIE's own — the
//!   version marker, the speaker mask and the speed of sound — so
//!   `X3DAudioCalculate` can validate it and reject a buffer WIE never wrote
//!   instead of guessing defaults for it.
//!
//! ## What WIE does not do
//!
//! * No DSP. `IXAudio2Voice::SetFilterParameters` and the effect-chain setters
//!   record what they were given and hand it back through the getters; no
//!   filtering, no XAPO processing. A filter that silently did something other
//!   than what XAudio2's four filter types promise would be worse than one that
//!   is plainly absent.
//! * No send graph. `SetOutputVoices` and the `XAUDIO2_VOICE_SENDS` a voice is
//!   created with are recorded (submix voices exist, report their details, and
//!   release), but every source voice is mixed straight to the engine's stereo
//!   bus and only mastering-voice volumes scale the result.
//! * `CreateAudioReverb`, `CreateAudioVolumeMeter` and `CreateFX` hand back a
//!   guest `IUnknown` that counts references and answers `E_NOINTERFACE` to
//!   everything else — the `IXAPO` / `IXAPOParameters` processing surface is not
//!   implemented, so a guest that queries for it is told so.

use std::collections::VecDeque;

use anyhow::Result;
use foldhash::HashMap;

use crate::fake_va::HostComIface;
use crate::guest_memory::{
    checked_address, read_bytes, read_u32, read_u64, write_bytes, write_u32, write_u64,
};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
/// `XAUDIO2_E_INVALID_CALL` — the voice or engine cannot do what was asked.
const XAUDIO2_E_INVALID_CALL: u64 = 0x8896_0001;

/// `IID_IXAudio2` = `{8BCF1F58-9FE7-4583-8AC6-E2ADC465C8BB}` (the same IID
/// across XAudio2 2.7, 2.8 and 2.9).
const IID_IXAUDIO2: [u8; 16] = [
    0x58, 0x1F, 0xCF, 0x8B, 0xE7, 0x9F, 0x83, 0x45, 0x8A, 0xC6, 0xE2, 0xAD, 0xC4, 0x65, 0xC8, 0xBB,
];

// ── engine shape ──────────────────────────────────────────────────────────────

/// The virtual endpoint everything mixes into: 48 kHz, two channels, `f32`
/// samples — the same endpoint `crate::audio`'s WASAPI `GetMixFormat` reports.
const ENGINE_SAMPLE_RATE: u32 = 48_000;
/// Output channels of that endpoint.
const ENGINE_CHANNELS: usize = 2;
/// Frames mixed per engine poll: 10 ms at [`ENGINE_SAMPLE_RATE`], XAudio2's own
/// quantum length.
const ENGINE_QUANTUM_FRAMES: usize = 480;
/// Channel count when the guest asks for "the device's" (`InputChannels == 0`).
const DEFAULT_CHANNELS: u32 = 2;
/// `SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT`.
const DEFAULT_CHANNEL_MASK: u32 = 0x3;
/// Input channels a source voice may have. XAudio2 caps a source voice at 8; the
/// mixer keeps the same cap so one decoded frame fits a fixed-size array.
const MAX_SOURCE_CHANNELS: usize = 8;
/// Channels a mastering or submix voice may be created with.
const MAX_BUS_CHANNELS: u32 = 8;
/// Nominal host cycles one mixed output frame costs, reported through
/// `XAUDIO2_PERFORMANCE_DATA`. WIE cannot time its own mixing without making
/// that struct's contents non-deterministic, so the reported cost is the
/// documented estimate rather than a measurement.
const NOMINAL_MIX_CYCLES_PER_FRAME: u64 = 40;
/// Nominal cycles of engine overhead per mixed quantum, reported the same way.
const NOMINAL_ENGINE_CYCLES_PER_QUANTUM: u64 = 2_000;

// ── XAudio2 ABI ───────────────────────────────────────────────────────────────

/// `IXAudio2`: `IUnknown` plus the thirteen engine methods.
const ENGINE_SLOTS: usize = 16;
/// `IXAudio2Voice`: the shared voice base table, slots 0..=18. It does not
/// derive from `IUnknown`, so slot 0 is `GetVoiceDetails`, not `QueryInterface`,
/// and a voice has no `AddRef`/`Release` at all.
const VOICE_BASE_SLOTS: u8 = 19;
/// Last slot of the shared `IXAudio2Voice` base table.
const VOICE_BASE_LAST_SLOT: u8 = VOICE_BASE_SLOTS - 1;
/// `IXAudio2SourceVoice`: the base table plus `Start` … `SetSourceSampleRate`.
const SOURCE_VOICE_SLOTS: usize = 29;
/// `IXAudio2SubmixVoice`: the base table and nothing beyond it.
const SUBMIT_VOICE_SLOTS: usize = 19;
/// `IXAudio2MasteringVoice`: the base table plus `GetChannelMask`.
const MASTERING_VOICE_SLOTS: usize = 20;
/// An APO from `CreateAudioReverb` / `CreateAudioVolumeMeter` / `CreateFX`:
/// `IUnknown` only, since `IXAPO` is not implemented (see the module docs).
const APO_SLOTS: usize = 3;

/// `XAUDIO2_MAX_QUEUED_BUFFERS` — the queue depth `SubmitSourceBuffer` enforces.
const XAUDIO2_MAX_QUEUED_BUFFERS: usize = 64;
/// `XAUDIO2_LOOP_INFINITE` in `XAUDIO2_BUFFER::LoopCount`.
const XAUDIO2_LOOP_INFINITE: u32 = 255;
/// `XAUDIO2_MIN_FREQ_RATIO`.
const XAUDIO2_MIN_FREQ_RATIO: f32 = 1.0 / 1024.0;
/// `XAUDIO2_MAX_FREQ_RATIO`.
const XAUDIO2_MAX_FREQ_RATIO: f32 = 1024.0;
/// `XAUDIO2_DEFAULT_FREQ_RATIO` — what `CreateSourceVoice`'s
/// `MaxFrequencyRatio` means when the guest passes nothing usable.
const XAUDIO2_DEFAULT_FREQ_RATIO: f32 = 2.0;
/// `XAUDIO2_MAX_FILTER_FREQUENCY` — the flat setting a fresh voice reports.
const XAUDIO2_MAX_FILTER_FREQUENCY: f32 = 20_000.0;
/// `XAudio2_LowPassFilter`.
const XAUDIO2_FILTER_TYPE_LOWPASS: u32 = 0;
/// `XAUDIO2_MAX_SEND` — sends a voice may name.
const MAX_VOICE_SENDS: usize = 8;
/// Largest PCM payload WIE will materialise from one `SubmitSourceBuffer`: 16
/// MiB is over eight minutes of 48 kHz stereo `f32`, and stops a bogus
/// `AudioBytes` from becoming a host allocation.
const MAX_PCM_BYTES: u64 = 16 * 1024 * 1024;
/// `XAUDIO2_VOICE_NOSAMPLESPLAYED` — `GetState` may skip the sample count.
const XAUDIO2_VOICE_NOSAMPLESPLAYED: u32 = 0x0100;

/// `WAVE_FORMAT_PCM`.
const WAVE_FORMAT_PCM: u16 = 1;
/// `WAVE_FORMAT_IEEE_FLOAT`.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE` — the real tag lives in the `SubFormat` GUID.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// `XAUDIO2_DEVICE_ROLE::DefaultMultimediaDevice`.
const DEVICE_ROLE_DEFAULT_MULTIMEDIA: u32 = 2;

// ── X3DAudio ABI ──────────────────────────────────────────────────────────────

/// `X3DAUDIO_HANDLE_BYTES` — the opaque handle `X3DAudioInitialize` fills in.
const X3DAUDIO_HANDLE_BYTES: usize = 20;
/// WIE's handle magic: what makes a buffer WIE wrote recognisable again in
/// `X3DAudioCalculate`.
const X3D_HANDLE_MAGIC: [u8; 4] = *b"X3DA";
/// The same magic reversed, closing the handle.
const X3D_HANDLE_TAIL: [u8; 4] = *b"AD3X";
/// The X3DAudio version WIE's maths corresponds to (`x3daudio1_7`), stored in
/// the handle so a future version bump can reject a stale one.
const X3DAUDIO_HANDLE_VERSION: u32 = 7;
/// `DS3D_DEFAULTSPEEDOFSOUND` — 343.5 m/s, what a caller that passes no usable
/// speed of sound gets.
const DS3D_DEFAULT_SPEED_OF_SOUND: f32 = 343.5;
/// `X3DAUDIO_CALCULATE_MATRIX`.
const X3DAUDIO_CALCULATE_MATRIX: u32 = 0x0000_0001;
/// `X3DAUDIO_CALCULATE_DELAY`.
const X3DAUDIO_CALCULATE_DELAY: u32 = 0x0000_0002;
/// `X3DAUDIO_CALCULATE_LPF`.
const X3DAUDIO_CALCULATE_LPF: u32 = 0x0000_0004;
/// `X3DAUDIO_CALCULATE_REVERB`.
const X3DAUDIO_CALCULATE_REVERB: u32 = 0x0000_0008;
/// `X3DAUDIO_CALCULATE_DOPPLER`.
const X3DAUDIO_CALCULATE_DOPPLER: u32 = 0x0000_0010;
/// `X3DAUDIO_CALCULATE_EMITTER_ANGLE`.
const X3DAUDIO_CALCULATE_EMITTER_ANGLE: u32 = 0x0000_0020;
/// `X3DAUDIO_CALCULATE_ZEROCENTER`.
const X3DAUDIO_CALCULATE_ZEROCENTER: u32 = 0x0001_0000;
/// `X3DAUDIO_CALCULATE_REDIRECT_TO_LFE`.
const X3DAUDIO_CALCULATE_REDIRECT_TO_LFE: u32 = 0x0002_0000;
/// `X3DAUDIO_DFLT_LPFFREQ` — the LPF frequency that filters nothing.
const X3DAUDIO_DFLT_LPFFREQ: f32 = 20_000.0;
/// `DS3D_MINDOPPLERFACTOR`.
const DS3D_MINDOPPLERFACTOR: f32 = 0.05;
/// `DS3D_MAXDOPPLERFACTOR`.
const DS3D_MAXDOPPLERFACTOR: f32 = 2.0;
/// Channels `X3DAudioCalculate` will fill a matrix for, per side. Far above any
/// real setup and low enough that a bogus `SrcChannelCount`/`DstChannelCount`
/// pair cannot become a host allocation.
const MAX_X3D_CHANNELS: u32 = 32;
/// Points WIE reads from one guest `X3DAUDIO_DISTANCE_CURVE`.
const MAX_CURVE_POINTS: u32 = 32;
/// The DS3D default distance/volume curve, used when an emitter supplies none.
/// These are the points `X3DAudio` documents as its fallback, interpolated
/// linearly.
const DS3D_DEFAULT_VOLUME_CURVE: [(f32, f32); 10] = [
    (0.0, 1.0),
    (2.0, 0.4079),
    (3.0, 0.2660),
    (4.0, 0.1884),
    (6.0, 0.1147),
    (8.0, 0.0785),
    (12.0, 0.0432),
    (16.0, 0.0287),
    (28.0, 0.0100),
    (40.0, 0.0),
];

/// `SPEAKER_*` mask bits in Windows' own channel order, with each speaker's
/// azimuth in degrees (0 = front, positive = clockwise, i.e. to the right).
///
/// The order is what maps a destination channel index onto a speaker: the `n`th
/// set bit of the mask is destination channel `n`, which is how
/// `WAVEFORMATEXTENSIBLE::dwChannelMask` and XAudio2 channel order work.
const SPEAKER_LAYOUT: [(u32, f32); 18] = [
    (0x0000_0001, -30.0),  // SPEAKER_FRONT_LEFT
    (0x0000_0002, 30.0),   // SPEAKER_FRONT_RIGHT
    (0x0000_0004, 0.0),    // SPEAKER_FRONT_CENTER
    (0x0000_0008, 0.0),    // SPEAKER_LOW_FREQUENCY
    (0x0000_0010, -135.0), // SPEAKER_BACK_LEFT
    (0x0000_0020, 135.0),  // SPEAKER_BACK_RIGHT
    (0x0000_0040, -15.0),  // SPEAKER_FRONT_LEFT_OF_CENTER
    (0x0000_0080, 15.0),   // SPEAKER_FRONT_RIGHT_OF_CENTER
    (0x0000_0100, 180.0),  // SPEAKER_BACK_CENTER
    (0x0000_0200, -90.0),  // SPEAKER_SIDE_LEFT
    (0x0000_0400, 90.0),   // SPEAKER_SIDE_RIGHT
    (0x0000_0800, 0.0),    // SPEAKER_TOP_CENTER
    (0x0000_1000, -30.0),  // SPEAKER_TOP_FRONT_LEFT
    (0x0000_2000, 0.0),    // SPEAKER_TOP_FRONT_CENTER
    (0x0000_4000, 30.0),   // SPEAKER_TOP_FRONT_RIGHT
    (0x0000_8000, -135.0), // SPEAKER_TOP_BACK_LEFT
    (0x0001_0000, 180.0),  // SPEAKER_TOP_BACK_CENTER
    (0x0002_0000, 135.0),  // SPEAKER_TOP_BACK_RIGHT
];

/// `SPEAKER_LOW_FREQUENCY`.
const SPEAKER_LOW_FREQUENCY: u32 = 0x0000_0008;
/// `SPEAKER_FRONT_CENTER`.
const SPEAKER_FRONT_CENTER: u32 = 0x0000_0004;

// ── state ─────────────────────────────────────────────────────────────────────

/// Which interface a live voice object answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceKind {
    /// `IXAudio2MasteringVoice` — the endpoint sink.
    Mastering,
    /// `IXAudio2SubmixVoice` — an intermediate bus.
    Submix,
    /// `IXAudio2SourceVoice` — a submitted PCM stream.
    Source,
}

/// A voice's DSP filter settings (`XAUDIO2_FILTER_PARAMETERS`). Recorded and
/// reported back; not applied — see the module docs.
#[derive(Debug, Clone, Copy)]
struct FilterParameters {
    /// Cutoff frequency in Hz.
    frequency: f32,
    /// `OneOverQ` (1/Q).
    one_over_q: f32,
    /// `XAUDIO2_FILTER_TYPE`.
    kind: u32,
}

impl Default for FilterParameters {
    fn default() -> Self {
        Self {
            frequency: XAUDIO2_MAX_FILTER_FREQUENCY,
            one_over_q: 1.0,
            kind: XAUDIO2_FILTER_TYPE_LOWPASS,
        }
    }
}

/// The parts of a guest `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` the mixer reads.
#[derive(Debug, Clone, Copy, Default)]
struct WaveFormat {
    /// `wFormatTag`, with `WAVE_FORMAT_EXTENSIBLE` resolved to the real tag.
    tag: u16,
    /// `nChannels`.
    channels: u16,
    /// `nSamplesPerSec`.
    sample_rate: u32,
    /// `nBlockAlign` — bytes per frame.
    block_align: u16,
    /// `wBitsPerSample`.
    bits: u16,
}

impl WaveFormat {
    /// Bytes one sample occupies.
    fn sample_bytes(&self) -> usize {
        usize::from(self.bits).div_ceil(8).max(1)
    }
}

/// One queued `XAUDIO2_BUFFER`, decoded to `f32` when it was submitted.
#[derive(Debug, Clone)]
struct SourceBuffer {
    /// Interleaved samples, `frames * channels` of them.
    pcm: Vec<f32>,
    /// Play region length in frames (`PlayLength`, or the whole buffer when the
    /// guest asked for none).
    frames: u64,
    /// Interleaved channel count of `pcm`.
    channels: u32,
    /// The guest's `pContext`, echoed back by `GetState`.
    context: u64,
    /// First frame of the play region.
    play_begin: u64,
    /// First frame of the loop region.
    loop_begin: u64,
    /// Length of the loop region in frames; 0 means "no loop".
    loop_length: u64,
    /// `LoopCount` — `XAUDIO2_LOOP_INFINITE` repeats forever.
    loop_count: u32,
    /// Repeats already taken.
    loops_done: u32,
    /// Playback position in frames, fractional because the voice resamples.
    position: f64,
}

impl SourceBuffer {
    /// The frame the play region ends at.
    fn end_frame(&self) -> f64 {
        self.play_begin.saturating_add(self.frames) as f64
    }

    /// Whether the play region has been consumed.
    fn finished(&self) -> bool {
        self.position >= self.end_frame()
    }

    /// One channel's sample at `frame`, or 0.0 past the end.
    fn at(&self, frame: u64, channel: usize, channels: usize) -> f32 {
        let index = frame
            .saturating_mul(channels as u64)
            .saturating_add(channel as u64);
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        self.pcm.get(index).copied().unwrap_or(0.0)
    }

    /// One channel's sample at a fractional position, linearly interpolated
    /// between neighbouring frames.
    ///
    /// At the loop seam the second tap is the frame after the loop region rather
    /// than the loop's first frame, so a wrapped buffer carries at most one
    /// sample of discontinuity into the next pass. XAudio2's own resampler keeps
    /// a filter history across the wrap; WIE does not, and says so.
    fn sample(&self, channel: usize, position: f64) -> f32 {
        let channels = usize::try_from(self.channels).unwrap_or(1).max(1);
        let position = position.max(0.0);
        let index = position as u64;
        let fraction = (position - index as f64) as f32;
        let first = self.at(index, channel, channels);
        let second = self.at(index.saturating_add(1), channel, channels);
        first + (second - first) * fraction
    }

    /// Advance by `step` source frames, wrapping the loop region when it is
    /// reached and `LoopCount` allows another pass.
    fn advance(&mut self, step: f64) {
        self.position += step;
        let loop_end = self.loop_begin.saturating_add(self.loop_length);
        if self.loop_length == 0 || self.position < loop_end as f64 {
            return;
        }
        let repeating =
            self.loop_count == XAUDIO2_LOOP_INFINITE || self.loops_done < self.loop_count;
        if !repeating {
            return;
        }
        if self.loop_count != XAUDIO2_LOOP_INFINITE {
            self.loops_done = self.loops_done.saturating_add(1);
        }
        self.position = self.loop_begin as f64;
    }
}

/// One live `IXAudio2Voice` of any kind.
///
/// No reference count: `IXAudio2Voice` does not derive from `IUnknown`, so the
/// object is created once, outlives nothing, and dies at `DestroyVoice` or with
/// the engine that made it.
#[derive(Debug, Clone)]
struct VoiceRecord {
    /// The `IXAudio2` this voice belongs to.
    engine: u64,
    /// Which interface the object answers.
    kind: VoiceKind,
    /// `XAUDIO2_VOICE_FLAGS` the voice was created with.
    creation_flags: u32,
    /// Input channels (`WAVEFORMATEX::nChannels` for a source voice).
    input_channels: u32,
    /// Input sample rate in Hz.
    input_sample_rate: u32,
    /// `MaxFrequencyRatio` — the ceiling `SetFrequencyRatio` clamps to.
    max_frequency_ratio: f32,
    /// Current `FrequencyRatio`.
    frequency_ratio: f32,
    /// Voice volume (`SetVolume`), linear.
    volume: f32,
    /// Per-input-channel volumes (`SetChannelVolumes`), linear.
    channel_volumes: Vec<f32>,
    /// Destination-major output matrix (`SetOutputMatrix`): `dst * src + src`.
    /// Empty means the default routing ([`routing_gain`]).
    output_matrix: Vec<f32>,
    /// Filter parameters as last set.
    filter: FilterParameters,
    /// Per-effect enabled flags (`EnableEffect` / `DisableEffect`).
    effects: Vec<bool>,
    /// Destination voices named at creation (`XAUDIO2_VOICE_SENDS`).
    sends: Vec<u64>,
    /// The guest's `IXAudio2VoiceCallback`.
    callback: u64,
    /// The mastering voice's speaker mask (`GetChannelMask`).
    channel_mask: u32,
    /// Whether the voice is playing.
    playing: bool,
    /// Frames of source material played since the voice was created.
    samples_played: u64,
    /// Buffers queued but not yet played out, oldest first.
    buffers: VecDeque<SourceBuffer>,
    /// The source format a source voice decodes submitted buffers with.
    source_format: WaveFormat,
}

impl VoiceRecord {
    /// A voice of `kind` created by `engine`, holding `channels` input channels
    /// at `sample_rate` Hz.
    fn new(
        engine: u64,
        kind: VoiceKind,
        channels: u32,
        sample_rate: u32,
        creation_flags: u32,
    ) -> Self {
        Self {
            engine,
            kind,
            creation_flags,
            input_channels: channels,
            input_sample_rate: sample_rate.max(1),
            max_frequency_ratio: XAUDIO2_DEFAULT_FREQ_RATIO,
            frequency_ratio: 1.0,
            volume: 1.0,
            channel_volumes: vec![1.0; usize::try_from(channels).unwrap_or(MAX_SOURCE_CHANNELS)],
            output_matrix: Vec::new(),
            filter: FilterParameters::default(),
            effects: Vec::new(),
            sends: Vec::new(),
            callback: 0,
            channel_mask: DEFAULT_CHANNEL_MASK,
            playing: false,
            samples_played: 0,
            buffers: VecDeque::new(),
            source_format: WaveFormat::default(),
        }
    }

    /// Frames of source material this voice still has queued.
    fn queued_frames(&self) -> u64 {
        self.buffers.iter().fold(0u64, |total, buffer| {
            let remaining = (buffer.end_frame() - buffer.position).max(0.0) as u64;
            total.saturating_add(remaining)
        })
    }

    /// Mix `frames` output frames of this voice into the interleaved stereo
    /// block `out`.
    ///
    /// The queued PCM is resampled from the voice's own rate and
    /// `FrequencyRatio`, the voice volume / per-channel volumes / output matrix
    /// are applied, `SamplesPlayed` advances in *source* frames, and a buffer
    /// that runs out is retired so the next one starts on the frame the previous
    /// one ended.
    fn mix_into(&mut self, out: &mut [f32], frames: usize) {
        if !self.playing {
            return;
        }
        let Self {
            buffers,
            volume,
            channel_volumes,
            output_matrix,
            input_channels,
            input_sample_rate,
            frequency_ratio,
            samples_played,
            playing,
            ..
        } = self;
        let step = f64::from((*input_sample_rate).max(1)) / f64::from(ENGINE_SAMPLE_RATE)
            * f64::from(*frequency_ratio);
        if !step.is_finite() || step <= 0.0 {
            *playing = false;
            return;
        }
        let src_channels = usize::try_from(*input_channels)
            .unwrap_or(MAX_SOURCE_CHANNELS)
            .clamp(1, MAX_SOURCE_CHANNELS);
        let mut mixed: u64 = 0;
        'block: for frame in 0..frames {
            loop {
                let Some(mut buffer) = buffers.pop_front() else {
                    *playing = false;
                    break 'block;
                };
                if buffer.finished() {
                    // Retired: the next buffer's first frame lands on this
                    // output frame, which is what gapless playback means.
                    continue;
                }
                let mut samples = [0.0f32; MAX_SOURCE_CHANNELS];
                let position = buffer.position;
                for (channel, slot) in samples.iter_mut().take(src_channels).enumerate() {
                    *slot = buffer.sample(channel, position);
                }
                let base = frame.saturating_mul(ENGINE_CHANNELS);
                for offset in 0..ENGINE_CHANNELS {
                    let mut accumulator = 0.0f32;
                    for (src, sample) in samples.iter().take(src_channels).enumerate() {
                        let route = routing_gain(output_matrix, src_channels, src, offset);
                        if route == 0.0 {
                            continue;
                        }
                        let channel_volume = channel_volumes.get(src).copied().unwrap_or(1.0);
                        accumulator += route * channel_volume * sample;
                    }
                    if let Some(slot) = out.get_mut(base.saturating_add(offset)) {
                        *slot += accumulator * *volume;
                    }
                }
                buffer.advance(step);
                if !buffer.finished() {
                    buffers.push_front(buffer);
                }
                break;
            }
            mixed = mixed.saturating_add(1);
        }
        let advanced = (mixed as f64 * step) as u64;
        *samples_played = samples_played.saturating_add(advanced);
    }
}

/// One live `IXAudio2`.
#[derive(Debug)]
struct EngineRecord {
    /// COM reference count.
    refcount: u32,
    /// The guest's `IXAudio2EngineCallback`, if it registered one.
    callbacks: u64,
    /// Whether `StartEngine` has been called since the last `StopEngine`.
    running: bool,
    /// `XAUDIO2_DEBUG_CONFIGURATION::TraceMask` as last set.
    debug_trace_mask: u32,
    /// `XAUDIO2_DEBUG_CONFIGURATION::BreakMask` as last set.
    debug_break_mask: u32,
    /// `CommitChanges` calls seen.
    commits: u64,
    /// Frames already reported through `XAUDIO2_PERFORMANCE_DATA`.
    reported_frames: u64,
    /// Quanta already reported through `XAUDIO2_PERFORMANCE_DATA`.
    reported_quanta: u64,
}

impl Default for EngineRecord {
    fn default() -> Self {
        Self {
            refcount: 1,
            callbacks: 0,
            running: false,
            debug_trace_mask: 0,
            debug_break_mask: 0,
            commits: 0,
            reported_frames: 0,
            reported_quanta: 0,
        }
    }
}

/// What a guest `IUnknown` from `CreateAudioReverb` / `CreateAudioVolumeMeter` /
/// `CreateFX` stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApoKind {
    /// `CreateAudioReverb`.
    AudioReverb,
    /// `CreateAudioVolumeMeter`.
    AudioVolumeMeter,
    /// `CreateFX`, holding the requested CLSID so the record names what the
    /// guest asked for even though no effect is built.
    Fx([u8; 16]),
}

/// One live APO `IUnknown`.
#[derive(Debug, Clone, Copy)]
struct ApoRecord {
    /// COM reference count.
    refcount: u32,
    /// What it stands for.
    kind: ApoKind,
}

/// One `XAUDIO2_PERFORMANCE_DATA` snapshot, taken from the mixer's own counters.
#[derive(Debug, Default, Clone, Copy)]
struct PerformanceData {
    /// Mixing work since the previous query, in nominal cycles.
    audio_cycles: u64,
    /// Engine work since the previous query, in nominal cycles.
    total_cycles: u64,
    /// Frames still queued, i.e. the output latency in samples.
    latency_samples: u32,
    /// Host bytes the queued PCM occupies.
    memory_usage: u32,
    /// Source voices currently playing.
    active_source_voices: u32,
    /// Source voices in existence.
    total_source_voices: u32,
    /// Submix voices in existence.
    active_submix_voices: u32,
}

/// Engine, voice and APO tables for `xaudio2_*.dll`, plus the counters
/// `XAUDIO2_PERFORMANCE_DATA` reports.
#[derive(Debug, Default)]
pub struct XAudio2State {
    engines: HashMap<u64, EngineRecord>,
    voices: HashMap<u64, VoiceRecord>,
    apos: HashMap<u64, ApoRecord>,
    /// Output frames mixed since the session started.
    mixed_frames: u64,
    /// Mix quanta run since the session started.
    quanta: u64,
}

impl XAudio2State {
    /// One `IXAudio2::AddRef`. An untracked handle reports itself live rather
    /// than resurrecting a record.
    fn engine_add_ref(&mut self, engine: u64) -> u32 {
        self.engines.get_mut(&engine).map_or(1, |record| {
            record.refcount = record.refcount.saturating_add(1);
            record.refcount
        })
    }

    /// One `IXAudio2::Release`; the last one takes the engine's voices with it,
    /// as the real engine does.
    fn engine_release(&mut self, engine: u64) -> u32 {
        let Some(record) = self.engines.get_mut(&engine) else {
            return 0;
        };
        record.refcount = record.refcount.saturating_sub(1);
        let remaining = record.refcount;
        if remaining > 0 {
            return remaining;
        }
        self.engines.remove(&engine);
        self.voices.retain(|_, voice| voice.engine != engine);
        0
    }

    /// One `AddRef` on an APO `IUnknown`.
    fn apo_add_ref(&mut self, apo: u64) -> u32 {
        self.apos.get_mut(&apo).map_or(1, |record| {
            record.refcount = record.refcount.saturating_add(1);
            record.refcount
        })
    }

    /// One `Release` on an APO `IUnknown`.
    fn apo_release(&mut self, apo: u64) -> u32 {
        let Some(record) = self.apos.get_mut(&apo) else {
            return 0;
        };
        record.refcount = record.refcount.saturating_sub(1);
        let remaining = record.refcount;
        if remaining > 0 {
            return remaining;
        }
        self.apos.remove(&apo);
        0
    }

    /// Mix `frames` output frames of every playing source voice into one
    /// interleaved 48 kHz stereo block.
    ///
    /// Mastering-voice volumes scale the result; see the module docs for why
    /// submix sends do not.
    #[must_use]
    pub fn mix_block(&mut self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; frames.saturating_mul(ENGINE_CHANNELS)];
        if out.is_empty() {
            return out;
        }
        let mut mastering_gain = 1.0f32;
        for voice in self.voices.values() {
            if voice.kind == VoiceKind::Mastering {
                mastering_gain *= voice.volume;
            }
        }
        for voice in self.voices.values_mut() {
            if voice.kind == VoiceKind::Source {
                voice.mix_into(&mut out, frames);
            }
        }
        if mastering_gain != 1.0 {
            for sample in &mut out {
                *sample *= mastering_gain;
            }
        }
        self.mixed_frames = self.mixed_frames.saturating_add(frames as u64);
        out
    }

    /// Advance the engine by one quantum and hand back the block it mixed.
    ///
    /// Every production caller hands the block to the host sink (see
    /// [`render_into_sink`]); the call is both the mixing work it does and the
    /// state it advances.
    #[must_use]
    pub fn render_quantum(&mut self) -> Vec<f32> {
        self.quanta = self.quanta.saturating_add(1);
        self.mix_block(ENGINE_QUANTUM_FRAMES)
    }

    /// The counters one `IXAudio2::GetPerformanceData` reports.
    fn performance(&mut self, engine: u64) -> PerformanceData {
        let frames = self.mixed_frames;
        let quanta = self.quanta;
        let (since_frames, since_quanta) = match self.engines.get_mut(&engine) {
            Some(record) => {
                let since_frames = frames.saturating_sub(record.reported_frames);
                let since_quanta = quanta.saturating_sub(record.reported_quanta);
                record.reported_frames = frames;
                record.reported_quanta = quanta;
                (since_frames, since_quanta)
            }
            None => (0, 0),
        };
        let mut latency_samples = 0u64;
        let mut memory_usage = 0u64;
        let mut active_source_voices = 0u32;
        let mut total_source_voices = 0u32;
        let mut active_submix_voices = 0u32;
        for voice in self.voices.values() {
            match voice.kind {
                VoiceKind::Source => {
                    total_source_voices = total_source_voices.saturating_add(1);
                    if voice.playing {
                        active_source_voices = active_source_voices.saturating_add(1);
                        latency_samples = latency_samples.saturating_add(voice.queued_frames());
                    }
                    for buffer in &voice.buffers {
                        memory_usage = memory_usage
                            .saturating_add((buffer.pcm.len() as u64).saturating_mul(4));
                    }
                }
                VoiceKind::Submix => {
                    active_submix_voices = active_submix_voices.saturating_add(1);
                }
                VoiceKind::Mastering => {}
            }
        }
        PerformanceData {
            audio_cycles: since_frames.saturating_mul(NOMINAL_MIX_CYCLES_PER_FRAME),
            total_cycles: since_quanta.saturating_mul(NOMINAL_ENGINE_CYCLES_PER_QUANTUM),
            latency_samples: u32::try_from(latency_samples).unwrap_or(u32::MAX),
            memory_usage: u32::try_from(memory_usage).unwrap_or(u32::MAX),
            active_source_voices,
            total_source_voices,
            active_submix_voices,
        }
    }
}

crate::soft_dispatch::soft_exports! {
    ("createaudioreverb", handle_create_audio_reverb),
    ("createaudiovolumemeter", handle_create_audio_volume_meter),
    ("createfx", handle_create_fx),
    ("x3daudiocalculate", handle_x3d_audio_calculate),
    ("x3daudioinitialize", handle_x3d_audio_initialize),
    ("xaudio2create", handle_x_audio2_create),
    ("xaudio2createwithversioninfo", handle_x_audio2_create_with_version_info),
}

/// Dispatch an `XAUDIO2_*.dll` / `X3DAUDIO1_*.dll` / `XAPOFX1_*.dll` flat export
/// or host COM vtable slot.
pub fn dispatch_xaudio2(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        return dispatch_xaudio2_com(ctx, prefix, slot);
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── COM dispatch router ───────────────────────────────────────────────────────

/// Route one `"{Prefix}::SlotNN"` name.
///
/// `IXAudio2` is the prefix for two different objects: the engine itself, and
/// the `IUnknown` an APO export hands back (see [`ApoKind`]), which is
/// recognisable only by looking the `this` pointer up in the APO table.
fn dispatch_xaudio2_com(
    ctx: &mut HandlerContext<'_>,
    prefix: &str,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let this = ctx.engine.read_rcx()?;
    if prefix == "IXAudio2" && ctx.state.xaudio2().apos.contains_key(&this) {
        return Ok(Some(dispatch_apo(ctx, this, slot)?));
    }
    let result = match prefix {
        "IXAudio2" => dispatch_engine(ctx, this, slot)?,
        "IXAudio2SourceVoice" | "IXAudio2SubmixVoice" | "IXAudio2MasteringVoice" => {
            if slot <= VOICE_BASE_LAST_SLOT {
                dispatch_voice_base(ctx, this, slot)?
            } else {
                match (prefix, slot) {
                    ("IXAudio2SourceVoice", _) => dispatch_source_voice(ctx, this, slot)?,
                    ("IXAudio2MasteringVoice", _) => dispatch_mastering_voice(ctx, this, slot)?,
                    _ => ctx.finish(E_NOTIMPL)?,
                }
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}

// ── IXAudio2 ──────────────────────────────────────────────────────────────────

/// Mix one engine quantum and hand the block to the host audio sink.
///
/// This is where an `xaudio2` soundtrack becomes audible: the engine's mixer
/// still advances on the guest's own polls (`CommitChanges`,
/// `GetPerformanceData`, `GetState`), and each poll now plays the quantum it
/// mixed instead of dropping it. [`crate::audio_out`] resamples nothing here —
/// the block is already on the host bus, 48 kHz stereo `f32`.
fn render_into_sink(ctx: &mut HandlerContext<'_>) {
    let block = ctx.state.xaudio2().render_quantum();
    ctx.state
        .audio()
        .sink()
        .submit_stereo(crate::audio_out::Stream::Xaudio2, &block);
}

/// `IXAudio2` (16 slots).
fn dispatch_engine(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 0: QueryInterface(this, riid, ppv)
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN || iid == IID_IXAUDIO2 {
                    ctx.state.xaudio2().engine_add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            ctx.finish(E_NOINTERFACE)
        }
        // 1: AddRef
        1 => {
            let refcount = ctx.state.xaudio2().engine_add_ref(this);
            ctx.finish(u64::from(refcount))
        }
        // 2: Release
        2 => {
            let refcount = ctx.state.xaudio2().engine_release(this);
            ctx.finish(u64::from(refcount))
        }
        // 3: GetDeviceCount(this, pCount)
        3 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, out, 1)?;
            ctx.finish(S_OK)
        }
        // 4: GetDeviceDetails(this, DeviceIndex, pDeviceDetails)
        4 => {
            let index = crate::kernel32::low_u32(
                ctx.engine.read_rdx()?,
                "IXAudio2::GetDeviceDetails index",
            )?;
            let details = ctx.engine.read_r8()?;
            if details == 0 {
                return ctx.finish(E_POINTER);
            }
            if index != 0 {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            write_bytes(&mut *ctx.engine, details, &device_details())?;
            ctx.finish(S_OK)
        }
        // 5: Initialize(this, Flags, XAudio2Processor) — the engine is already
        // running the only endpoint WIE has.
        5 => ctx.finish(S_OK),
        // 6: RegisterForCallbacks(this, pCallback)
        6 => {
            let callback = ctx.engine.read_rdx()?;
            if let Some(record) = ctx.state.xaudio2().engines.get_mut(&this) {
                record.callbacks = callback;
            }
            ctx.finish(S_OK)
        }
        // 7: UnregisterForCallbacks(this, pCallback) — clears only when the
        // guest unregisters the callback it registered.
        7 => {
            let callback = ctx.engine.read_rdx()?;
            if let Some(record) = ctx.state.xaudio2().engines.get_mut(&this)
                && record.callbacks == callback
            {
                record.callbacks = 0;
            }
            ctx.finish(S_OK)
        }
        // 8: CreateSourceVoice
        8 => create_source_voice(ctx, this),
        // 9: CreateSubmixVoice
        9 => create_submix_voice(ctx, this),
        // 10: CreateMasteringVoice
        10 => create_mastering_voice(ctx, this),
        // 11: StartEngine
        11 => {
            let known = match ctx.state.xaudio2().engines.get_mut(&this) {
                Some(record) => {
                    record.running = true;
                    true
                }
                None => false,
            };
            if !known {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            render_into_sink(ctx);
            ctx.finish(S_OK)
        }
        // 12: StopEngine
        12 => {
            let known = match ctx.state.xaudio2().engines.get_mut(&this) {
                Some(record) => {
                    record.running = false;
                    true
                }
                None => false,
            };
            ctx.finish(if known { S_OK } else { XAUDIO2_E_INVALID_CALL })
        }
        // 13: CommitChanges(this, OperationSet)
        13 => {
            let known = match ctx.state.xaudio2().engines.get_mut(&this) {
                Some(record) => {
                    record.commits = record.commits.saturating_add(1);
                    true
                }
                None => false,
            };
            if !known {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            render_into_sink(ctx);
            ctx.finish(S_OK)
        }
        // 14: GetPerformanceData(this, pPerfData)
        14 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let performance = ctx.state.xaudio2().performance(this);
            write_bytes(&mut *ctx.engine, out, &performance_data(&performance))?;
            render_into_sink(ctx);
            ctx.finish(S_OK)
        }
        // 15: SetDebugConfiguration(this, pDebugConfiguration, pReserved)
        15 => {
            let config = ctx.engine.read_rdx()?;
            if config != 0 {
                let trace_mask = read_u32(&mut *ctx.engine, config)?;
                let break_mask =
                    read_u32(&mut *ctx.engine, checked_address(config, 4, "BreakMask"))?;
                if let Some(record) = ctx.state.xaudio2().engines.get_mut(&this) {
                    record.debug_trace_mask = trace_mask;
                    record.debug_break_mask = break_mask;
                }
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `HRESULT CreateSourceVoice(IXAudio2SourceVoice **ppSourceVoice,
/// const WAVEFORMATEX *pSourceFormat, UINT32 Flags, float MaxFrequencyRatio,
/// IXAudio2VoiceCallback *pCallback, const XAUDIO2_VOICE_SENDS *pSendList,
/// const XAUDIO2_EFFECT_CHAIN *pEffectChain)`
///
/// `MaxFrequencyRatio` is the fourth argument after `this`, so Win64 passes it
/// on the stack — a `float` in the low half of the argument slot.
fn create_source_voice(ctx: &mut HandlerContext<'_>, engine: u64) -> Result<WinApiHandlerResult> {
    let pp_voice = ctx.engine.read_rdx()?;
    let format_ptr = ctx.engine.read_r8()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_r9()?, "CreateSourceVoice flags")?;
    let max_ratio = read_stack_f32(ctx, 4)?;
    let callback = arg(&mut *ctx.engine, 5)?;
    let send_list = arg(&mut *ctx.engine, 6)?;
    if pp_voice == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_voice, 0)?;
    if format_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let format = read_wave_format(&mut *ctx.engine, format_ptr)?;
    let frame_bytes = format
        .channels
        .saturating_mul(u16::try_from(format.sample_bytes()).unwrap_or(u16::MAX));
    if format.channels == 0
        || usize::from(format.channels) > MAX_SOURCE_CHANNELS
        || format.sample_rate == 0
        || (format.block_align != 0 && format.block_align != frame_bytes)
    {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    }
    let sends = read_send_list(ctx, send_list)?;
    let voice = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::XAudio2SourceVoice,
        SOURCE_VOICE_SLOTS,
    )?;
    if voice == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    let mut record = VoiceRecord::new(
        engine,
        VoiceKind::Source,
        u32::from(format.channels),
        format.sample_rate,
        flags,
    );
    record.max_frequency_ratio = if max_ratio.is_finite() && max_ratio >= XAUDIO2_MIN_FREQ_RATIO {
        max_ratio.min(XAUDIO2_MAX_FREQ_RATIO)
    } else {
        XAUDIO2_DEFAULT_FREQ_RATIO
    };
    record.callback = callback;
    record.sends = sends;
    record.source_format = format;
    ctx.state.xaudio2().voices.insert(voice, record);
    write_u64(&mut *ctx.engine, pp_voice, voice)?;
    ctx.finish(S_OK)
}

/// `HRESULT CreateSubmixVoice(IXAudio2SubmixVoice **ppSubmixVoice,
/// UINT32 InputChannels, UINT32 InputSampleRate, UINT32 Flags,
/// UINT32 ProcessingStage, const XAUDIO2_VOICE_SENDS *pSendList,
/// const XAUDIO2_EFFECT_CHAIN *pEffectChain)`
fn create_submix_voice(ctx: &mut HandlerContext<'_>, engine: u64) -> Result<WinApiHandlerResult> {
    let pp_voice = ctx.engine.read_rdx()?;
    let channels = crate::kernel32::low_u32(ctx.engine.read_r8()?, "CreateSubmixVoice channels")?;
    let sample_rate =
        crate::kernel32::low_u32(ctx.engine.read_r9()?, "CreateSubmixVoice sample rate")?;
    let flags = crate::kernel32::low_u32(arg(&mut *ctx.engine, 4)?, "CreateSubmixVoice flags")?;
    let send_list = arg(&mut *ctx.engine, 6)?;
    if pp_voice == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_voice, 0)?;
    if channels == 0 || channels > MAX_BUS_CHANNELS {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    }
    let sends = read_send_list(ctx, send_list)?;
    let voice = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::XAudio2SubmixVoice,
        SUBMIT_VOICE_SLOTS,
    )?;
    if voice == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    let mut record = VoiceRecord::new(
        engine,
        VoiceKind::Submix,
        channels,
        if sample_rate == 0 {
            ENGINE_SAMPLE_RATE
        } else {
            sample_rate
        },
        flags,
    );
    record.sends = sends;
    ctx.state.xaudio2().voices.insert(voice, record);
    write_u64(&mut *ctx.engine, pp_voice, voice)?;
    ctx.finish(S_OK)
}

/// `HRESULT CreateMasteringVoice(IXAudio2MasteringVoice **ppMasteringVoice,
/// UINT32 InputChannels, UINT32 InputSampleRate, UINT32 Flags, UINT32
/// DeviceIndex, const XAUDIO2_EFFECT_CHAIN *pEffectChain,
/// AUDIO_STREAM_CATEGORY StreamCategory)`
///
/// XAudio2 2.8 replaced `DeviceIndex` with `LPCWSTR DeviceId`; both are the
/// fifth argument after `this` and both are ignored, because WIE has exactly one
/// endpoint and no other device to name.
fn create_mastering_voice(
    ctx: &mut HandlerContext<'_>,
    engine: u64,
) -> Result<WinApiHandlerResult> {
    let pp_voice = ctx.engine.read_rdx()?;
    let channels =
        crate::kernel32::low_u32(ctx.engine.read_r8()?, "CreateMasteringVoice channels")?;
    let sample_rate =
        crate::kernel32::low_u32(ctx.engine.read_r9()?, "CreateMasteringVoice sample rate")?;
    let flags = crate::kernel32::low_u32(arg(&mut *ctx.engine, 4)?, "CreateMasteringVoice flags")?;
    let device = arg(&mut *ctx.engine, 5)?;
    if pp_voice == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_voice, 0)?;
    if channels > MAX_BUS_CHANNELS {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    }
    let voice = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::XAudio2MasteringVoice,
        MASTERING_VOICE_SLOTS,
    )?;
    if voice == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    let mut record = VoiceRecord::new(
        engine,
        VoiceKind::Mastering,
        if channels == 0 {
            DEFAULT_CHANNELS
        } else {
            channels
        },
        if sample_rate == 0 {
            ENGINE_SAMPLE_RATE
        } else {
            sample_rate
        },
        flags,
    );
    record.playing = true;
    tracing::debug!(
        device = ?device,
        channels = record.input_channels,
        sample_rate = record.input_sample_rate,
        "CreateMasteringVoice: WIE's only endpoint is the 48 kHz stereo bus"
    );
    ctx.state.xaudio2().voices.insert(voice, record);
    write_u64(&mut *ctx.engine, pp_voice, voice)?;
    ctx.finish(S_OK)
}
// ── IXAudio2Voice base (slots 0..=18) ─────────────────────────────────────────

/// The methods every voice kind shares. `IXAudio2Voice` does not derive from
/// `IUnknown`: slot 0 is `GetVoiceDetails` and slot 18 is `DestroyVoice`.
fn dispatch_voice_base(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 0: GetVoiceDetails(this, pVoiceDetails)
        0 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(voice) = ctx.state.xaudio2().voices.get(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            let details = voice_details(voice);
            write_bytes(&mut *ctx.engine, out, &details)?;
            ctx.finish(S_OK)
        }
        // 1: SetOutputVoices(this, pSendList)
        1 => ctx.finish(S_OK),
        // 2: SetEffectChain(this, pEffectChain)
        2 => {
            let chain = ctx.engine.read_rdx()?;
            let count = if chain == 0 {
                0
            } else {
                // XAUDIO2_EFFECT_CHAIN (x64): EffectCount@0, pEffectDescriptors@8
                read_u32(&mut *ctx.engine, chain)?
            };
            let bounded = usize::try_from(count).unwrap_or(0).min(MAX_VOICE_SENDS);
            if let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) {
                voice.effects = vec![true; bounded];
            }
            ctx.finish(S_OK)
        }
        // 3: EnableEffect(this, EffectIndex, OperationSet)
        3 => set_effect_state(ctx, this, true),
        // 4: DisableEffect(this, EffectIndex, OperationSet)
        4 => set_effect_state(ctx, this, false),
        // 5: GetEffectState(this, EffectIndex, pEnabled)
        5 => {
            let index = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetEffectState index")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(voice) = ctx.state.xaudio2().voices.get(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            let Some(enabled) = voice
                .effects
                .get(usize::try_from(index).unwrap_or(usize::MAX))
                .copied()
            else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            write_u32(&mut *ctx.engine, out, u32::from(enabled))?;
            ctx.finish(S_OK)
        }
        // 6: SetEffectParameters, 7: GetEffectParameters — no XAPO runs, so
        // there are no parameters to keep (module docs).
        6 | 7 => ctx.finish(S_OK),
        // 8: SetFilterParameters(this, pParameters, OperationSet)
        8 => {
            let params = ctx.engine.read_rdx()?;
            if params == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let filter = read_filter_parameters(&mut *ctx.engine, params)?;
            if let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) {
                voice.filter = filter;
            }
            ctx.finish(S_OK)
        }
        // 9: GetFilterParameters(this, pParameters)
        9 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let filter = ctx
                .state
                .xaudio2()
                .voices
                .get(&this)
                .map_or_else(FilterParameters::default, |voice| voice.filter);
            write_bytes(&mut *ctx.engine, out, &filter_parameters(&filter))?;
            ctx.finish(S_OK)
        }
        // 10: SetOutputFilterParameters, 11: GetOutputFilterParameters — the
        // per-send filter belongs to the send graph WIE does not build.
        10 => ctx.finish(S_OK),
        11 => {
            let out = ctx.engine.read_r8()?;
            if out != 0 {
                write_bytes(
                    &mut *ctx.engine,
                    out,
                    &filter_parameters(&FilterParameters::default()),
                )?;
            }
            ctx.finish(S_OK)
        }
        // 12: SetVolume(this, float Volume, OperationSet)
        12 => {
            let volume = read_xmm_f32(ctx.engine, 1);
            if let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) {
                voice.volume = volume.max(0.0);
            }
            ctx.finish(S_OK)
        }
        // 13: GetVolume(this, float *pVolume)
        13 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let volume = ctx
                .state
                .xaudio2()
                .voices
                .get(&this)
                .map_or(1.0, |voice| voice.volume);
            write_u32(&mut *ctx.engine, out, volume.to_bits())?;
            ctx.finish(S_OK)
        }
        // 14: SetChannelVolumes(this, Channels, const float *pVolumes, OperationSet)
        14 => {
            let channels =
                crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetChannelVolumes channels")?;
            let values = ctx.engine.read_r8()?;
            if values == 0 {
                return ctx.finish(E_POINTER);
            }
            if usize::try_from(channels).unwrap_or(usize::MAX) > MAX_SOURCE_CHANNELS {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            let mut volumes = Vec::with_capacity(usize::try_from(channels).unwrap_or(0));
            for index in 0..channels {
                let at = checked_address(values, u64::from(index) * 4, "SetChannelVolumes");
                volumes.push(read_f32(&mut *ctx.engine, at)?);
            }
            if let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) {
                voice.channel_volumes = volumes;
            }
            ctx.finish(S_OK)
        }
        // 15: GetChannelVolumes(this, Channels, float *pVolumes)
        15 => {
            let channels =
                crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetChannelVolumes channels")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            if usize::try_from(channels).unwrap_or(usize::MAX) > MAX_SOURCE_CHANNELS {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            let volumes = ctx
                .state
                .xaudio2()
                .voices
                .get(&this)
                .map(|voice| voice.channel_volumes.clone())
                .unwrap_or_default();
            for index in 0..channels {
                let value = volumes
                    .get(usize::try_from(index).unwrap_or(usize::MAX))
                    .copied()
                    .unwrap_or(1.0);
                let at = checked_address(out, u64::from(index) * 4, "GetChannelVolumes");
                write_f32(&mut *ctx.engine, at, value)?;
            }
            ctx.finish(S_OK)
        }
        // 16: SetOutputMatrix(this, pDestinationVoice, SourceChannels,
        //     DestinationChannels, const float *pLevelMatrix, OperationSet)
        16 => {
            let source_channels =
                crate::kernel32::low_u32(ctx.engine.read_r8()?, "SetOutputMatrix source channels")?;
            let destination_channels = crate::kernel32::low_u32(
                ctx.engine.read_r9()?,
                "SetOutputMatrix destination channels",
            )?;
            let matrix = arg(&mut *ctx.engine, 4)?;
            if matrix == 0 {
                return ctx.finish(E_POINTER);
            }
            let total = u64::from(source_channels) * u64::from(destination_channels);
            if source_channels == 0
                || destination_channels == 0
                || total > u64::from(MAX_X3D_CHANNELS) * u64::from(MAX_X3D_CHANNELS)
            {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            let Some(elements) = usize::try_from(total).ok() else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            let mut levels = Vec::with_capacity(elements);
            for index in 0..total {
                let at = checked_address(matrix, index * 4, "SetOutputMatrix");
                levels.push(read_f32(&mut *ctx.engine, at)?);
            }
            if let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) {
                voice.output_matrix = levels;
            }
            ctx.finish(S_OK)
        }
        // 17: GetOutputMatrix(this, pDestinationVoice, SourceChannels,
        //     DestinationChannels, float *pLevelMatrix)
        17 => {
            let source_channels =
                crate::kernel32::low_u32(ctx.engine.read_r8()?, "GetOutputMatrix source channels")?;
            let destination_channels = crate::kernel32::low_u32(
                ctx.engine.read_r9()?,
                "GetOutputMatrix destination channels",
            )?;
            let out = arg(&mut *ctx.engine, 4)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            if source_channels == 0 || destination_channels == 0 {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            let matrix = ctx
                .state
                .xaudio2()
                .voices
                .get(&this)
                .map(|voice| voice.output_matrix.clone())
                .unwrap_or_default();
            let sources = usize::try_from(source_channels).unwrap_or(MAX_SOURCE_CHANNELS);
            let destinations = usize::try_from(destination_channels).unwrap_or(ENGINE_CHANNELS);
            for destination in 0..destinations {
                for source in 0..sources {
                    let index = destination.saturating_mul(sources).saturating_add(source);
                    let value = routing_gain(&matrix, sources, source, destination);
                    let offset = u64::try_from(index).unwrap_or(0).saturating_mul(4);
                    let at = checked_address(out, offset, "GetOutputMatrix");
                    write_f32(&mut *ctx.engine, at, value)?;
                }
            }
            ctx.finish(S_OK)
        }
        // 18: DestroyVoice(this) — the record goes, so the handle is dead.
        18 => {
            let removed = ctx.state.xaudio2().voices.remove(&this).is_some();
            ctx.finish(if removed {
                S_OK
            } else {
                XAUDIO2_E_INVALID_CALL
            })
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `EnableEffect` / `DisableEffect`: flip one effect's enabled flag.
fn set_effect_state(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    enabled: bool,
) -> Result<WinApiHandlerResult> {
    let index = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "effect index")?;
    let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) else {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    };
    let Some(flag) = voice
        .effects
        .get_mut(usize::try_from(index).unwrap_or(usize::MAX))
    else {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    };
    *flag = enabled;
    ctx.finish(S_OK)
}

// ── IXAudio2SourceVoice (slots 19..=28) ───────────────────────────────────────

/// `IXAudio2SourceVoice`'s own methods, which start at slot 19.
fn dispatch_source_voice(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 19: Start(this, Flags, OperationSet)
        19 => {
            let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            if voice.kind != VoiceKind::Source {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            voice.playing = true;
            ctx.finish(S_OK)
        }
        // 20: Stop(this, Flags, OperationSet)
        20 => {
            let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            if voice.kind != VoiceKind::Source {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            voice.playing = false;
            ctx.finish(S_OK)
        }
        // 21: SubmitSourceBuffer(this, pBuffer, pBufferWma)
        21 => submit_source_buffer(ctx, this),
        // 22: FlushSourceBuffers(this)
        22 => {
            let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            voice.buffers.clear();
            ctx.finish(S_OK)
        }
        // 23: Discontinuity(this) — drops the mixer's history; WIE's mixer keeps
        // none beyond the buffer position, so there is nothing to reset.
        23 => ctx.finish(S_OK),
        // 24: ExitLoop(this, OperationSet) — stop the current buffer looping.
        24 => {
            let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            if let Some(buffer) = voice.buffers.front_mut() {
                buffer.loop_count = buffer.loops_done;
            }
            ctx.finish(S_OK)
        }
        // 25: GetState(this, pVoiceState, Flags)
        25 => {
            let out = ctx.engine.read_rdx()?;
            let flags = crate::kernel32::low_u32(ctx.engine.read_r8()?, "GetState flags")?;
            if out == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let Some(voice) = ctx.state.xaudio2().voices.get(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            let state = voice_state(voice, flags);
            write_bytes(&mut *ctx.engine, out, &state)?;
            // A poll of the voice advances the engine, the way `dsound`'s
            // play-cursor does here: a guest with no endpoint of its own sees
            // its queue drain.
            render_into_sink(ctx);
            ctx.finish(S_OK)
        }
        // 26: SetFrequencyRatio(this, float Ratio, OperationSet)
        26 => {
            let ratio = read_xmm_f32(ctx.engine, 1);
            let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            if !ratio.is_finite() || ratio <= 0.0 {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            }
            let ceiling = voice.max_frequency_ratio.max(XAUDIO2_MIN_FREQ_RATIO);
            voice.frequency_ratio = ratio.clamp(XAUDIO2_MIN_FREQ_RATIO, ceiling);
            ctx.finish(S_OK)
        }
        // 27: GetFrequencyRatio(this, float *pRatio)
        27 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let ratio = ctx
                .state
                .xaudio2()
                .voices
                .get(&this)
                .map_or(1.0, |voice| voice.frequency_ratio);
            write_u32(&mut *ctx.engine, out, ratio.to_bits())?;
            ctx.finish(S_OK)
        }
        // 28: SetSourceSampleRate(this, NewSourceSampleRate)
        28 => {
            let rate =
                crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetSourceSampleRate rate")?;
            let Some(voice) = ctx.state.xaudio2().voices.get_mut(&this) else {
                return ctx.finish(XAUDIO2_E_INVALID_CALL);
            };
            if rate != 0 {
                voice.input_sample_rate = rate;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `HRESULT SubmitSourceBuffer(IXAudio2SourceVoice *this,
/// const XAUDIO2_BUFFER *pBuffer, const XAUDIO2_BUFFER_WMA *pBufferWma)`
///
/// The PCM is read out of guest memory here, once, and decoded to `f32` — the
/// mixer then never has to touch guest memory mid-block.
fn submit_source_buffer(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let buffer_ptr = ctx.engine.read_rdx()?;
    if buffer_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    // XAUDIO2_BUFFER (x64): Flags@0, AudioBytes@4, pAudioData@8, PlayBegin@16,
    // PlayLength@20, LoopBegin@24, LoopLength@28, LoopCount@32, pContext@40.
    // The four region fields are in frames, which is the SDK header's own
    // wording ("Length of the region to be played, in samples").
    let audio_bytes = read_u32(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 4, "AudioBytes"),
    )?;
    let data_ptr = read_u64(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 8, "pAudioData"),
    )?;
    let play_begin = u64::from(read_u32(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 16, "PlayBegin"),
    )?);
    let play_length = u64::from(read_u32(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 20, "PlayLength"),
    )?);
    let loop_begin = u64::from(read_u32(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 24, "LoopBegin"),
    )?);
    let loop_length = u64::from(read_u32(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 28, "LoopLength"),
    )?);
    let loop_count = read_u32(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 32, "LoopCount"),
    )?;
    let context = read_u64(
        &mut *ctx.engine,
        checked_address(buffer_ptr, 40, "pContext"),
    )?;
    if audio_bytes == 0 || data_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if u64::from(audio_bytes) > MAX_PCM_BYTES {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    }
    let Some(voice) = ctx.state.xaudio2().voices.get(&this) else {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    };
    if voice.kind != VoiceKind::Source || voice.buffers.len() >= XAUDIO2_MAX_QUEUED_BUFFERS {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    }
    let format = voice.source_format;
    let channels = u64::from(format.channels).max(1);
    let Some(length) = usize::try_from(audio_bytes).ok() else {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    };
    let mut raw = vec![0u8; length];
    read_bytes(&mut *ctx.engine, data_ptr, &mut raw)?;
    let pcm = decode_pcm(&raw, format);
    let total_frames = u64::try_from(pcm.len()).unwrap_or(0) / channels;
    if total_frames == 0 || play_begin >= total_frames {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    }
    let play_end = if play_length == 0 {
        total_frames
    } else {
        play_begin.saturating_add(play_length).min(total_frames)
    };
    let frames = play_end.saturating_sub(play_begin);
    if frames == 0 {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    }
    // The loop region is clipped inside the play region; a region that falls
    // outside it, or is shorter than two frames, means "no loop" rather than a
    // wrap to nowhere.
    let (loop_begin, loop_length) = if loop_count == 0 || loop_length == 0 {
        (play_begin, 0)
    } else {
        let begin = loop_begin.clamp(play_begin, play_end.saturating_sub(1));
        let end = begin
            .saturating_add(loop_length)
            .min(play_end)
            .max(begin.saturating_add(1));
        let length = end.saturating_sub(begin);
        if length < 2 {
            (play_begin, 0)
        } else {
            (begin, length)
        }
    };
    let Some(record) = ctx.state.xaudio2().voices.get_mut(&this) else {
        return ctx.finish(XAUDIO2_E_INVALID_CALL);
    };
    record.buffers.push_back(SourceBuffer {
        pcm,
        frames,
        channels: u32::try_from(channels).unwrap_or(1),
        context,
        play_begin,
        loop_begin,
        loop_length,
        loop_count,
        loops_done: 0,
        position: play_begin as f64,
    });
    // A voice that is already running plays what it was just given, without
    // waiting for the guest's next poll.
    if ctx
        .state
        .xaudio2()
        .voices
        .get(&this)
        .is_some_and(|voice| voice.playing)
    {
        render_into_sink(ctx);
    }
    ctx.finish(S_OK)
}

// ── IXAudio2MasteringVoice (slot 19) ──────────────────────────────────────────

/// `IXAudio2MasteringVoice::GetChannelMask(this, DWORD *pChannelMask)`.
fn dispatch_mastering_voice(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 19: GetChannelMask(this, pChannelMask)
        19 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let mask = ctx
                .state
                .xaudio2()
                .voices
                .get(&this)
                .map_or(DEFAULT_CHANNEL_MASK, |voice| voice.channel_mask);
            write_u32(&mut *ctx.engine, out, mask)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── APO objects ───────────────────────────────────────────────────────────────

/// The `IUnknown` behind `CreateAudioReverb`, `CreateAudioVolumeMeter` and
/// `CreateFX`. Only `QueryInterface`/`AddRef`/`Release` exist; `IXAPO` is not
/// implemented, so asking for it answers `E_NOINTERFACE`.
fn dispatch_apo(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    match slot {
        // 0: QueryInterface(this, riid, ppv)
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN {
                    ctx.state.xaudio2().apo_add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            // `IXAPO`/`IXAPOParameters` are not implemented; the record's kind
            // is what the guest asked about, so name it.
            tracing::debug!(
                kind = ?ctx.state.xaudio2().apos.get(&this).map(|record| record.kind),
                "XAudio2 APO exposes IUnknown only"
            );
            ctx.finish(E_NOINTERFACE)
        }
        // 1: AddRef
        1 => {
            let refcount = ctx.state.xaudio2().apo_add_ref(this);
            ctx.finish(u64::from(refcount))
        }
        // 2: Release
        2 => {
            let refcount = ctx.state.xaudio2().apo_release(this);
            ctx.finish(u64::from(refcount))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── flat exports ──────────────────────────────────────────────────────────────

/// `HRESULT XAudio2Create(IXAudio2 **ppXAudio2, UINT32 Flags,
/// XAUDIO2_PROCESSOR XAudio2Processor)`
fn handle_x_audio2_create(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_engine = ctx.engine.read_rcx()?;
    create_engine(ctx, pp_engine)
}

/// `HRESULT XAudio2CreateWithVersionInfo(IXAudio2 **ppXAudio2, UINT32 Flags,
/// XAUDIO2_PROCESSOR XAudio2Processor, DWORD ntddiVersion)` — the 2.8/2.9 entry
/// point, which the DLL uses to announce the DirectX runtime it was built
/// against. WIE has no runtime to compare, so the version is only logged.
fn handle_x_audio2_create_with_version_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let pp_engine = ctx.engine.read_rcx()?;
    let version = crate::kernel32::low_u32(arg(&mut *ctx.engine, 3)?, "ntddiVersion")?;
    tracing::debug!(version, "XAudio2CreateWithVersionInfo");
    create_engine(ctx, pp_engine)
}

/// Store a fresh `IXAudio2` through `pp_engine`.
fn create_engine(ctx: &mut HandlerContext<'_>, pp_engine: u64) -> Result<WinApiHandlerResult> {
    if pp_engine == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_engine, 0)?;
    let engine = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::XAudio2,
        ENGINE_SLOTS,
    )?;
    if engine == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state
        .xaudio2()
        .engines
        .insert(engine, EngineRecord::default());
    write_u64(&mut *ctx.engine, pp_engine, engine)?;
    ctx.finish(S_OK)
}

/// `HRESULT CreateAudioReverb(IUnknown **ppApo)`
fn handle_create_audio_reverb(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_apo = ctx.engine.read_rcx()?;
    create_apo(ctx, pp_apo, ApoKind::AudioReverb)
}

/// `HRESULT CreateAudioVolumeMeter(IUnknown **ppApo)`
fn handle_create_audio_volume_meter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_apo = ctx.engine.read_rcx()?;
    create_apo(ctx, pp_apo, ApoKind::AudioVolumeMeter)
}

/// `HRESULT CreateFX(REFCLSID clsid, IUnknown **ppEffect, const void *pInitData,
/// UINT32 InitDataByteSize)`
fn handle_create_fx(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let clsid_ptr = ctx.engine.read_rcx()?;
    let pp_effect = ctx.engine.read_rdx()?;
    if clsid_ptr == 0 || pp_effect == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut clsid = [0u8; 16];
    read_bytes(&mut *ctx.engine, clsid_ptr, &mut clsid)?;
    create_apo(ctx, pp_effect, ApoKind::Fx(clsid))
}

/// Store a fresh APO `IUnknown` standing for `kind` through `pp_apo`.
fn create_apo(
    ctx: &mut HandlerContext<'_>,
    pp_apo: u64,
    kind: ApoKind,
) -> Result<WinApiHandlerResult> {
    if pp_apo == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_apo, 0)?;
    let apo = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::XAudio2,
        APO_SLOTS,
    )?;
    if apo == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state
        .xaudio2()
        .apos
        .insert(apo, ApoRecord { refcount: 1, kind });
    write_u64(&mut *ctx.engine, pp_apo, apo)?;
    ctx.finish(S_OK)
}

// ── X3DAudio exports ──────────────────────────────────────────────────────────

/// What WIE stores in an `X3DAUDIO_HANDLE`, recovered by `X3DAudioCalculate`.
#[derive(Debug, Clone, Copy)]
struct X3dInstance {
    /// `dwChannelMask` — the destination speakers.
    channel_mask: u32,
    /// Metres per second, as `X3DAudioInitialize` was told.
    speed_of_sound: f32,
}

/// The handle bytes for `instance`.
fn x3d_handle(instance: X3dInstance) -> [u8; X3DAUDIO_HANDLE_BYTES] {
    let mut handle = [0u8; X3DAUDIO_HANDLE_BYTES];
    let mut put = |offset: usize, bytes: &[u8]| {
        if let Some(slot) = handle.get_mut(offset..offset.saturating_add(bytes.len())) {
            slot.copy_from_slice(bytes);
        }
    };
    put(0, &X3D_HANDLE_MAGIC);
    put(4, &X3DAUDIO_HANDLE_VERSION.to_le_bytes());
    put(8, &instance.channel_mask.to_le_bytes());
    put(12, &instance.speed_of_sound.to_le_bytes());
    put(16, &X3D_HANDLE_TAIL);
    handle
}

/// Recover an [`X3dInstance`] from guest handle bytes.
///
/// `None` when the buffer does not carry WIE's magic and version: a caller that
/// never ran `X3DAudioInitialize` gets `E_INVALIDARG`, which is what the real
/// `x3daudio` reports for a handle it did not write.
fn parse_x3d_handle(bytes: &[u8]) -> Option<X3dInstance> {
    if bytes.len() < X3DAUDIO_HANDLE_BYTES {
        return None;
    }
    if bytes.get(0..4)? != X3D_HANDLE_MAGIC {
        return None;
    }
    if bytes.get(16..20)? != X3D_HANDLE_TAIL {
        return None;
    }
    let version = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    if version != X3DAUDIO_HANDLE_VERSION {
        return None;
    }
    let channel_mask = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    let speed_of_sound = f32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?);
    if !speed_of_sound.is_finite() || speed_of_sound <= 0.0 {
        return None;
    }
    Some(X3dInstance {
        channel_mask,
        speed_of_sound,
    })
}

/// `HRESULT X3DAudioInitialize(UINT32 SpeakerChannelMask, FLOAT32 SpeedOfSound,
/// X3DAUDIO_HANDLE Instance)`
fn handle_x3d_audio_initialize(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let mask = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "X3DAudioInitialize mask")?;
    let speed = read_xmm_f32(ctx.engine, 1);
    let instance_ptr = ctx.engine.read_r8()?;
    if instance_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let instance = X3dInstance {
        channel_mask: if mask == 0 {
            DEFAULT_CHANNEL_MASK
        } else {
            mask
        },
        speed_of_sound: if speed.is_finite() && speed > 0.0 {
            speed
        } else {
            DS3D_DEFAULT_SPEED_OF_SOUND
        },
    };
    write_bytes(&mut *ctx.engine, instance_ptr, &x3d_handle(instance))?;
    ctx.finish(S_OK)
}

/// `HRESULT X3DAudioCalculate(X3DAUDIO_HANDLE Instance,
/// const X3DAUDIO_LISTENER *pListener, const X3DAUDIO_EMITTER *pEmitter,
/// UINT32 Flags, X3DAUDIO_DSP_SETTINGS *pDSPSettings)`
fn handle_x3d_audio_calculate(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle_ptr = ctx.engine.read_rcx()?;
    let listener_ptr = ctx.engine.read_rdx()?;
    let emitter_ptr = ctx.engine.read_r8()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_r9()?, "X3DAudioCalculate flags")?;
    let settings_ptr = arg(&mut *ctx.engine, 4)?;
    if handle_ptr == 0 || settings_ptr == 0 || emitter_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut handle = [0u8; X3DAUDIO_HANDLE_BYTES];
    read_bytes(&mut *ctx.engine, handle_ptr, &mut handle)?;
    let Some(instance) = parse_x3d_handle(&handle) else {
        return ctx.finish(E_INVALIDARG);
    };
    // X3DAUDIO_DSP_SETTINGS (x64): pMatrix@0, pDelayTimes@8, SrcChannelCount@16,
    // DstChannelCount@20, LPFFrequency@24, ReverbLevel@28, ReverbLPFFrequency@32,
    // DopplerFactor@36. Every write below stays inside that first 40 bytes,
    // which is the smallest this struct has ever been.
    let matrix_ptr = read_u64(&mut *ctx.engine, settings_ptr)?;
    let delay_ptr = read_u64(
        &mut *ctx.engine,
        checked_address(settings_ptr, 8, "pDelayTimes"),
    )?;
    let src_channels = read_u32(
        &mut *ctx.engine,
        checked_address(settings_ptr, 16, "SrcChannelCount"),
    )?;
    let dst_channels = read_u32(
        &mut *ctx.engine,
        checked_address(settings_ptr, 20, "DstChannelCount"),
    )?;
    if src_channels == 0
        || dst_channels == 0
        || src_channels > MAX_X3D_CHANNELS
        || dst_channels > MAX_X3D_CHANNELS
    {
        return ctx.finish(E_INVALIDARG);
    }
    if (flags & X3DAUDIO_CALCULATE_MATRIX) != 0 && matrix_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if (flags & X3DAUDIO_CALCULATE_DELAY) != 0 && delay_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let listener = read_listener(ctx, listener_ptr)?;
    let emitter = read_emitter(ctx, emitter_ptr)?;
    let computed = compute_x3d(
        &listener,
        &emitter,
        instance,
        flags,
        src_channels,
        dst_channels,
    );
    if (flags & X3DAUDIO_CALCULATE_MATRIX) != 0 {
        for (index, level) in computed.matrix.iter().enumerate() {
            let offset = u64::try_from(index).unwrap_or(0).saturating_mul(4);
            let at = checked_address(matrix_ptr, offset, "X3DAudioCalculate matrix");
            write_f32(&mut *ctx.engine, at, *level)?;
        }
    }
    if (flags & X3DAUDIO_CALCULATE_DELAY) != 0 {
        for index in 0..src_channels {
            let at = checked_address(
                delay_ptr,
                u64::from(index).saturating_mul(4),
                "X3DAudioCalculate delay",
            );
            write_f32(&mut *ctx.engine, at, computed.delay_ms)?;
        }
    }
    if (flags & X3DAUDIO_CALCULATE_LPF) != 0 {
        write_f32(
            &mut *ctx.engine,
            checked_address(settings_ptr, 24, "LPFFrequency"),
            computed.lpf_frequency,
        )?;
    }
    if (flags & X3DAUDIO_CALCULATE_REVERB) != 0 {
        write_f32(
            &mut *ctx.engine,
            checked_address(settings_ptr, 28, "ReverbLevel"),
            computed.reverb_level,
        )?;
    }
    if (flags & X3DAUDIO_CALCULATE_DOPPLER) != 0 {
        write_f32(
            &mut *ctx.engine,
            checked_address(settings_ptr, 36, "DopplerFactor"),
            computed.doppler_factor,
        )?;
    }
    // `X3DAUDIO_CALCULATE_EMITTER_ANGLE` has no field in
    // `X3DAUDIO_DSP_SETTINGS` to write: the angle is reported here, and only
    // when it was asked for.
    if (flags & X3DAUDIO_CALCULATE_EMITTER_ANGLE) != 0 {
        tracing::trace!(
            emitter_angle = computed.emitter_angle,
            "X3DAudioCalculate emitter angle"
        );
    }
    tracing::trace!(
        volume = computed.volume,
        distance = computed.distance,
        doppler_factor = computed.doppler_factor,
        "X3DAudioCalculate"
    );
    ctx.finish(S_OK)
}
// ── X3DAudio maths ────────────────────────────────────────────────────────────

/// A 3-component vector, read out of an `X3DAUDIO_VECTOR`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Vec3 {
    /// X component (right).
    x: f32,
    /// Y component (up).
    y: f32,
    /// Z component (forward).
    z: f32,
}

impl Vec3 {
    /// `self - other`.
    fn sub(self, other: Self) -> Self {
        Self {
            x: self.x - other.x,
            y: self.y - other.y,
            z: self.z - other.z,
        }
    }

    /// Dot product.
    fn dot(self, other: Self) -> f32 {
        self.x * other.x + self.y * other.y + self.z * other.z
    }

    /// Cross product, left-handed: `a × b` with `x` to the right.
    fn cross(self, other: Self) -> Self {
        Self {
            x: self.y * other.z - self.z * other.y,
            y: self.z * other.x - self.x * other.z,
            z: self.x * other.y - self.y * other.x,
        }
    }

    /// Euclidean length.
    fn length(self) -> f32 {
        self.dot(self).sqrt()
    }

    /// The unit vector, or `None` for a zero vector.
    fn normalized(self) -> Option<Self> {
        let length = self.length();
        if !length.is_finite() || length <= f32::EPSILON {
            return None;
        }
        Some(Self {
            x: self.x / length,
            y: self.y / length,
            z: self.z / length,
        })
    }
}

/// `X3DAUDIO_CONE`, the emitter's directivity.
#[derive(Debug, Clone, Copy)]
struct X3dCone {
    /// `InnerAngle` — the full angle of the inner cone, in radians.
    inner_angle: f32,
    /// `OuterAngle` — the full angle of the outer cone, in radians.
    outer_angle: f32,
    /// `InnerVolume`.
    inner_volume: f32,
    /// `OuterVolume`.
    outer_volume: f32,
    /// `InnerLPF`.
    inner_lpf: f32,
    /// `OuterLPF`.
    outer_lpf: f32,
    /// `InnerReverb`.
    inner_reverb: f32,
    /// `OuterReverb`.
    outer_reverb: f32,
}

/// `X3DAUDIO_LISTENER`.
#[derive(Debug, Clone, Copy, Default)]
struct X3dListener {
    /// `OrientFront`.
    front: Vec3,
    /// `OrientTop`.
    top: Vec3,
    /// `Position`.
    position: Vec3,
    /// `Velocity`.
    velocity: Vec3,
}

/// `X3DAUDIO_EMITTER`, with the curves and per-channel azimuths already read out
/// of guest memory.
#[derive(Debug, Clone, Default)]
struct X3dEmitter {
    /// `pCone`, when the emitter supplies one.
    cone: Option<X3dCone>,
    /// `OrientFront` — the cone's axis.
    front: Vec3,
    /// `Position`.
    position: Vec3,
    /// `Velocity`.
    velocity: Vec3,
    /// `InnerRadius` — inside this distance the volume curve does not fall.
    inner_radius: f32,
    /// `ChannelCount`.
    channel_count: u32,
    /// `pChannelAzimuths`, in radians.
    ///
    /// WIE adds these to the emitter's own azimuth in listener space instead of
    /// rotating them through the emitter's basis, which is why `OrientTop` and
    /// `ChannelRadius` have no field here.
    channel_azimuths: Vec<f32>,
    /// `pVolumeCurve` points, empty when the emitter supplies none.
    volume_curve: Vec<(f32, f32)>,
    /// `pLPFCurve` points, empty when the emitter supplies none.
    lpf_curve: Vec<(f32, f32)>,
    /// `pReverbCurve` points, empty when the emitter supplies none.
    reverb_curve: Vec<(f32, f32)>,
    /// `CurveDistanceScaler`.
    curve_distance_scaler: f32,
    /// `DopplerScaler`.
    doppler_scaler: f32,
}

/// One destination channel of the panning matrix.
#[derive(Debug, Clone, Copy)]
struct DestinationSpeaker {
    /// Azimuth in radians, 0 = front, positive = right.
    azimuth: f32,
    /// Whether this channel is the LFE.
    is_lfe: bool,
    /// Whether this channel is the front centre.
    is_front_center: bool,
}

/// Everything one `X3DAudioCalculate` produces.
#[derive(Debug, Clone, Default)]
struct X3dComputation {
    /// Destination-major panning matrix: `dst * src + src`.
    matrix: Vec<f32>,
    /// Delay in milliseconds, from the straight-line distance.
    delay_ms: f32,
    /// Low-pass filter frequency in Hz.
    lpf_frequency: f32,
    /// Reverb level, 0 when the emitter asks for none.
    reverb_level: f32,
    /// Doppler pitch ratio.
    doppler_factor: f32,
    /// The emitter's azimuth in listener space, in radians.
    emitter_angle: f32,
    /// Straight-line distance in metres.
    distance: f32,
    /// Distance attenuation applied to the matrix.
    volume: f32,
}

/// The cone's contribution at `angle` (radians between the emitter's forward
/// axis and the direction to the listener).
///
/// Inside half the inner angle the inner values apply, outside half the outer
/// angle the outer values do, and between them the three interpolate — which is
/// what `X3DAUDIO_CONE`'s value pairs mean.
fn cone_gains(cone: &X3dCone, angle: f32) -> (f32, f32, f32) {
    let inner = (cone.inner_angle * 0.5).abs();
    let outer = (cone.outer_angle * 0.5).abs();
    let angle = angle.abs();
    if angle <= inner {
        return (cone.inner_volume, cone.inner_lpf, cone.inner_reverb);
    }
    if angle >= outer || outer <= inner {
        return (cone.outer_volume, cone.outer_lpf, cone.outer_reverb);
    }
    let span = outer - inner;
    let t = if span <= f32::EPSILON {
        1.0
    } else {
        (angle - inner) / span
    };
    let lerp = |inside: f32, outside: f32| inside + (outside - inside) * t;
    (
        lerp(cone.inner_volume, cone.outer_volume),
        lerp(cone.inner_lpf, cone.outer_lpf),
        lerp(cone.inner_reverb, cone.outer_reverb),
    )
}

/// Value of a distance curve at `distance`, interpolated linearly between the
/// points that bracket it.
///
/// `X3DAudio` interpolates its volume curve in the amplitude domain between the
/// points it is given; WIE does the same, which is exact for the DS3D default
/// curve's own shape and a documented approximation for a guest's.
fn curve_value(points: &[(f32, f32)], distance: f32) -> f32 {
    let Some(&(first_distance, first_value)) = points.first() else {
        return 0.0;
    };
    if distance <= first_distance {
        return first_value;
    }
    for window in points.windows(2) {
        let Some((&(near_distance, near_value), &(far_distance, far_value))) =
            window.first().zip(window.get(1))
        else {
            continue;
        };
        if distance > far_distance {
            continue;
        }
        let span = far_distance - near_distance;
        if span <= f32::EPSILON {
            return far_value;
        }
        let t = (distance - near_distance) / span;
        return near_value + (far_value - near_value) * t;
    }
    points.last().map_or(0.0, |&(_, value)| value)
}

/// The destination speakers of `mask`, in Windows channel order, capped at
/// `count`.
///
/// A mask with fewer speakers than `count` (a guest that lied about its channel
/// count) fills the surplus with front-centre channels rather than dropping
/// them, so the matrix still covers every channel the guest promised.
fn destination_speakers(mask: u32, count: u32) -> Vec<DestinationSpeaker> {
    let wanted = usize::try_from(count).unwrap_or(usize::MAX);
    let mut speakers = Vec::with_capacity(wanted.min(MAX_SOURCE_CHANNELS));
    for &(bit, azimuth) in &SPEAKER_LAYOUT {
        if mask & bit == 0 {
            continue;
        }
        speakers.push(DestinationSpeaker {
            azimuth: azimuth.to_radians(),
            is_lfe: bit == SPEAKER_LOW_FREQUENCY,
            is_front_center: bit == SPEAKER_FRONT_CENTER,
        });
        if speakers.len() >= wanted {
            return speakers;
        }
    }
    while speakers.len() < wanted {
        speakers.push(DestinationSpeaker {
            azimuth: 0.0,
            is_lfe: false,
            is_front_center: true,
        });
    }
    speakers
}

/// One destination channel's equal-power gain for a source at `azimuth`.
///
/// A cardioid window over the angle to the speaker, normalized so the powers sum
/// to one: front-centre lands at `0.707` on both channels of a stereo pair and a
/// hard-right source lands at 1.0 on the right, which is the constant-power law
/// `X3DAudio`'s stereo matrix follows. The LFE is a separate bus, so it is left
/// out of the normalization.
fn pan_gains(azimuth: f32, speakers: &[DestinationSpeaker], flags: u32) -> Vec<f32> {
    if speakers.len() == 1 {
        return vec![1.0];
    }
    let redirect_lfe = (flags & X3DAUDIO_CALCULATE_REDIRECT_TO_LFE) != 0;
    let zero_center = (flags & X3DAUDIO_CALCULATE_ZEROCENTER) != 0;
    let mut gains: Vec<f32> = speakers
        .iter()
        .map(|speaker| {
            if speaker.is_lfe {
                return if redirect_lfe { 1.0 } else { 0.0 };
            }
            if zero_center && speaker.is_front_center {
                return 0.0;
            }
            0.5 * (1.0 + (azimuth - speaker.azimuth).cos())
        })
        .collect();
    let power: f32 = gains
        .iter()
        .zip(speakers)
        .filter(|(_, speaker)| !speaker.is_lfe)
        .map(|(gain, _)| gain * gain)
        .sum();
    if power > f32::EPSILON {
        let scale = 1.0 / power.sqrt();
        for (gain, speaker) in gains.iter_mut().zip(speakers) {
            if !speaker.is_lfe {
                *gain *= scale;
            }
        }
    }
    gains
}

/// Run one `X3DAudioCalculate`.
fn compute_x3d(
    listener: &X3dListener,
    emitter: &X3dEmitter,
    instance: X3dInstance,
    flags: u32,
    src_channels: u32,
    dst_channels: u32,
) -> X3dComputation {
    // Listener basis. `OrientFront`/`OrientTop` are the guest's; a zero vector
    // falls back to looking down +Z with +Y up, which is the orientation DS3D
    // documents for an unset listener.
    let front = listener.front.normalized().unwrap_or(Vec3 {
        x: 0.0,
        y: 0.0,
        z: 1.0,
    });
    let top_input = listener.top.normalized().unwrap_or(Vec3 {
        x: 0.0,
        y: 1.0,
        z: 0.0,
    });
    // Left-handed, like DirectX: right = up × front.
    let right = top_input.cross(front).normalized().unwrap_or(Vec3 {
        x: 1.0,
        y: 0.0,
        z: 0.0,
    });
    let top = front.cross(right).normalized().unwrap_or(top_input);

    let offset = emitter.position.sub(listener.position);
    let distance = offset.length();
    let mut volume = 1.0f32;
    let mut lpf = X3DAUDIO_DFLT_LPFFREQ;
    let mut reverb_level = 0.0f32;
    let mut emitter_angle = 0.0f32;

    if distance.is_finite() {
        // Inside `InnerRadius` the volume curve does not fall: the emitter is
        // treated as being at the edge of that sphere.
        let scaler =
            if emitter.curve_distance_scaler.is_finite() && emitter.curve_distance_scaler > 0.0 {
                emitter.curve_distance_scaler
            } else {
                1.0
            };
        let curve_distance = (distance - emitter.inner_radius.max(0.0)).max(0.0) * scaler;
        let curve = if emitter.volume_curve.is_empty() {
            &DS3D_DEFAULT_VOLUME_CURVE[..]
        } else {
            &emitter.volume_curve[..]
        };
        volume = curve_value(curve, curve_distance).clamp(0.0, 1.0);
        if !emitter.lpf_curve.is_empty() {
            lpf = X3DAUDIO_DFLT_LPFFREQ
                * curve_value(&emitter.lpf_curve, curve_distance).clamp(0.0, 1.0);
        }
        if !emitter.reverb_curve.is_empty() {
            reverb_level = curve_value(&emitter.reverb_curve, curve_distance).clamp(0.0, 1.0);
        }
        // The emitter's azimuth in listener space: 0 straight ahead, positive to
        // the right, ±PI behind.
        let local_z = offset.dot(front);
        let local_x = offset.dot(right);
        let local_y = offset.dot(top);
        emitter_angle = local_x.atan2(local_z);
        let elevation = local_y.atan2(local_x.hypot(local_z));

        if let Some(cone) = emitter.cone {
            // The direction from the emitter to the listener, against the
            // emitter's own forward axis, is what the cone shapes.
            let to_listener = listener.position.sub(emitter.position);
            let axis = emitter.front.normalized().unwrap_or(Vec3 {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            });
            let cosine = match to_listener.normalized() {
                Some(direction) => direction.dot(axis).clamp(-1.0, 1.0),
                None => 1.0,
            };
            let (cone_volume, cone_lpf, cone_reverb) = cone_gains(&cone, cosine.acos());
            volume *= cone_volume;
            lpf *= cone_lpf;
            reverb_level *= cone_reverb;
        }

        // A source above or below the listener still pans, but less hard: the
        // vertical component is not something a horizontal speaker ring can
        // express.
        volume *= elevation.cos().clamp(0.0, 1.0);
    }

    let speakers = destination_speakers(instance.channel_mask, dst_channels);
    let sources = usize::try_from(src_channels).unwrap_or(0);
    let mut matrix = vec![
        0.0f32;
        usize::try_from(dst_channels)
            .unwrap_or(0)
            .saturating_mul(sources)
    ];
    for source in 0..sources {
        // A multi-channel emitter spreads its channels around the emitter
        // position by the azimuths it supplies; a mono one has none.
        let channel_azimuth = emitter.channel_azimuths.get(source).copied().unwrap_or(0.0);
        let gains = pan_gains(emitter_angle + channel_azimuth, &speakers, flags);
        for (destination, gain) in gains.iter().enumerate() {
            let index = destination.saturating_mul(sources).saturating_add(source);
            if let Some(slot) = matrix.get_mut(index) {
                *slot = volume * *gain;
            }
        }
    }

    let speed_of_sound = if instance.speed_of_sound.is_finite() && instance.speed_of_sound > 0.0 {
        instance.speed_of_sound
    } else {
        DS3D_DEFAULT_SPEED_OF_SOUND
    };
    X3dComputation {
        matrix,
        delay_ms: if distance.is_finite() {
            1000.0 * distance / speed_of_sound
        } else {
            0.0
        },
        lpf_frequency: lpf.clamp(0.0, X3DAUDIO_DFLT_LPFFREQ),
        reverb_level,
        doppler_factor: doppler_factor(listener, emitter, speed_of_sound),
        emitter_angle,
        distance: if distance.is_finite() { distance } else { 0.0 },
        volume,
    }
}

/// The Doppler pitch ratio for `emitter` heard from `listener`.
///
/// `f' = f · c / (c + v_rel)` with `v_rel` the emitter's velocity along the
/// listener→emitter axis, positive when the emitter moves away — so an
/// approaching emitter raises the pitch. Clamped to the DS3D range, and scaled
/// by `DopplerScaler` (0, the value a zeroed struct carries, means "no
/// scaling").
fn doppler_factor(listener: &X3dListener, emitter: &X3dEmitter, speed_of_sound: f32) -> f32 {
    let axis = emitter.position.sub(listener.position);
    let Some(axis) = axis.normalized() else {
        return 1.0;
    };
    let scaler = if emitter.doppler_scaler.is_finite() && emitter.doppler_scaler > 0.0 {
        emitter.doppler_scaler
    } else {
        1.0
    };
    let relative = emitter.velocity.sub(listener.velocity).dot(axis) * scaler;
    if !relative.is_finite() {
        return 1.0;
    }
    let denominator = speed_of_sound + relative;
    if denominator <= f32::EPSILON {
        return DS3D_MAXDOPPLERFACTOR;
    }
    (speed_of_sound / denominator).clamp(DS3D_MINDOPPLERFACTOR, DS3D_MAXDOPPLERFACTOR)
}

/// Read a guest `X3DAUDIO_LISTENER`; a NULL pointer means an unset listener.
fn read_listener(ctx: &mut HandlerContext<'_>, address: u64) -> Result<X3dListener> {
    if address == 0 {
        return Ok(X3dListener::default());
    }
    // X3DAUDIO_LISTENER (x64): OrientFront@0, OrientTop@12, Position@24,
    // Velocity@36, pCone@48.
    let mut listener = X3dListener {
        front: read_vec3(&mut *ctx.engine, address)?,
        top: read_vec3(
            &mut *ctx.engine,
            checked_address(address, 12, "listener top"),
        )?,
        position: read_vec3(
            &mut *ctx.engine,
            checked_address(address, 24, "listener position"),
        )?,
        velocity: read_vec3(
            &mut *ctx.engine,
            checked_address(address, 36, "listener velocity"),
        )?,
    };
    // A listener cone would attenuate by where the emitter sits relative to the
    // listener's own facing; WIE applies the emitter's cone only.
    if listener.front.normalized().is_none() {
        listener.front = Vec3 {
            x: 0.0,
            y: 0.0,
            z: 1.0,
        };
    }
    Ok(listener)
}

/// Read a guest `X3DAUDIO_EMITTER`, including the curves and channel azimuths it
/// points at.
fn read_emitter(ctx: &mut HandlerContext<'_>, address: u64) -> Result<X3dEmitter> {
    // X3DAUDIO_EMITTER (x64): pCone@0, OrientFront@8, OrientTop@20, Position@32,
    // Velocity@44, InnerRadius@56, InnerRadiusAngle@60, ChannelCount@64,
    // ChannelRadius@68, pChannelAzimuths@72, pVolumeCurve@80, pLFECurve@88,
    // pLPFCurve@96, pReverbCurve@104, CurveDistanceScaler@112, DopplerScaler@116.
    let cone_ptr = read_u64(&mut *ctx.engine, address)?;
    let mut emitter = X3dEmitter {
        cone: read_cone(ctx, cone_ptr)?,
        front: read_vec3(
            &mut *ctx.engine,
            checked_address(address, 8, "emitter front"),
        )?,
        position: read_vec3(
            &mut *ctx.engine,
            checked_address(address, 32, "emitter position"),
        )?,
        velocity: read_vec3(
            &mut *ctx.engine,
            checked_address(address, 44, "emitter velocity"),
        )?,
        inner_radius: read_f32(
            &mut *ctx.engine,
            checked_address(address, 56, "emitter InnerRadius"),
        )?,
        channel_count: read_u32(
            &mut *ctx.engine,
            checked_address(address, 64, "emitter ChannelCount"),
        )?,
        channel_azimuths: Vec::new(),
        volume_curve: Vec::new(),
        lpf_curve: Vec::new(),
        reverb_curve: Vec::new(),
        curve_distance_scaler: read_f32(
            &mut *ctx.engine,
            checked_address(address, 112, "emitter CurveDistanceScaler"),
        )?,
        doppler_scaler: read_f32(
            &mut *ctx.engine,
            checked_address(address, 116, "emitter DopplerScaler"),
        )?,
    };
    let azimuths_ptr = read_u64(
        &mut *ctx.engine,
        checked_address(address, 72, "emitter pChannelAzimuths"),
    )?;
    if azimuths_ptr != 0 {
        let count = emitter.channel_count.min(MAX_X3D_CHANNELS);
        for index in 0..count {
            let at = checked_address(
                azimuths_ptr,
                u64::from(index).saturating_mul(4),
                "emitter channel azimuth",
            );
            emitter
                .channel_azimuths
                .push(read_f32(&mut *ctx.engine, at)?);
        }
    }
    let volume_curve_ptr = read_u64(
        &mut *ctx.engine,
        checked_address(address, 80, "emitter pVolumeCurve"),
    )?;
    emitter.volume_curve = read_curve(ctx, volume_curve_ptr)?;
    let lpf_curve_ptr = read_u64(
        &mut *ctx.engine,
        checked_address(address, 96, "emitter pLPFCurve"),
    )?;
    emitter.lpf_curve = read_curve(ctx, lpf_curve_ptr)?;
    let reverb_curve_ptr = read_u64(
        &mut *ctx.engine,
        checked_address(address, 104, "emitter pReverbCurve"),
    )?;
    emitter.reverb_curve = read_curve(ctx, reverb_curve_ptr)?;
    Ok(emitter)
}

/// Read a guest `X3DAUDIO_CONE`; NULL means the emitter has none.
fn read_cone(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<X3dCone>> {
    if address == 0 {
        return Ok(None);
    }
    // X3DAUDIO_CONE: InnerAngle@0, OuterAngle@4, InnerVolume@8, OuterLPF@12,
    // InnerLPF@16, OuterReverb@20, InnerReverb@24. There is no `OuterVolume`
    // field: outside the cone DS3D attenuates to silence.
    let mut values = [0.0f32; 7];
    for (index, slot) in values.iter_mut().enumerate() {
        let at = checked_address(
            address,
            u64::try_from(index).unwrap_or(0).saturating_mul(4),
            "X3DAUDIO_CONE",
        );
        *slot = read_f32(&mut *ctx.engine, at)?;
    }
    let [
        inner_angle,
        outer_angle,
        inner_volume,
        outer_lpf,
        inner_lpf,
        outer_reverb,
        inner_reverb,
    ] = values;
    Ok(Some(X3dCone {
        inner_angle,
        outer_angle,
        inner_volume,
        outer_volume: 0.0,
        inner_lpf,
        outer_lpf,
        inner_reverb,
        outer_reverb,
    }))
}

/// Read a guest `X3DAUDIO_DISTANCE_CURVE` and its points.
fn read_curve(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Vec<(f32, f32)>> {
    if address == 0 {
        return Ok(Vec::new());
    }
    // X3DAUDIO_DISTANCE_CURVE (x64): pPoints@0, PointCount@8. Each
    // X3DAUDIO_DISTANCE_CURVE_POINT is Distance@0, DSNF@4.
    let points_ptr = read_u64(&mut *ctx.engine, address)?;
    let count = read_u32(
        &mut *ctx.engine,
        checked_address(address, 8, "distance curve PointCount"),
    )?
    .min(MAX_CURVE_POINTS);
    if points_ptr == 0 {
        return Ok(Vec::new());
    }
    let mut points = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for index in 0..count {
        let base = checked_address(
            points_ptr,
            u64::from(index).saturating_mul(8),
            "distance curve point",
        );
        let distance = read_f32(&mut *ctx.engine, base)?;
        let value = read_f32(
            &mut *ctx.engine,
            checked_address(base, 4, "distance curve value"),
        )?;
        points.push((distance, value));
    }
    // Sorting keeps [`curve_value`]'s bracket search honest even for a guest that
    // hands its curve over unsorted.
    points.sort_by(|left, right| left.0.total_cmp(&right.0));
    Ok(points)
}

// ── guest-memory helpers ──────────────────────────────────────────────────────

/// Read one `f32` from guest memory.
fn read_f32(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<f32> {
    Ok(f32::from_bits(read_u32(engine, address)?))
}

/// Write one `f32` into guest memory.
fn write_f32(engine: &mut dyn wie_cpu::CpuEngine, address: u64, value: f32) -> Result<()> {
    write_u32(engine, address, value.to_bits())
}

/// Read one `X3DAUDIO_VECTOR` (`x`, `y`, `z` floats).
fn read_vec3(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<Vec3> {
    Ok(Vec3 {
        x: read_f32(engine, address)?,
        y: read_f32(engine, checked_address(address, 4, "X3DAUDIO_VECTOR y"))?,
        z: read_f32(engine, checked_address(address, 8, "X3DAUDIO_VECTOR z"))?,
    })
}

/// Read one `float` argument from an XMM register.
///
/// Win64 passes the first four floating-point arguments in `XMM0..XMM3` at the
/// argument index they occupy, so the `float` that is a COM method's first
/// *after* `this` is in `XMM1` — the same convention `crate::dcomp` reads
/// `IDCompositionVisual::SetOffsetX` with.
pub(crate) fn read_xmm_f32(engine: &mut dyn wie_cpu::CpuEngine, slot: usize) -> f32 {
    let raw = engine
        .snapshot_thread_context()
        .xmm
        .get(slot)
        .copied()
        .unwrap_or(0);
    let bits = u32::try_from(raw & u128::from(u32::MAX)).unwrap_or(0);
    f32::from_bits(bits)
}

/// Read a `float` that spilled to the stack (argument 4 and beyond).
fn read_stack_f32(ctx: &mut HandlerContext<'_>, index: usize) -> Result<f32> {
    let raw = arg(&mut *ctx.engine, index)?;
    Ok(f32::from_bits(
        u32::try_from(raw & 0xFFFF_FFFF).unwrap_or(0),
    ))
}

/// Read a guest `WAVEFORMATEX`, resolving `WAVE_FORMAT_EXTENSIBLE`'s SubFormat.
fn read_wave_format(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<WaveFormat> {
    // WAVEFORMATEX: wFormatTag@0, nChannels@2, nSamplesPerSec@4,
    // nAvgBytesPerSec@8, nBlockAlign@12, wBitsPerSample@14, cbSize@16.
    let mut raw = [0u8; 18];
    read_bytes(engine, address, &mut raw)?;
    let mut tag = u16::from_le_bytes([raw[0], raw[1]]);
    let channels = u16::from_le_bytes([raw[2], raw[3]]);
    let sample_rate = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let block_align = u16::from_le_bytes([raw[12], raw[13]]);
    let bits = u16::from_le_bytes([raw[14], raw[15]]);
    if tag == WAVE_FORMAT_EXTENSIBLE {
        // WAVEFORMATEXTENSIBLE continues with wValidBitsPerSample@18,
        // dwChannelMask@20, SubFormat@24 — a GUID whose first two bytes are the
        // real format tag.
        let mut sub_format = [0u8; 2];
        let at = checked_address(address, 24, "WAVEFORMATEXTENSIBLE SubFormat");
        read_bytes(engine, at, &mut sub_format)?;
        tag = u16::from_le_bytes(sub_format);
    }
    Ok(WaveFormat {
        tag,
        channels,
        sample_rate,
        block_align,
        bits,
    })
}

/// Decode `bytes` of guest PCM into interleaved `f32` samples.
///
/// `f32` (tag 3, or a 32-bit buffer the guest really filled with floats) passes
/// through, 16-bit integer scales by `1/32768`, and the other integer widths are
/// converted so a WAV in any of them still mixes.
fn decode_pcm(bytes: &[u8], format: WaveFormat) -> Vec<f32> {
    let width = format.sample_bytes();
    if format.tag == WAVE_FORMAT_IEEE_FLOAT || (format.tag == WAVE_FORMAT_PCM && width == 4) {
        return bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect();
    }
    let mut samples = Vec::with_capacity(bytes.len() / width);
    match width {
        1 => {
            for &byte in bytes {
                samples.push((f32::from(byte) - 128.0) / 128.0);
            }
        }
        3 => {
            for chunk in bytes.as_chunks::<3>().0 {
                let raw =
                    i32::from(chunk[0]) | (i32::from(chunk[1]) << 8) | (i32::from(chunk[2]) << 16);
                // Sign-extend the 24-bit sample into an i32.
                samples.push(((raw << 8) >> 8) as f32 / 8_388_608.0);
            }
        }
        4 => {
            for chunk in bytes.as_chunks::<4>().0 {
                samples.push(i32::from_le_bytes(*chunk) as f32 / 2_147_483_648.0);
            }
        }
        _ => {
            for chunk in bytes.as_chunks::<2>().0 {
                samples.push(f32::from(i16::from_le_bytes(*chunk)) / 32_768.0);
            }
        }
    }
    samples
}

/// Read a voice's `XAUDIO2_VOICE_SENDS` destination pointers.
fn read_send_list(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Vec<u64>> {
    if address == 0 {
        return Ok(Vec::new());
    }
    // XAUDIO2_VOICE_SENDS (x64): pSends@0, SendCount@8. Each
    // XAUDIO2_SEND_DESCRIPTOR is Flags@0, pOutputVoice@8 (16 bytes).
    let descriptors = read_u64(&mut *ctx.engine, address)?;
    let count = read_u32(
        &mut *ctx.engine,
        checked_address(address, 8, "XAUDIO2_VOICE_SENDS SendCount"),
    )?
    .min(u32::try_from(MAX_VOICE_SENDS).unwrap_or(0));
    if descriptors == 0 {
        return Ok(Vec::new());
    }
    let mut sends = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for index in 0..count {
        let base = checked_address(
            descriptors,
            u64::from(index).saturating_mul(16),
            "XAUDIO2_SEND_DESCRIPTOR",
        );
        sends.push(read_u64(
            &mut *ctx.engine,
            checked_address(base, 8, "pOutputVoice"),
        )?);
    }
    Ok(sends)
}

/// Read one `XAUDIO2_FILTER_PARAMETERS`.
fn read_filter_parameters(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
) -> Result<FilterParameters> {
    // XAUDIO2_FILTER_PARAMETERS: Frequency@0, OneOverQ@4, Type@8.
    Ok(FilterParameters {
        frequency: read_f32(engine, address)?,
        one_over_q: read_f32(engine, checked_address(address, 4, "OneOverQ"))?,
        kind: read_u32(engine, checked_address(address, 8, "filter type"))?,
    })
}

/// The bytes of one `XAUDIO2_FILTER_PARAMETERS`.
fn filter_parameters(filter: &FilterParameters) -> [u8; 12] {
    let mut bytes = [0u8; 12];
    put_f32(&mut bytes, 0, filter.frequency);
    put_f32(&mut bytes, 4, filter.one_over_q);
    put_u32(&mut bytes, 8, filter.kind);
    bytes
}

/// The bytes of one `XAUDIO2_VOICE_DETAILS`.
fn voice_details(voice: &VoiceRecord) -> [u8; 40] {
    let mut bytes = [0u8; 40];
    // CreationFlags@0, InputChannels@4, InputSampleRate@8, pActiveSendList@16,
    // ActiveSendCount@24, SrcChannelCount@28, SrcSampleRate@32,
    // MaxFrequencyRatio@36.
    put_u32(&mut bytes, 0, voice.creation_flags);
    put_u32(&mut bytes, 4, voice.input_channels);
    put_u32(&mut bytes, 8, voice.input_sample_rate);
    put_u32(
        &mut bytes,
        24,
        u32::try_from(voice.sends.len()).unwrap_or(0),
    );
    put_u32(&mut bytes, 28, voice.input_channels);
    put_u32(&mut bytes, 32, voice.input_sample_rate);
    put_f32(&mut bytes, 36, voice.max_frequency_ratio);
    bytes
}

/// The bytes of one `XAUDIO2_VOICE_STATE`.
fn voice_state(voice: &VoiceRecord, flags: u32) -> [u8; 24] {
    let mut bytes = [0u8; 24];
    // pCurrentBufferContext@0, BuffersQueued@8, SamplesPlayed@16.
    let context = voice.buffers.front().map_or(0, |buffer| buffer.context);
    put_u64(&mut bytes, 0, context);
    put_u32(
        &mut bytes,
        8,
        u32::try_from(voice.buffers.len()).unwrap_or(u32::MAX),
    );
    let played = if (flags & XAUDIO2_VOICE_NOSAMPLESPLAYED) != 0 {
        0
    } else {
        voice.samples_played
    };
    put_u64(&mut bytes, 16, played);
    bytes
}

/// The bytes of one `XAUDIO2_PERFORMANCE_DATA`.
fn performance_data(performance: &PerformanceData) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    // AudioCyclesSinceLastQuery@0, TotalCyclesSinceLastQuery@8,
    // MinimumCyclesPerQuantum@16, MaximumCyclesPerQuantum@20,
    // MemoryUsageInBytes@24, CurrentLatencyInSamples@28,
    // GlitchesSinceEngineStarted@32, ActiveSourceVoiceCount@36,
    // TotalSourceVoiceCount@40, ActiveSubmixVoiceCount@44,
    // ActiveResamplerCount@48, ActiveMatrixMixCount@52,
    // ActiveXmaSourceVoices@56, ActiveXmaStreams@60.
    let per_quantum =
        u32::try_from((ENGINE_QUANTUM_FRAMES as u64).saturating_mul(NOMINAL_MIX_CYCLES_PER_FRAME))
            .unwrap_or(u32::MAX);
    put_u64(&mut bytes, 0, performance.audio_cycles);
    put_u64(&mut bytes, 8, performance.total_cycles);
    put_u32(&mut bytes, 16, per_quantum);
    put_u32(&mut bytes, 20, per_quantum);
    put_u32(&mut bytes, 24, performance.memory_usage);
    put_u32(&mut bytes, 28, performance.latency_samples);
    put_u32(&mut bytes, 32, 0); // GlitchesSinceEngineStarted: nothing glitches
    put_u32(&mut bytes, 36, performance.active_source_voices);
    put_u32(&mut bytes, 40, performance.total_source_voices);
    put_u32(&mut bytes, 44, performance.active_submix_voices);
    // One resampler and one matrix mix per active voice.
    put_u32(&mut bytes, 48, performance.active_source_voices);
    put_u32(&mut bytes, 52, performance.active_source_voices);
    bytes
}

/// The bytes of one `XAUDIO2_DEVICE_DETAILS` describing WIE's endpoint.
fn device_details() -> Vec<u8> {
    // DeviceID[256]@0, DisplayName[256]@512, Role@1024,
    // OutputFormat (WAVEFORMATEXTENSIBLE)@1028.
    let mut bytes = vec![0u8; 1028 + 40];
    write_utf16(&mut bytes, 0, "{0.0.0.00000000}.{wie-default-audio}");
    write_utf16(&mut bytes, 512, "WIE Default Audio Output");
    put_u32(&mut bytes, 1024, DEVICE_ROLE_DEFAULT_MULTIMEDIA);
    bytes[1028..].copy_from_slice(&mix_format_extensible());
    bytes
}

/// `WAVEFORMATEXTENSIBLE` for WIE's 48 kHz stereo `f32` endpoint — the same
/// format `crate::audio`'s `IAudioClient::GetMixFormat` answers.
fn mix_format_extensible() -> [u8; 40] {
    let channels = u16::try_from(DEFAULT_CHANNELS).unwrap_or(2);
    let block_align = channels * 4;
    let average_bytes = ENGINE_SAMPLE_RATE.saturating_mul(u32::from(block_align));
    let mut bytes = [0u8; 40];
    put_u16(&mut bytes, 0, WAVE_FORMAT_EXTENSIBLE);
    put_u16(&mut bytes, 2, channels);
    put_u32(&mut bytes, 4, ENGINE_SAMPLE_RATE);
    put_u32(&mut bytes, 8, average_bytes);
    put_u16(&mut bytes, 12, block_align);
    put_u16(&mut bytes, 14, 32);
    put_u16(&mut bytes, 16, 22); // cbSize
    put_u16(&mut bytes, 18, 32); // wValidBitsPerSample
    put_u32(&mut bytes, 20, DEFAULT_CHANNEL_MASK);
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00AA00389B71}.
    bytes[24..].copy_from_slice(&[
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
        0x71,
    ]);
    bytes
}

/// Write `text` as a NUL-terminated UTF-16 string of 256 units starting at
/// `offset`, which is what the `XAUDIO2_DEVICE_DETAILS` name fields are.
fn write_utf16(bytes: &mut [u8], offset: usize, text: &str) {
    const FIELD_UNITS: usize = 256;
    let units: Vec<u16> = text.encode_utf16().take(FIELD_UNITS - 1).collect();
    for (index, unit) in units.iter().enumerate() {
        let at = offset.saturating_add(index.saturating_mul(2));
        if let Some(slot) = bytes.get_mut(at..at.saturating_add(2)) {
            slot.copy_from_slice(&unit.to_le_bytes());
        }
    }
}

/// How one source channel reaches one destination channel.
///
/// A guest-supplied matrix wins when it covers `src × ENGINE_CHANNELS`.
/// Otherwise XAudio2's default routing applies: a mono source is duplicated into
/// both channels, and with more than two channels they alternate — the shape
/// `IXAudio2Voice::SetOutputMatrix`'s "default matrix" documents.
fn routing_gain(matrix: &[f32], src_channels: usize, src: usize, dst: usize) -> f32 {
    if !matrix.is_empty() && matrix.len() >= src_channels.saturating_mul(ENGINE_CHANNELS) {
        let index = dst.saturating_mul(src_channels).saturating_add(src);
        return matrix.get(index).copied().unwrap_or(0.0);
    }
    match src_channels {
        0 => 0.0,
        1 => 1.0,
        2 => {
            if src == dst {
                1.0
            } else {
                0.0
            }
        }
        _ => {
            if src % ENGINE_CHANNELS == dst {
                1.0
            } else {
                0.0
            }
        }
    }
}

/// Little-endian `u16` write into a host-side struct image.
fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    if let Some(slot) = bytes.get_mut(offset..offset.saturating_add(2)) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

/// Little-endian `u32` write into a host-side struct image.
fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    if let Some(slot) = bytes.get_mut(offset..offset.saturating_add(4)) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

/// Little-endian `u64` write into a host-side struct image.
fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    if let Some(slot) = bytes.get_mut(offset..offset.saturating_add(8)) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

/// Little-endian `f32` write into a host-side struct image.
fn put_f32(bytes: &mut [u8], offset: usize, value: f32) {
    put_u32(bytes, offset, value.to_bits());
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::WinApiState;
    use crate::test_support::{test_engine, test_environment, test_state};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// Guest address of the `WAVEFORMATEX` the dispatch tests hand over.
    const FORMAT_VA: u64 = 0x3000;
    /// Guest address of the `XAUDIO2_BUFFER` the dispatch tests hand over.
    const BUFFER_VA: u64 = 0x3400;
    /// Guest address of the PCM the dispatch tests submit.
    const PCM_VA: u64 = 0x4000;

    /// Set the Win64 argument registers and the spilled stack slots for one
    /// dispatch. `rsp` is restored first, because every handler pops its own
    /// return address.
    fn set_args(engine: &mut IcedCpu, args: &[u64]) {
        let rsp = engine.read_rsp().expect("read rsp");
        engine.write_rsp(rsp).ok();
        engine.write_rcx(args.first().copied().unwrap_or(0)).ok();
        engine.write_rdx(args.get(1).copied().unwrap_or(0)).ok();
        engine.write_r8(args.get(2).copied().unwrap_or(0)).ok();
        engine.write_r9(args.get(3).copied().unwrap_or(0)).ok();
        for (index, value) in args.iter().enumerate().skip(4) {
            let slot = rsp + 0x28 + 8 * (index as u64 - 4);
            engine
                .mem_write(slot, &value.to_le_bytes())
                .expect("write stack argument");
        }
    }

    /// Put a `float` in an XMM slot, which is how a `float` argument arrives.
    fn set_xmm(engine: &mut IcedCpu, slot: usize, value: f32) {
        let mut context = engine.snapshot_thread_context();
        if let Some(cell) = context.xmm.get_mut(slot) {
            *cell = u128::from(value.to_bits());
        }
        engine.restore_thread_context(&context);
    }

    /// Dispatch one export or COM slot and return the handler's return value.
    fn dispatch(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
        let mut ctx = HandlerContext::new(engine, test_environment(), state);
        dispatch_xaudio2(&mut ctx, name)
            .expect("dispatch must succeed")
            .expect("the name must be handled")
            .return_value
    }

    /// Zero `len` guest bytes at `address` and read them back.
    fn zeroed(engine: &mut IcedCpu, address: u64, len: usize) -> Vec<u8> {
        engine
            .mem_write(address, &vec![0u8; len])
            .expect("zero guest bytes");
        let mut out = vec![0u8; len];
        engine
            .mem_read(address, &mut out)
            .expect("read guest bytes");
        out
    }

    /// Create an `IXAudio2` through the dispatcher and return its guest VA.
    fn create_engine(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        zeroed(engine, 0x2000, 8);
        set_args(engine, &[0x2000]);
        assert_eq!(dispatch(engine, state, "xaudio2create"), S_OK);
        let mut raw = [0u8; 8];
        engine.mem_read(0x2000, &mut raw).expect("read engine");
        let engine_ptr = u64::from_le_bytes(raw);
        assert_ne!(engine_ptr, 0, "XAudio2Create must hand back an engine");
        engine_ptr
    }

    /// A 16-bit stereo source voice with `samples` submitted and queued.
    fn source_voice(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        samples: &[i16],
        rate: u32,
    ) -> u64 {
        let engine_ptr = create_engine(engine, state);
        let mut format = [0u8; 18];
        put_u16(&mut format, 0, WAVE_FORMAT_PCM);
        put_u16(&mut format, 2, 2);
        put_u32(&mut format, 4, rate);
        put_u32(&mut format, 8, rate * 4);
        put_u16(&mut format, 12, 4);
        put_u16(&mut format, 14, 16);
        engine.mem_write(FORMAT_VA, &format).expect("write format");
        let mut pcm = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        engine.mem_write(PCM_VA, &pcm).expect("write PCM");
        let frames = u32::try_from(samples.len() / 2).expect("frame count");
        let mut buffer = [0u8; 48];
        put_u32(&mut buffer, 4, frames * 4);
        put_u64(&mut buffer, 8, PCM_VA);
        put_u64(&mut buffer, 40, 0xDEAD_BEEF);
        engine.mem_write(BUFFER_VA, &buffer).expect("write buffer");

        zeroed(engine, 0x2400, 8);
        // MaxFrequencyRatio is argument 4, so it is a stack `float`.
        set_args(
            engine,
            &[
                engine_ptr,
                0x2400,
                FORMAT_VA,
                0,
                u64::from(XAUDIO2_DEFAULT_FREQ_RATIO.to_bits()),
                0,
                0,
                0,
            ],
        );
        assert_eq!(
            dispatch(engine, state, "IXAudio2::Slot08"),
            S_OK,
            "CreateSourceVoice"
        );
        let mut raw = [0u8; 8];
        engine.mem_read(0x2400, &mut raw).expect("read voice");
        let voice = u64::from_le_bytes(raw);
        assert_ne!(voice, 0, "CreateSourceVoice must hand back a voice");
        set_args(engine, &[voice, BUFFER_VA, 0]);
        assert_eq!(
            dispatch(engine, state, "IXAudio2SourceVoice::Slot21"),
            S_OK,
            "SubmitSourceBuffer"
        );
        voice
    }

    /// A source voice record with one buffer of `pcm` queued.
    fn voice_with_buffer(pcm: Vec<f32>, channels: u32, rate: u32) -> VoiceRecord {
        let frames = u64::try_from(pcm.len()).expect("len") / u64::from(channels);
        let mut voice = VoiceRecord::new(1, VoiceKind::Source, channels, rate, 0);
        voice.playing = true;
        voice.buffers.push_back(SourceBuffer {
            pcm,
            frames,
            channels,
            context: 0,
            play_begin: 0,
            loop_begin: 0,
            loop_length: 0,
            loop_count: 0,
            loops_done: 0,
            position: 0.0,
        });
        voice
    }

    #[test]
    fn a_mono_source_reaches_both_output_channels() {
        let mut state = XAudio2State::default();
        state.voices.insert(
            0x1000,
            voice_with_buffer(vec![0.5, -0.5], 1, ENGINE_SAMPLE_RATE),
        );
        let block = state.mix_block(2);
        assert_eq!(block.len(), 4);
        assert!((block[0] - 0.5).abs() < 1e-6, "{block:?}");
        assert!((block[1] - 0.5).abs() < 1e-6, "{block:?}");
        assert!((block[2] + 0.5).abs() < 1e-6, "{block:?}");
        assert!((block[3] + 0.5).abs() < 1e-6, "{block:?}");
    }

    #[test]
    fn a_stereo_source_keeps_its_channels_and_applies_volume() {
        let mut state = XAudio2State::default();
        let mut voice = voice_with_buffer(vec![1.0, -1.0, 0.0, 0.0], 2, ENGINE_SAMPLE_RATE);
        voice.volume = 0.5;
        state.voices.insert(0x1000, voice);
        let block = state.mix_block(2);
        assert!((block[0] - 0.5).abs() < 1e-6, "{block:?}");
        assert!((block[1] + 0.5).abs() < 1e-6, "{block:?}");
        assert!(block[2].abs() < 1e-6, "{block:?}");
    }

    #[test]
    fn a_channel_volume_scales_one_input_channel() {
        let mut state = XAudio2State::default();
        let mut voice = voice_with_buffer(vec![1.0, 1.0], 2, ENGINE_SAMPLE_RATE);
        voice.channel_volumes = vec![1.0, 0.25];
        state.voices.insert(0x1000, voice);
        let block = state.mix_block(1);
        assert!((block[0] - 1.0).abs() < 1e-6, "{block:?}");
        assert!((block[1] - 0.25).abs() < 1e-6, "{block:?}");
    }

    #[test]
    fn an_output_matrix_replaces_the_default_routing() {
        let mut state = XAudio2State::default();
        let mut voice = voice_with_buffer(vec![0.75], 1, ENGINE_SAMPLE_RATE);
        // Mono into the right channel only.
        voice.output_matrix = vec![0.0, 1.0];
        state.voices.insert(0x1000, voice);
        let block = state.mix_block(1);
        assert!(block[0].abs() < 1e-6, "{block:?}");
        assert!((block[1] - 0.75).abs() < 1e-6, "{block:?}");
    }

    #[test]
    fn a_finished_buffer_is_retired_and_the_voice_stops() {
        let mut state = XAudio2State::default();
        let mut voice = voice_with_buffer(vec![0.1, 0.1, 0.2, 0.2], 2, ENGINE_SAMPLE_RATE);
        if let Some(buffer) = voice.buffers.front_mut() {
            buffer.context = 7;
        }
        state.voices.insert(0x1000, voice);
        let block = state.mix_block(4);
        assert!((block[0] - 0.1).abs() < 1e-6, "{block:?}");
        assert!(
            block[4].abs() < 1e-6,
            "past the buffer it is silence: {block:?}"
        );
        let voice = state.voices.get(&0x1000).expect("voice survives");
        assert!(voice.buffers.is_empty(), "the buffer must be retired");
        assert!(!voice.playing, "an exhausted source voice stops");
        assert_eq!(voice.samples_played, 2, "two source frames were played");
    }

    #[test]
    fn an_infinite_loop_keeps_the_buffer_alive() {
        let mut state = XAudio2State::default();
        let mut voice = voice_with_buffer(vec![0.5, 0.25], 1, ENGINE_SAMPLE_RATE);
        if let Some(buffer) = voice.buffers.front_mut() {
            buffer.loop_length = 2;
            buffer.loop_count = XAUDIO2_LOOP_INFINITE;
        }
        state.voices.insert(0x1000, voice);
        let block = state.mix_block(6);
        assert!((block[0] - 0.5).abs() < 1e-6, "{block:?}");
        assert!((block[2] - 0.25).abs() < 1e-6, "{block:?}");
        assert!((block[4] - 0.5).abs() < 1e-6, "{block:?}");
        assert!((block[10] - 0.25).abs() < 1e-6, "{block:?}");
        let voice = state.voices.get(&0x1000).expect("voice survives");
        assert!(voice.playing);
        assert_eq!(voice.buffers.len(), 1, "the looping buffer stays queued");
        assert_eq!(voice.samples_played, 6);
    }

    #[test]
    fn a_24_khz_source_is_resampled_to_the_48_khz_bus() {
        let mut state = XAudio2State::default();
        state.voices.insert(
            0x1000,
            voice_with_buffer(vec![0.0, 1.0, 0.0, 1.0], 1, ENGINE_SAMPLE_RATE / 2),
        );
        let block = state.mix_block(8);
        // Half the rate means one source frame per two output frames, with the
        // midpoint interpolated.
        assert!(block[0].abs() < 1e-6, "{block:?}");
        assert!((block[2] - 0.5).abs() < 1e-6, "{block:?}");
        assert!((block[4] - 1.0).abs() < 1e-6, "{block:?}");
        assert!((block[6] - 0.5).abs() < 1e-6, "{block:?}");
    }

    #[test]
    fn a_frequency_ratio_speeds_the_source_up() {
        let mut state = XAudio2State::default();
        let mut voice = voice_with_buffer(vec![0.0, 0.25, 0.5, 0.75], 1, ENGINE_SAMPLE_RATE);
        voice.frequency_ratio = 2.0;
        state.voices.insert(0x1000, voice);
        let block = state.mix_block(4);
        assert!(block[0].abs() < 1e-6, "{block:?}");
        assert!((block[2] - 0.5).abs() < 1e-6, "{block:?}");
    }

    #[test]
    fn the_mastering_voice_volume_scales_the_mix() {
        let mut state = XAudio2State::default();
        let mut master = VoiceRecord::new(1, VoiceKind::Mastering, 2, ENGINE_SAMPLE_RATE, 0);
        master.volume = 0.25;
        state.voices.insert(0x0800, master);
        state
            .voices
            .insert(0x1000, voice_with_buffer(vec![1.0], 1, ENGINE_SAMPLE_RATE));
        let block = state.mix_block(1);
        assert!((block[0] - 0.25).abs() < 1e-6, "{block:?}");
    }

    #[test]
    fn a_stopped_voice_contributes_nothing() {
        let mut state = XAudio2State::default();
        let mut voice = voice_with_buffer(vec![1.0, 1.0], 1, ENGINE_SAMPLE_RATE);
        voice.playing = false;
        state.voices.insert(0x1000, voice);
        let block = state.mix_block(2);
        assert!(block.iter().all(|sample| *sample == 0.0), "{block:?}");
    }

    #[test]
    fn decode_pcm_handles_16_bit_integer_and_32_bit_float() {
        let int_format = WaveFormat {
            tag: WAVE_FORMAT_PCM,
            channels: 1,
            sample_rate: ENGINE_SAMPLE_RATE,
            block_align: 2,
            bits: 16,
        };
        let decoded = decode_pcm(&[0x00, 0x40, 0x00, 0xC0], int_format);
        assert_eq!(decoded.len(), 2);
        assert!((decoded[0] - 0.5).abs() < 1e-6, "{decoded:?}");
        assert!((decoded[1] + 0.5).abs() < 1e-6, "{decoded:?}");

        let float_format = WaveFormat {
            tag: WAVE_FORMAT_IEEE_FLOAT,
            channels: 1,
            sample_rate: ENGINE_SAMPLE_RATE,
            block_align: 4,
            bits: 32,
        };
        let raw: Vec<u8> = [0.25f32, -0.75]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        let decoded = decode_pcm(&raw, float_format);
        assert_eq!(decoded.len(), 2);
        assert!((decoded[0] - 0.25).abs() < 1e-6, "{decoded:?}");
        assert!((decoded[1] + 0.75).abs() < 1e-6, "{decoded:?}");
    }

    #[test]
    fn the_wave_format_reader_resolves_extensible_sub_formats() {
        let mut engine = test_engine();
        let mut raw = [0u8; 40];
        put_u16(&mut raw, 0, WAVE_FORMAT_EXTENSIBLE);
        put_u16(&mut raw, 2, 2);
        put_u32(&mut raw, 4, ENGINE_SAMPLE_RATE);
        put_u16(&mut raw, 12, 8);
        put_u16(&mut raw, 14, 32);
        raw[24..26].copy_from_slice(&WAVE_FORMAT_IEEE_FLOAT.to_le_bytes());
        engine.mem_write(FORMAT_VA, &raw).expect("write format");
        let format = read_wave_format(&mut engine, FORMAT_VA).expect("read format");
        assert_eq!(format.tag, WAVE_FORMAT_IEEE_FLOAT);
        assert_eq!(format.channels, 2);
        assert_eq!(format.sample_rate, ENGINE_SAMPLE_RATE);
        assert_eq!(format.block_align, 8);
        assert_eq!(format.sample_bytes(), 4);
    }

    #[test]
    fn a_buffer_walks_its_loop_region_and_then_ends() {
        let mut buffer = SourceBuffer {
            pcm: vec![0.0; 12],
            frames: 4,
            channels: 1,
            context: 0,
            play_begin: 0,
            loop_begin: 1,
            loop_length: 2,
            loop_count: XAUDIO2_LOOP_INFINITE,
            loops_done: 0,
            position: 0.0,
        };
        buffer.advance(1.0);
        assert_eq!(buffer.position, 1.0);
        buffer.advance(1.0);
        assert_eq!(buffer.position, 2.0);
        buffer.advance(1.0);
        assert_eq!(buffer.position, 1.0, "position 3 is the loop end");
        assert!(!buffer.finished());
        // With one repeat left, the second pass through is the last.
        buffer.loop_count = 1;
        buffer.loops_done = 0;
        buffer.position = 2.0;
        buffer.advance(1.0);
        assert_eq!(buffer.position, 1.0);
        assert_eq!(buffer.loops_done, 1);
        buffer.advance(2.0);
        assert_eq!(buffer.position, 3.0);
        assert!(
            !buffer.finished(),
            "no repeats left, but the tail still plays"
        );
        buffer.advance(1.0);
        assert!(buffer.finished());
    }

    #[test]
    fn routing_gain_defaults_match_xaudio2_routing() {
        // Mono is duplicated; stereo is an identity; 5.1 alternates.
        assert_eq!(routing_gain(&[], 1, 0, 0), 1.0);
        assert_eq!(routing_gain(&[], 1, 0, 1), 1.0);
        assert_eq!(routing_gain(&[], 2, 0, 0), 1.0);
        assert_eq!(routing_gain(&[], 2, 0, 1), 0.0);
        assert_eq!(routing_gain(&[], 6, 2, 0), 1.0);
        assert_eq!(routing_gain(&[], 6, 3, 1), 1.0);
        // A guest matrix wins.
        assert_eq!(routing_gain(&[0.25, 0.75], 1, 0, 1), 0.75);
    }

    #[test]
    fn the_export_census_lists_every_export() {
        assert_eq!(
            EXPORTS,
            &[
                "createaudioreverb",
                "createaudiovolumemeter",
                "createfx",
                "x3daudiocalculate",
                "x3daudioinitialize",
                "xaudio2create",
                "xaudio2createwithversioninfo",
            ]
        );
    }

    #[test]
    fn an_unknown_name_is_not_claimed() {
        let mut engine = test_engine();
        let mut state = test_state();
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        assert!(
            dispatch_xaudio2(&mut ctx, "ID3D11Device::Slot03")
                .expect("dispatch")
                .is_none()
        );
        assert!(
            dispatch_xaudio2(&mut ctx, "NoSuchExport")
                .expect("dispatch")
                .is_none()
        );
    }

    #[test]
    fn xaudio2create_hands_back_an_engine_that_counts_references() {
        let mut engine = test_engine();
        let mut state = test_state();
        let engine_ptr = create_engine(&mut engine, &mut state);

        set_args(&mut engine, &[engine_ptr]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot01"),
            2,
            "AddRef returns the new count"
        );
        set_args(&mut engine, &[engine_ptr]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot02"),
            1,
            "Release returns the count left"
        );
        set_args(&mut engine, &[engine_ptr]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot02"),
            0,
            "the last Release destroys the engine"
        );
        assert!(state.xaudio2().engines.is_empty());
    }

    #[test]
    fn releasing_the_engine_takes_its_voices_with_it() {
        let mut engine = test_engine();
        let mut state = test_state();
        let voice = source_voice(&mut engine, &mut state, &[1_000, 1_000], 48_000);
        let engine_ptr = *state
            .xaudio2()
            .engines
            .keys()
            .next()
            .expect("one engine exists");
        assert!(state.xaudio2().voices.contains_key(&voice));

        set_args(&mut engine, &[engine_ptr]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot02"),
            0,
            "Release"
        );
        assert!(
            !state.xaudio2().voices.contains_key(&voice),
            "an engine's voices die with it"
        );
    }

    #[test]
    fn a_source_voice_submitted_through_the_dispatcher_mixes_its_pcm() {
        let mut engine = test_engine();
        let mut state = test_state();
        let voice = source_voice(
            &mut engine,
            &mut state,
            &[16_384, 16_384, -16_384, -16_384],
            ENGINE_SAMPLE_RATE,
        );
        set_args(&mut engine, &[voice, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot19"),
            S_OK,
            "Start"
        );
        let block = state.xaudio2().mix_block(2);
        assert!((block[0] - 0.5).abs() < 1e-3, "{block:?}");
        assert!((block[1] - 0.5).abs() < 1e-3, "{block:?}");
        assert!((block[2] + 0.5).abs() < 1e-3, "{block:?}");
    }

    #[test]
    fn a_started_voice_plays_through_the_host_sink() {
        let mut engine = test_engine();
        let mut state = test_state();
        let voice = source_voice(
            &mut engine,
            &mut state,
            &[16_384, 16_384, -16_384, -16_384],
            ENGINE_SAMPLE_RATE,
        );
        set_args(&mut engine, &[voice, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot19"),
            S_OK,
            "Start"
        );
        let engine_ptr = *state
            .xaudio2()
            .engines
            .keys()
            .next()
            .expect("one engine exists");
        // CommitChanges is an engine poll, so it mixes and plays a quantum.
        set_args(&mut engine, &[engine_ptr, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot13"),
            S_OK,
            "CommitChanges"
        );
        let captured = state.audio().sink().drain_capture();
        assert_eq!(
            captured.len(),
            ENGINE_QUANTUM_FRAMES * ENGINE_CHANNELS,
            "one quantum reached the sink"
        );
        assert!((captured[0] - 0.5).abs() < 1e-3, "{:?}", &captured[..4]);
        assert!((captured[1] - 0.5).abs() < 1e-3, "{:?}", &captured[..4]);
        assert!((captured[2] + 0.5).abs() < 1e-3, "{:?}", &captured[..4]);
    }

    #[test]
    fn get_state_reports_the_queued_buffer_and_its_context() {
        let mut engine = test_engine();
        let mut state = test_state();
        let voice = source_voice(
            &mut engine,
            &mut state,
            &[1_000, 1_000, 2_000, 2_000],
            48_000,
        );
        engine.mem_write(0x2800, &[0u8; 24]).expect("zero state");
        set_args(&mut engine, &[voice, 0x2800, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot25"),
            S_OK,
            "GetState"
        );
        let mut raw = [0u8; 24];
        engine.mem_read(0x2800, &mut raw).expect("read state");
        let mut context = [0u8; 8];
        context.copy_from_slice(&raw[0..8]);
        assert_eq!(
            u64::from_le_bytes(context),
            0xDEAD_BEEF,
            "pCurrentBufferContext is the submitted buffer's context"
        );
        let mut queued = [0u8; 4];
        queued.copy_from_slice(&raw[8..12]);
        assert_eq!(
            u32::from_le_bytes(queued),
            1,
            "one buffer stays queued while it plays"
        );
    }

    #[test]
    fn volume_and_frequency_ratio_round_trip_through_the_dispatcher() {
        let mut engine = test_engine();
        let mut state = test_state();
        let voice = source_voice(&mut engine, &mut state, &[1_000, 1_000], 48_000);

        set_xmm(&mut engine, 1, 0.5);
        set_args(&mut engine, &[voice, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot12"),
            S_OK,
            "SetVolume"
        );
        zeroed(&mut engine, 0x2A00, 4);
        set_args(&mut engine, &[voice, 0x2A00]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot13"),
            S_OK,
            "GetVolume"
        );
        let mut raw = [0u8; 4];
        engine.mem_read(0x2A00, &mut raw).expect("read volume");
        assert!((f32::from_le_bytes(raw) - 0.5).abs() < 1e-6);

        set_xmm(&mut engine, 1, 1.5);
        set_args(&mut engine, &[voice, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot26"),
            S_OK,
            "SetFrequencyRatio"
        );
        zeroed(&mut engine, 0x2A04, 4);
        set_args(&mut engine, &[voice, 0x2A04]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot27"),
            S_OK,
            "GetFrequencyRatio"
        );
        engine.mem_read(0x2A04, &mut raw).expect("read ratio");
        assert!((f32::from_le_bytes(raw) - 1.5).abs() < 1e-6);
    }

    #[test]
    fn a_frequency_ratio_above_the_voice_ceiling_is_clamped() {
        let mut engine = test_engine();
        let mut state = test_state();
        let voice = source_voice(&mut engine, &mut state, &[1_000, 1_000], 48_000);
        // The voice was created with MaxFrequencyRatio = XAUDIO2_DEFAULT_FREQ_RATIO.
        set_xmm(&mut engine, 1, 64.0);
        set_args(&mut engine, &[voice, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot26"),
            S_OK
        );
        let ratio = state
            .xaudio2()
            .voices
            .get(&voice)
            .map(|voice| voice.frequency_ratio);
        assert_eq!(ratio, Some(XAUDIO2_DEFAULT_FREQ_RATIO));
    }

    #[test]
    fn the_mastering_voice_reports_its_channel_mask_and_details() {
        let mut engine = test_engine();
        let mut state = test_state();
        let engine_ptr = create_engine(&mut engine, &mut state);
        zeroed(&mut engine, 0x2400, 8);
        set_args(&mut engine, &[engine_ptr, 0x2400, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot10"),
            S_OK,
            "CreateMasteringVoice"
        );
        let mut raw = [0u8; 8];
        engine.mem_read(0x2400, &mut raw).expect("read voice");
        let voice = u64::from_le_bytes(raw);
        assert_ne!(voice, 0);

        zeroed(&mut engine, 0x2A00, 4);
        set_args(&mut engine, &[voice, 0x2A00]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2MasteringVoice::Slot19"),
            S_OK,
            "GetChannelMask"
        );
        let mut mask = [0u8; 4];
        engine.mem_read(0x2A00, &mut mask).expect("read mask");
        assert_eq!(u32::from_le_bytes(mask), DEFAULT_CHANNEL_MASK);

        zeroed(&mut engine, 0x2A10, 40);
        set_args(&mut engine, &[voice, 0x2A10]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2MasteringVoice::Slot00"),
            S_OK,
            "GetVoiceDetails"
        );
        let mut details = [0u8; 40];
        engine.mem_read(0x2A10, &mut details).expect("read details");
        let mut channels = [0u8; 4];
        channels.copy_from_slice(&details[4..8]);
        assert_eq!(u32::from_le_bytes(channels), DEFAULT_CHANNELS);
        let mut rate = [0u8; 4];
        rate.copy_from_slice(&details[8..12]);
        assert_eq!(u32::from_le_bytes(rate), ENGINE_SAMPLE_RATE);
    }

    #[test]
    fn get_device_details_describes_wie_endpoint() {
        let mut engine = test_engine();
        let mut state = test_state();
        let engine_ptr = create_engine(&mut engine, &mut state);
        zeroed(&mut engine, 0x2C00, 1068);
        set_args(&mut engine, &[engine_ptr, 0, 0x2C00]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot04"),
            S_OK,
            "GetDeviceDetails"
        );
        let mut details = vec![0u8; 1068];
        engine.mem_read(0x2C00, &mut details).expect("read details");
        // DisplayName[256] starts at 512; its first unit is 'W'.
        assert_eq!(&details[512..514], &u16::from(b'W').to_le_bytes());
        // Role@1024 is the default multimedia role.
        let mut role = [0u8; 4];
        role.copy_from_slice(&details[1024..1028]);
        assert_eq!(u32::from_le_bytes(role), DEVICE_ROLE_DEFAULT_MULTIMEDIA);
        // OutputFormat@1028 is the 48 kHz stereo f32 mix format.
        let mut tag = [0u8; 2];
        tag.copy_from_slice(&details[1028..1030]);
        assert_eq!(u16::from_le_bytes(tag), WAVE_FORMAT_EXTENSIBLE);

        // A second device index is not something WIE has.
        set_args(&mut engine, &[engine_ptr, 1, 0x2C00]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot04"),
            XAUDIO2_E_INVALID_CALL
        );
    }

    #[test]
    fn performance_data_reports_the_mixing_that_happened() {
        let mut engine = test_engine();
        let mut state = test_state();
        // 1000 stereo frames is longer than one quantum, so the voice is still
        // playing when the counters are read.
        let samples = vec![1_000i16; 2_000];
        let voice = source_voice(&mut engine, &mut state, &samples, 48_000);
        let engine_ptr = *state
            .xaudio2()
            .engines
            .keys()
            .next()
            .expect("one engine exists");
        if let Some(record) = state.xaudio2().voices.get_mut(&voice) {
            record.playing = true;
        }
        drop(state.xaudio2().mix_block(ENGINE_QUANTUM_FRAMES));

        zeroed(&mut engine, 0x2E00, 64);
        set_args(&mut engine, &[engine_ptr, 0x2E00]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot14"),
            S_OK,
            "GetPerformanceData"
        );
        let mut data = [0u8; 64];
        engine
            .mem_read(0x2E00, &mut data)
            .expect("read performance");
        let mut cycles = [0u8; 8];
        cycles.copy_from_slice(&data[0..8]);
        assert!(u64::from_le_bytes(cycles) > 0, "mixing work is reported");
        let mut active = [0u8; 4];
        active.copy_from_slice(&data[36..40]);
        assert_eq!(u32::from_le_bytes(active), 1, "one active source voice");
        let mut total = [0u8; 4];
        total.copy_from_slice(&data[40..44]);
        assert_eq!(u32::from_le_bytes(total), 1, "one source voice exists");
        let mut memory = [0u8; 4];
        memory.copy_from_slice(&data[24..28]);
        assert!(
            u32::from_le_bytes(memory) > 0,
            "queued PCM is accounted for"
        );

        // The second query has no new mixing to report.
        zeroed(&mut engine, 0x2E00, 64);
        set_args(&mut engine, &[engine_ptr, 0x2E00]);
        assert_eq!(dispatch(&mut engine, &mut state, "IXAudio2::Slot14"), S_OK);
        engine
            .mem_read(0x2E00, &mut data)
            .expect("read performance");
        cycles.copy_from_slice(&data[0..8]);
        assert_eq!(
            u64::from_le_bytes(cycles) / NOMINAL_MIX_CYCLES_PER_FRAME,
            ENGINE_QUANTUM_FRAMES as u64,
            "only the quantum this query itself mixed is new"
        );
    }

    #[test]
    fn destroying_a_voice_removes_its_record() {
        let mut engine = test_engine();
        let mut state = test_state();
        let voice = source_voice(&mut engine, &mut state, &[1_000, 1_000], 48_000);
        assert!(state.xaudio2().voices.contains_key(&voice));
        set_args(&mut engine, &[voice]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot18"),
            S_OK,
            "DestroyVoice"
        );
        assert!(!state.xaudio2().voices.contains_key(&voice));
        zeroed(&mut engine, 0x2800, 24);
        set_args(&mut engine, &[voice, 0x2800, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2SourceVoice::Slot25"),
            XAUDIO2_E_INVALID_CALL,
            "a destroyed voice is gone"
        );
    }

    #[test]
    fn create_audio_reverb_hands_back_an_iunknown_that_survives_one_release() {
        let mut engine = test_engine();
        let mut state = test_state();
        zeroed(&mut engine, 0x2000, 8);
        set_args(&mut engine, &[0x2000]);
        assert_eq!(dispatch(&mut engine, &mut state, "createaudioreverb"), S_OK);
        let mut raw = [0u8; 8];
        engine.mem_read(0x2000, &mut raw).expect("read apo");
        let apo = u64::from_le_bytes(raw);
        assert_ne!(apo, 0);

        set_args(&mut engine, &[apo]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot01"),
            2,
            "AddRef on the APO"
        );
        assert!(
            state.xaudio2().apos.contains_key(&apo),
            "the APO is not the engine, despite the shared prefix"
        );
        set_args(&mut engine, &[apo]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot02"),
            1,
            "Release on the APO"
        );
        set_args(&mut engine, &[apo]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IXAudio2::Slot02"),
            0,
            "the last Release destroys the APO"
        );
        assert!(state.xaudio2().apos.is_empty());
    }

    #[test]
    fn create_fx_records_the_clsid_it_was_asked_for() {
        let mut engine = test_engine();
        let mut state = test_state();
        // A made-up CLSID: CreateFX records it and says so through its kind.
        let clsid = [0x11u8; 16];
        engine.mem_write(0x2200, &clsid).expect("write clsid");
        zeroed(&mut engine, 0x2000, 8);
        set_args(&mut engine, &[0x2200, 0x2000, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "createfx"), S_OK);
        let mut raw = [0u8; 8];
        engine.mem_read(0x2000, &mut raw).expect("read apo");
        let apo = u64::from_le_bytes(raw);
        let kind = state.xaudio2().apos.get(&apo).map(|record| record.kind);
        assert_eq!(kind, Some(ApoKind::Fx(clsid)));
    }

    #[test]
    fn the_handle_round_trips_through_initialize_and_parse() {
        let instance = X3dInstance {
            channel_mask: 0x3F,
            speed_of_sound: 343.5,
        };
        let handle = x3d_handle(instance);
        assert_eq!(handle.len(), X3DAUDIO_HANDLE_BYTES);
        let parsed = parse_x3d_handle(&handle).expect("WIE's own handle parses");
        assert_eq!(parsed.channel_mask, 0x3F);
        assert!((parsed.speed_of_sound - 343.5).abs() < 1e-4);
        // A buffer WIE never wrote is not a handle.
        assert!(parse_x3d_handle(&[0u8; X3DAUDIO_HANDLE_BYTES]).is_none());
        // Nor is a truncated one.
        assert!(parse_x3d_handle(&handle[..16]).is_none());
    }

    #[test]
    fn distance_attenuation_follows_the_default_curve() {
        let listener = X3dListener::default();
        let near = X3dEmitter {
            position: Vec3 {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            },
            ..X3dEmitter::default()
        };
        let far = X3dEmitter {
            position: Vec3 {
                x: 0.0,
                y: 0.0,
                z: 16.0,
            },
            ..X3dEmitter::default()
        };
        let instance = X3dInstance {
            channel_mask: DEFAULT_CHANNEL_MASK,
            speed_of_sound: DS3D_DEFAULT_SPEED_OF_SOUND,
        };
        let near_result = compute_x3d(&listener, &near, instance, 0, 1, 2);
        let far_result = compute_x3d(&listener, &far, instance, 0, 1, 2);
        assert!(
            near_result.volume > far_result.volume,
            "{} must exceed {}",
            near_result.volume,
            far_result.volume
        );
        assert!(
            (far_result.volume - 0.0287).abs() < 0.01,
            "the DS3D curve puts 16 m at 0.0287, got {}",
            far_result.volume
        );
        // 16 m at 343.5 m/s is 46.6 ms of delay.
        assert!(
            (far_result.delay_ms - 46.6).abs() < 1.0,
            "delay {}",
            far_result.delay_ms
        );
    }

    #[test]
    fn an_emitter_to_the_right_pans_right() {
        let listener = X3dListener::default();
        let emitter = X3dEmitter {
            position: Vec3 {
                x: 2.0,
                y: 0.0,
                z: 1.0,
            },
            ..X3dEmitter::default()
        };
        let instance = X3dInstance {
            channel_mask: DEFAULT_CHANNEL_MASK,
            speed_of_sound: DS3D_DEFAULT_SPEED_OF_SOUND,
        };
        let result = compute_x3d(&listener, &emitter, instance, 0, 1, 2);
        // Destination-major: [left, right].
        assert!(
            result.matrix[1] > result.matrix[0] * 1.5,
            "right must dominate left: {:?}",
            result.matrix
        );
        assert!(
            result.emitter_angle > 0.0,
            "an emitter on +X has a positive azimuth: {}",
            result.emitter_angle
        );
        let power = result.matrix[0] * result.matrix[0] + result.matrix[1] * result.matrix[1];
        assert!(
            (power - result.volume * result.volume).abs() < 1e-3,
            "equal power: {power} vs volume {}",
            result.volume
        );
    }

    #[test]
    fn a_front_centre_emitter_splits_evenly() {
        let listener = X3dListener::default();
        let emitter = X3dEmitter {
            position: Vec3 {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            },
            ..X3dEmitter::default()
        };
        let instance = X3dInstance {
            channel_mask: DEFAULT_CHANNEL_MASK,
            speed_of_sound: DS3D_DEFAULT_SPEED_OF_SOUND,
        };
        let result = compute_x3d(&listener, &emitter, instance, 0, 1, 2);
        assert!(
            (result.matrix[0] - result.matrix[1]).abs() < 1e-5,
            "{:?}",
            result.matrix
        );
        let normalized = result.matrix[0] / result.volume;
        assert!(
            (normalized - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3,
            "front centre is -3 dB on both channels: {normalized}"
        );
    }

    #[test]
    fn doppler_rises_for_an_approaching_emitter_and_falls_for_a_receding_one() {
        let listener = X3dListener::default();
        let approaching = X3dEmitter {
            position: Vec3 {
                x: 0.0,
                y: 0.0,
                z: 10.0,
            },
            velocity: Vec3 {
                x: 0.0,
                y: 0.0,
                z: -20.0,
            },
            ..X3dEmitter::default()
        };
        let receding = X3dEmitter {
            velocity: Vec3 {
                x: 0.0,
                y: 0.0,
                z: 20.0,
            },
            ..approaching.clone()
        };
        let speed = DS3D_DEFAULT_SPEED_OF_SOUND;
        let up = doppler_factor(&listener, &approaching, speed);
        let down = doppler_factor(&listener, &receding, speed);
        assert!(up > 1.0, "approaching pitch ratio {up}");
        assert!(down < 1.0, "receding pitch ratio {down}");
        assert!((up * down - 1.0).abs() < 1e-2, "{up} x {down}");
        // A stationary emitter has no shift at all.
        let still = doppler_factor(&listener, &X3dEmitter::default(), speed);
        assert!((still - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_cone_attenuates_behind_the_emitter() {
        let listener = X3dListener::default();
        let cone = X3dCone {
            inner_angle: 0.5,
            outer_angle: 2.0,
            inner_volume: 1.0,
            outer_volume: 0.0,
            inner_lpf: 1.0,
            outer_lpf: 0.5,
            inner_reverb: 1.0,
            outer_reverb: 0.0,
        };
        // Facing the listener: inside the inner cone, so full volume.
        let in_front = X3dEmitter {
            cone: Some(cone),
            position: Vec3 {
                x: 0.0,
                y: 0.0,
                z: -5.0,
            },
            front: Vec3 {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            },
            ..X3dEmitter::default()
        };
        let behind = X3dEmitter {
            position: Vec3 {
                x: 0.0,
                y: 0.0,
                z: 5.0,
            },
            ..in_front.clone()
        };
        let instance = X3dInstance {
            channel_mask: DEFAULT_CHANNEL_MASK,
            speed_of_sound: DS3D_DEFAULT_SPEED_OF_SOUND,
        };
        let front = compute_x3d(&listener, &in_front, instance, 0, 1, 2);
        let back = compute_x3d(&listener, &behind, instance, 0, 1, 2);
        assert!(
            front.volume > back.volume * 2.0,
            "a cone must quieten the back: {} vs {}",
            front.volume,
            back.volume
        );
    }

    #[test]
    fn a_custom_volume_curve_overrides_the_default() {
        let curve = [(0.0f32, 1.0f32), (10.0, 0.0)];
        assert!((curve_value(&curve, 0.0) - 1.0).abs() < 1e-6);
        assert!((curve_value(&curve, 5.0) - 0.5).abs() < 1e-6);
        assert!(curve_value(&curve, 100.0).abs() < 1e-6);
        // The DS3D curve's own points are reproduced exactly.
        assert!((curve_value(&DS3D_DEFAULT_VOLUME_CURVE, 2.0) - 0.4079).abs() < 1e-3);
        assert!(
            curve_value(&[], 1.0).abs() < 1e-6,
            "an empty curve is silence"
        );
    }

    #[test]
    fn the_destination_speaker_table_follows_the_channel_mask() {
        let stereo = destination_speakers(DEFAULT_CHANNEL_MASK, 2);
        assert_eq!(stereo.len(), 2);
        assert!((stereo[0].azimuth - (-30.0f32).to_radians()).abs() < 1e-6);
        assert!((stereo[1].azimuth - 30.0f32.to_radians()).abs() < 1e-6);

        let five_point_one = destination_speakers(0x3F, 6);
        assert_eq!(five_point_one.len(), 6);
        assert!(five_point_one[3].is_lfe, "channel 4 of 5.1 is the LFE");

        // A mask with fewer speakers than the guest claims still covers every
        // channel it asked for.
        let padded = destination_speakers(DEFAULT_CHANNEL_MASK, 4);
        assert_eq!(padded.len(), 4);
    }

    #[test]
    fn the_lfe_is_silent_unless_redirected() {
        let speakers = destination_speakers(0x3F, 6);
        let plain = pan_gains(0.0, &speakers, 0);
        assert!(plain[3].abs() < 1e-6, "LFE unless redirected: {plain:?}");
        let redirected = pan_gains(0.0, &speakers, X3DAUDIO_CALCULATE_REDIRECT_TO_LFE);
        assert!(redirected[3] > 0.0, "redirected LFE: {redirected:?}");
        let zeroed_centre = pan_gains(0.0, &speakers, X3DAUDIO_CALCULATE_ZEROCENTER);
        assert!(
            zeroed_centre[2].abs() < 1e-6,
            "ZEROCENTER leaves the front centre empty: {zeroed_centre:?}"
        );
    }

    #[test]
    fn x3daudio_calculate_fills_a_matrix_through_the_dispatcher() {
        let mut engine = test_engine();
        let mut state = test_state();
        zeroed(&mut engine, 0x5000, 20);
        set_xmm(&mut engine, 1, DS3D_DEFAULT_SPEED_OF_SOUND);
        // X3DAudioInitialize(mask, speedOfSound, Instance) — the speed of sound
        // is in XMM1, so the register args are mask@RCX and Instance@R8.
        set_args(&mut engine, &[u64::from(DEFAULT_CHANNEL_MASK), 0, 0x5000]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "x3daudioinitialize"),
            S_OK,
            "X3DAudioInitialize"
        );

        let mut listener = [0u8; 56];
        put_f32(&mut listener, 8, 1.0); // OrientFront.z
        put_f32(&mut listener, 16, 1.0); // OrientTop.y
        engine.mem_write(0x5100, &listener).expect("write listener");

        let mut emitter = [0u8; 120];
        put_f32(&mut emitter, 40, 4.0); // Position.z — 4 m straight ahead
        put_f32(&mut emitter, 112, 1.0); // CurveDistanceScaler
        put_f32(&mut emitter, 116, 1.0); // DopplerScaler
        engine.mem_write(0x5200, &emitter).expect("write emitter");

        let mut settings = [0u8; 56];
        put_u64(&mut settings, 0, 0x5400); // pMatrix
        put_u32(&mut settings, 16, 1); // SrcChannelCount
        put_u32(&mut settings, 20, 2); // DstChannelCount
        engine.mem_write(0x5300, &settings).expect("write settings");
        zeroed(&mut engine, 0x5400, 8);

        set_args(
            &mut engine,
            &[
                0x5000,
                0x5100,
                0x5200,
                u64::from(X3DAUDIO_CALCULATE_MATRIX),
                0x5300,
            ],
        );
        assert_eq!(
            dispatch(&mut engine, &mut state, "x3daudiocalculate"),
            S_OK,
            "X3DAudioCalculate"
        );
        let mut matrix = [0u8; 8];
        engine.mem_read(0x5400, &mut matrix).expect("read matrix");
        let left = f32::from_le_bytes([matrix[0], matrix[1], matrix[2], matrix[3]]);
        let right = f32::from_le_bytes([matrix[4], matrix[5], matrix[6], matrix[7]]);
        assert!(left > 0.0 && right > 0.0, "4 m ahead: {left} {right}");
        assert!(
            (left - right).abs() < 1e-4,
            "straight ahead is symmetric: {left} {right}"
        );
    }

    #[test]
    fn x3daudio_calculate_rejects_a_handle_wie_never_wrote() {
        let mut engine = test_engine();
        let mut state = test_state();
        zeroed(&mut engine, 0x5000, 20);
        zeroed(&mut engine, 0x5200, 120);
        zeroed(&mut engine, 0x5300, 56);
        set_args(&mut engine, &[0x5000, 0, 0x5200, 0, 0x5300]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "x3daudiocalculate"),
            E_INVALIDARG,
            "an uninitialised handle has no instance"
        );
    }
}
