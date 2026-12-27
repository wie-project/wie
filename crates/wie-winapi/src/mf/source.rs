//! Container demuxing and audio decoding behind `IMFSourceReader`.
//!
//! One [`AudioStream`] is one probed container plus one decoder for its default
//! audio track. It is the whole of the reader's audio half: `ReadSample` asks
//! for a chunk, `SetCurrentPosition` seeks, `GetCurrentMediaType` reads
//! [`AudioStream::format`].
//!
//! ## What it reads
//!
//! `symphonia` decides the container and the codec, so the list below is the
//! feature set `Cargo.toml` requests, not a table maintained here:
//! WAV/RIFF and ADPCM inside it, MP1/MP2/MP3, AAC (ADTS and inside MP4),
//! FLAC, OGG with Vorbis, and MP4/M4A. A container or codec outside that set is
//! `MF_E_UNSUPPORTED_BYTESTREAM_TYPE` — the reader refuses to open rather than
//! inventing silence.
//!
//! ## The one normalization this module performs
//!
//! Every decoded packet is converted to **interleaved 16-bit signed PCM**. That
//! is a real conversion for a float or 8-bit source, and it is the one place
//! WIE's source reader differs from `mfreadwrite`: a real reader would report
//! the container's own sample format. It is stated here, in
//! [`AudioStream::format`]'s doc, and in the media type the reader hands out, so
//! a guest is never told it is reading float when it is reading PCM16.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{TimeBase, Timestamp};

use super::PcmFormat;

/// Media Foundation's time unit is 100 ns, so a second is ten million of them.
const TICKS_PER_SECOND: i128 = 10_000_000;

/// Bits in one output sample: [`AudioStream`] normalizes to PCM16.
const OUTPUT_BITS: u16 = 16;

/// One `ReadSample` worth of decoded audio.
#[derive(Debug, Clone)]
pub(super) struct AudioChunk {
    /// Interleaved 16-bit signed samples, `format.block_align` bytes per frame.
    pub pcm: Vec<u8>,
    /// Presentation time of the first frame, in 100 ns units.
    pub time: i64,
    /// Span of the chunk, in 100 ns units.
    pub duration: i64,
    /// Whether this chunk is the last one the stream will produce.
    pub at_end: bool,
}

/// A probed container and the decoder for its default audio track.
pub(super) struct AudioStream {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    /// The track every packet is filtered to.
    track_id: u32,
    /// Seconds-per-tick of the container's timestamps.
    time_base: TimeBase,
    /// The decoded output format — always interleaved PCM16, see the module doc.
    format: PcmFormat,
    /// Decoded bytes not yet handed to the guest.
    pending: Vec<u8>,
    /// Frames sitting in `pending`.
    pending_frames: u64,
    /// 100 ns timestamp of the first frame in `pending`.
    cursor: i64,
    /// The container has no more packets for this track.
    ended: bool,
}

