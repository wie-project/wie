//! G.711 (u-law and A-law) audio through AudioToolbox.
//!
//! `symphonia` decodes PCM, ADPCM, MP1/2/3, AAC, FLAC and Vorbis; the two
//! telephone codecs a WAVE file announces with format tags 6 and 7 are none of
//! those, and refusing them is what WIE did before this module existed. The
//! decoder for them is `AudioToolbox`'s `AudioConverter`, reached through
//! [`safe_media::audio`].
//!
//! This is the audio half of "decode what the platform decodes": one RIFF/WAVE
//! stream is walked here for its `fmt ` and `data` chunks, and every
//! `ReadSample`-sized run of 8-bit samples goes through one converter call on the
//! way out, so a guest is handed **interleaved PCM16** — the same format
//! [`super::source`] normalizes to, for the same reason: a media type has to
//! describe the bytes that follow it.
//!
//! A file whose `fmt ` tag is anything else is not this module's business, and
//! `open` says so by returning `None`.

use std::ops::Range;

use safe_media::audio::Codec;

use super::PcmFormat;
use super::source::AudioChunk;

/// The `fmt ` chunk fields this module needs, plus where the samples are.
#[derive(Debug, Clone)]
struct Wave {
    tag: u16,
    channels: u16,
    sample_rate: u32,
    samples: Range<usize>,
}

/// One WAVE stream of u-law or A-law samples, decoding to PCM16 as it is read.
#[derive(Debug)]
pub(super) struct LawStream {
    decoder: safe_media::audio::Decoder,
    /// The decoded format: PCM16 at the file's rate and channel count.
    format: PcmFormat,
    /// The container, shared with the video half.
    bytes: std::sync::Arc<[u8]>,
    /// Where this stream's samples are.
    samples: Range<usize>,
    /// Byte offset into `samples` of the next frame.
    position: usize,
    /// 100 ns timestamp of the next frame.
    cursor: i64,
}

impl LawStream {
    /// Open `bytes` as a WAVE stream of G.711 audio, or `None` when it is not one.
    pub(super) fn open(bytes: std::sync::Arc<[u8]>) -> Option<Self> {
        let wave = parse_wave(&bytes)?;
        let codec = Codec::from_wave_tag(wave.tag)?;
        // Only the two telephone codecs: every other tag either has a decoder
        // ahead of this one in the reader or is not decodable here at all.
        if !matches!(codec, Codec::Ulaw | Codec::Alaw) {
            return None;
        }
        if wave.channels == 0 || wave.sample_rate == 0 {
            return None;
        }
        let decoder = safe_media::audio::Decoder::new(
            codec,
            f64::from(wave.sample_rate),
            u32::from(wave.channels),
            &[],
        )
        .ok()?;
        Some(Self {
            decoder,
            format: super::source::pcm_format(wave.sample_rate, usize::from(wave.channels)),
            bytes,
            samples: wave.samples,
            position: 0,
            cursor: 0,
        })
    }

    /// The decoded format: interleaved PCM16.
    pub(super) const fn format(&self) -> PcmFormat {
        self.format
    }

    /// Timestamp the next chunk will carry, in 100 ns units.
    pub(super) const fn next_time(&self) -> i64 {
        self.cursor
    }

    /// Decode the next `max_frames` frames, or `None` at the end of the file.
    pub(super) fn read(&mut self, max_frames: u64) -> Option<AudioChunk> {
        let block = usize::from(self.format.channels.max(1));
        let remaining = self.samples.len().saturating_sub(self.position);
        if remaining < block {
            return None;
        }
        let want = usize::try_from(max_frames)
            .unwrap_or(usize::MAX)
            .saturating_mul(block)
            .min(remaining);
        // Whole frames only: a chunk that ended mid-frame would shift every
        // channel after it.
        let run = want / block * block;
        if run == 0 {
            return None;
        }
        let start = self.samples.start.saturating_add(self.position);
        let end = start.saturating_add(run).min(self.samples.end);
        let coded = self.bytes.get(start..end)?;
        let pcm = self.decoder.decode(coded).ok()?;
        if pcm.is_empty() {
            return None;
        }
        let frames = u64::try_from(run / block).unwrap_or(0);
        let time = self.cursor;
        self.position = self.position.saturating_add(run);
        let duration = self.format.frames_to_100ns(frames);
        self.cursor = time.saturating_add(duration);
        Some(AudioChunk {
            pcm,
            time,
            duration,
            at_end: self.position >= self.samples.len(),
        })
    }

    /// Seek to `units` of 100 ns: the frame nearest before it, and its time.
    pub(super) fn seek(&mut self, units: i64) -> bool {
        let block = usize::from(self.format.channels.max(1));
        let frames = if units <= 0 {
            0
        } else {
            let ticks = u128::try_from(units).unwrap_or(0);
            let scaled =
                ticks.saturating_mul(u128::from(self.format.sample_rate)) / 10_000_000_u128;
            usize::try_from(scaled).unwrap_or(usize::MAX)
        };
        let offset = frames.saturating_mul(block).min(self.samples.len());
        self.position = offset / block * block;
        let reached = u64::try_from(self.position / block).unwrap_or(0);
        self.cursor = self.format.frames_to_100ns(reached);
        true
    }
}