/// A stream's own state is a demuxer and a decoder, neither of which is
/// `Debug`; what a caller can usefully see is the format it is producing.
impl fmt::Debug for AudioStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioStream")
            .field("format", &self.format)
            .field("pending_frames", &self.pending_frames)
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl AudioStream {
    /// Probe `bytes` and open its default audio track, or `None` when there is
    /// no such track or no decoder for its codec.
    ///
    /// The output format is pinned by decoding a real packet here rather than
    /// read from the container's metadata: MP3 states no channel count in its
    /// frame headers, so `GetCurrentMediaType` would otherwise have nothing
    /// true to report before the first `ReadSample`.
    pub(super) fn open(bytes: Arc<[u8]>) -> Option<Self> {
        let source = BytesSource::new(bytes);
        let stream = MediaSourceStream::new(Box::new(source), MediaSourceStreamOptions::default());
        let reader = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .ok()?;

        let track = reader.default_track(TrackType::Audio)?;
        let track_id = track.id;
        let time_base = track.time_base?;
        // Cloned out of the track so the borrow of `reader` ends here: the
        // reader moves into the struct below.
        let params = match track.codec_params.as_ref() {
            Some(CodecParameters::Audio(params)) => params.clone(),
            _ => return None,
        };

        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .ok()?;

        let mut stream = Self {
            reader,
            decoder,
            track_id,
            time_base,
            format: PcmFormat::default(),
            pending: Vec::new(),
            pending_frames: 0,
            cursor: 0,
            ended: false,
        };
        stream.gather(1);
        if stream.pending_frames == 0 {
            // A track with no decodable frame in it is not a stream a reader can
            // serve, and an open that succeeds would strand the guest at once.
            return None;
        }
        Some(stream)
    }

    /// The decoded output format: interleaved PCM16 at the source's rate and
    /// channel count.
    pub(super) const fn format(&self) -> PcmFormat {
        self.format
    }

    /// Timestamp the next chunk will carry, in 100 ns units.
    pub(super) const fn next_time(&self) -> i64 {
        self.cursor
    }

    /// The next `max_frames` of decoded audio, or `None` at the end of the
    /// track.
    pub(super) fn read(&mut self, max_frames: u64) -> Option<AudioChunk> {
        let want = max_frames.max(1);
        self.gather(want);
        if self.pending_frames == 0 {
            return None;
        }
        let block_align = usize::from(self.format.block_align.max(1));
        let frames = want.min(self.pending_frames);
        let take = usize::try_from(frames).ok()?.checked_mul(block_align)?;
        if take > self.pending.len() {
            return None;
        }
        let pcm = self.pending.drain(..take).collect::<Vec<u8>>();
        self.pending_frames = self.pending_frames.saturating_sub(frames);
        let time = self.cursor;
        let duration = self.format.frames_to_100ns(frames);
        self.cursor = self.cursor.saturating_add(duration);
        Some(AudioChunk {
            pcm,
            time,
            duration,
            at_end: self.ended && self.pending_frames == 0,
        })
    }

    /// Seek to `units` of 100 ns from the start of the track.
    ///
    /// `symphonia`'s accurate mode lands on the packet at or before the
    /// requested time; the cursor takes the reader's *actual* position, so the
    /// next sample's timestamp is where the read really resumes rather than
    /// where the caller asked.
    pub(super) fn seek(&mut self, units: i64) -> bool {
        let ts = Timestamp::new(units_100ns_to_ticks(self.time_base, units));
        match self.reader.seek(
            SeekMode::Accurate,
            SeekTo::Timestamp {
                ts,
                track_id: self.track_id,
            },
        ) {
            Ok(seeked) => {
                self.decoder.reset();
                self.pending.clear();
                self.pending_frames = 0;
                self.ended = false;
                self.cursor = ticks_to_100ns(self.time_base, i128::from(seeked.actual_ts.get()));
                true
            }
            Err(error) => {
                tracing::debug!(%error, "Media Foundation audio seek failed");
                false
            }
        }
    }

    /// Decode packets until `pending` holds at least `max_frames` frames or the
    /// track ends.
    ///
    /// Gathering *past* a short chunk is what lets the last chunk report
    /// `at_end`: a file shorter than one chunk is only known to be over once the
    /// reader has said so.
    fn gather(&mut self, max_frames: u64) {
        while !self.ended && self.pending_frames < max_frames.max(1) {
            if !self.decode_next() {
                self.ended = true;
            }
        }
    }

    /// Decode one packet into `pending`. `false` means no more audio is
    /// coming — a drained track, or a demux error, which for a file-backed
    /// reader is terminal.
    fn decode_next(&mut self) -> bool {
        loop {
            let packet = match self.reader.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return false,
                Err(SymphoniaError::ResetRequired) => return false,
                Err(error) => {
                    tracing::debug!(%error, "Media Foundation demuxer stopped");
                    return false;
                }
            };
            if packet.track_id != self.track_id {
                // Another track's packet: this reader serves one stream.
                continue;
            }
            let mut samples: Vec<i16> = Vec::new();
            match self.decoder.decode(&packet) {
                Ok(buffer) => {
                    let spec = buffer.spec();
                    if self.format.block_align == 0 {
                        self.format = pcm_format(spec.rate(), spec.channels().count());
                    }
                    buffer.copy_to_vec_interleaved(&mut samples);
                }
                Err(SymphoniaError::DecodeError(message)) => {
                    // One undecodeable packet is skipped, not fatal.
                    tracing::debug!(%message, "Media Foundation audio packet is undecodeable");
                    continue;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(error) => {
                    tracing::debug!(%error, "Media Foundation audio decoder stopped");
                    return false;
                }
            }
            let channels = usize::from(self.format.channels.max(1));
            if samples.is_empty() {
                continue;
            }
            if self.pending_frames == 0 {
                // A packet starts where the container says it does; the cursor
                // only strides on within a packet, where no container states a
                // time.
                self.cursor = ticks_to_100ns(self.time_base, i128::from(packet.pts.get()));
            }
            self.pending.reserve(samples.len().saturating_mul(2));
            for sample in &samples {
                self.pending.extend_from_slice(&sample.to_le_bytes());
            }
            self.pending_frames = self
                .pending_frames
                .saturating_add(u64::try_from(samples.len() / channels).unwrap_or(0));
            return true;
        }
    }
}

/// Interleaved PCM16 at `rate` Hz over `channels` channels.
pub(super) fn pcm_format(rate: u32, channels: usize) -> PcmFormat {
    let channels = u16::try_from(channels).unwrap_or(u16::MAX);
    let block_align = channels.saturating_mul(OUTPUT_BITS / 8);
    PcmFormat {
        channels,
        sample_rate: rate,
        bits_per_sample: OUTPUT_BITS,
        block_align,
        avg_bytes_per_second: u32::from(block_align).saturating_mul(rate),
        float: false,
    }
}

/// `ticks` of `time_base` in 100 ns units.
fn ticks_to_100ns(time_base: TimeBase, ticks: i128) -> i64 {
    let scale = i128::from(time_base.numer.get()).saturating_mul(TICKS_PER_SECOND);
    let scaled = ticks
        .saturating_mul(scale)
        .checked_div(i128::from(time_base.denom.get()))
        .unwrap_or(0);
    i64::try_from(scaled).unwrap_or(if scaled < 0 { i64::MIN } else { i64::MAX })
}

/// 100 ns units as `time_base` ticks, rounded down.
fn units_100ns_to_ticks(time_base: TimeBase, units: i64) -> i64 {
    let scale = i128::from(time_base.numer.get()).saturating_mul(TICKS_PER_SECOND);
    let scaled = i128::from(units)
        .saturating_mul(i128::from(time_base.denom.get()))
        .checked_div(scale)
        .unwrap_or(0);
    i64::try_from(scaled).unwrap_or(0)
}

/// An in-memory `MediaSource`.
///
/// A byte stream handed to `MFCreateSourceReaderFromByteStream` never was a
/// file, and a bottle file is already in memory when the reader opens it, so
/// both paths give `symphonia` the bytes rather than a handle. The buffer is
/// shared rather than owned because the reader's video half addresses the same
/// container: one allocation, two borrowers.
struct BytesSource {
    bytes: Arc<[u8]>,
    position: u64,
}

impl BytesSource {
    const fn new(bytes: Arc<[u8]>) -> Self {
        Self { bytes, position: 0 }
    }
}

impl Read for BytesSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = usize::try_from(self.position).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "position does not fit usize")
        })?;
        let available = self.bytes.get(start..).unwrap_or(&[]);
        let count = available.len().min(buf.len());
        let (head, _) = buf.split_at_mut(count);
        // `count` is bounded by both sides, so neither slice can come up short.
        if let (Some(source), Some(target)) = (available.get(..count), Some(head)) {
            target.copy_from_slice(source);
        }
        self.position = self
            .position
            .saturating_add(u64::try_from(count).unwrap_or(0));
        Ok(count)
    }
}

impl Seek for BytesSource {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let end = u64::try_from(self.bytes.len()).unwrap_or(u64::MAX);
        let target = match to {
            SeekFrom::Start(offset) => offset,
            SeekFrom::End(offset) => end.saturating_add_signed(offset),
            SeekFrom::Current(offset) => self.position.saturating_add_signed(offset),
        };
        if target > end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek past the end of the stream",
            ));
        }
        self.position = target;
        Ok(target)
    }
}

impl MediaSource for BytesSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        u64::try_from(self.bytes.len()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_round_trip_through_a_millisecond_timebase() {
        // 1/1000 s ticks: one tick is 10_000 of Media Foundation's units.
        let time_base = TimeBase {
            numer: std::num::NonZero::new(1).expect("non-zero numer"),
            denom: std::num::NonZero::new(1_000).expect("non-zero denom"),
        };
        assert_eq!(ticks_to_100ns(time_base, 1), 10_000);
        assert_eq!(ticks_to_100ns(time_base, 1_500), 15_000_000);
        assert_eq!(units_100ns_to_ticks(time_base, 15_000_000), 1_500);
        // Rounding down keeps a seek at or before the requested time: 19_999
        // units is 1.9999 ms, which is still inside the first tick.
        assert_eq!(units_100ns_to_ticks(time_base, 10_000), 1);
        assert_eq!(units_100ns_to_ticks(time_base, 19_999), 1);
    }

    #[test]
    fn a_pcm16_format_describes_what_the_decoder_emits() {
        let format = pcm_format(44_100, 2);
        assert_eq!(format.channels, 2);
        assert_eq!(format.block_align, 4);
        assert_eq!(format.bits_per_sample, 16);
        assert_eq!(format.avg_bytes_per_second, 176_400);
        assert!(!format.float);
        assert!(format.is_usable());
    }
}