/// Walk a RIFF/WAVE file for its sample format and its `data` chunk.
fn parse_wave(bytes: &[u8]) -> Option<Wave> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12)? != b"WAVE" {
        return None;
    }
    let mut wave = None;
    let mut offset = 12_usize;
    while offset.saturating_add(8) <= bytes.len() {
        let id = bytes.get(offset..offset.saturating_add(4))?;
        let size = u32::from_le_bytes(bytes.get(offset + 4..offset + 8)?.try_into().ok()?);
        let body = offset.saturating_add(8);
        let declared = usize::try_from(size).ok()?;
        let end = body.checked_add(declared)?;
        if id == b"fmt " {
            let chunk = bytes.get(body..end)?;
            let tag = u16::from_le_bytes(chunk.get(0..2)?.try_into().ok()?);
            let channels = u16::from_le_bytes(chunk.get(2..4)?.try_into().ok()?);
            let sample_rate = u32::from_le_bytes(chunk.get(4..8)?.try_into().ok()?);
            wave = Some((tag, channels, sample_rate));
        } else if id == b"data" {
            let (tag, channels, sample_rate) = wave?;
            // A truncated file is read as far as it goes rather than refused:
            // the samples that are there are real ones.
            let end = end.min(bytes.len());
            return Some(Wave {
                tag,
                channels,
                sample_rate,
                samples: body..end,
            });
        }
        // Chunks are word-aligned: an odd size is padded with one byte.
        offset = body.checked_add(declared.saturating_add(declared & 1))?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A RIFF/WAVE file of `tag`-coded 8-bit samples.
    fn wave(tag: u16, channels: u16, samples: &[u8]) -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&8000_u32.to_le_bytes());
        bytes.extend_from_slice(&(8000 * u32::from(channels)).to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&8_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        bytes.extend_from_slice(samples);
        bytes
    }

    #[test]
    fn a_u_law_wave_chunk_is_located_and_served_as_pcm16() {
        let file: std::sync::Arc<[u8]> =
            std::sync::Arc::from(wave(7, 1, &[0xFF, 0x00, 0x80]).into_boxed_slice());
        let mut stream = LawStream::open(std::sync::Arc::clone(&file)).expect("a u-law stream");
        assert_eq!(stream.format().bits_per_sample, 16);
        assert_eq!(stream.format().channels, 1);
        assert_eq!(stream.format().block_align, 2);

        let chunk = stream.read(3).expect("one chunk");
        assert_eq!(
            chunk.pcm.len(),
            6,
            "three u-law frames are three PCM16 frames"
        );
        assert_eq!(chunk.time, 0);
        assert!(chunk.at_end);
        assert!(stream.read(3).is_none());
    }

    #[test]
    fn reads_are_whole_frames_and_carry_the_stream_clock() {
        // Stereo: two bytes of samples per frame.
        let file: std::sync::Arc<[u8]> =
            std::sync::Arc::from(wave(6, 2, &[0x55, 0xD5, 0x55, 0xD5]).into_boxed_slice());
        let mut stream = LawStream::open(file).expect("an A-law stream");
        let first = stream.read(1).expect("one frame");
        assert_eq!(first.pcm.len(), 4, "one stereo frame of PCM16");
        assert_eq!(first.duration, 1_250, "1/8000 s is 1250 of 100 ns units");
        let second = stream.read(1).expect("the second frame");
        assert_eq!(second.time, 1_250);
        assert!(second.at_end);
    }

    #[test]
    fn a_seek_lands_on_the_frame_at_or_before_the_target() {
        let samples = vec![0xFFu8; 800];
        let file: std::sync::Arc<[u8]> =
            std::sync::Arc::from(wave(7, 1, &samples).into_boxed_slice());
        let mut stream = LawStream::open(file).expect("a u-law stream");
        // 0.05 s is 400 frames of 8000, and 500 000 of Media Foundation's units.
        assert!(stream.seek(500_000));
        assert_eq!(stream.next_time(), 500_000);
        let chunk = stream.read(1).expect("a frame");
        assert_eq!(chunk.time, 500_000);
        // Past the end is the end, not a refusal: the samples that are there are
        // still real ones.
        assert!(stream.seek(50_000_000));
        assert_eq!(stream.next_time(), 1_000_000, "800 frames of 8 kHz");
        assert!(stream.read(1).is_none());
        assert!(stream.seek(0));
        assert_eq!(stream.next_time(), 0);
    }

    #[test]
    fn a_wave_file_of_pcm_is_not_this_module_s_business() {
        let file: std::sync::Arc<[u8]> =
            std::sync::Arc::from(wave(1, 1, &[0, 0, 0, 0]).into_boxed_slice());
        assert!(LawStream::open(file).is_none());
    }

    #[test]
    fn a_wave_file_with_no_samples_is_still_a_stream_that_ends_at_once() {
        let file: std::sync::Arc<[u8]> = std::sync::Arc::from(wave(7, 1, &[]).into_boxed_slice());
        let mut stream = LawStream::open(file).expect("a u-law stream");
        assert!(stream.read(4).is_none());
    }
}
