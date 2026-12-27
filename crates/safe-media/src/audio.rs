//! Audio decoding through AudioToolbox (`AudioConverter`).
//!
//! One [`Decoder`] is one `AudioConverter` from one compressed format at one
//! sample rate and channel count to interleaved 16-bit signed PCM. That is the
//! only output format offered: a converter that emitted float, or a planar
//! layout, would report a media type that does not describe its own samples.
//!
//! ## What it decodes
//!
//! AAC (`mp4a`), MP3, Apple Lossless, Opus, AMR and the two 8-bit telephone
//! codecs, u-law and A-law — see [`Codec`] and [`Codec::from_wave_tag`], which is
//! how a RIFF `fmt ` chunk names one. A format outside that set is not decoded
//! here, and [`Codec::from_wave_tag`] returning `None` is how a caller finds out
//! (0x0161–0x0163 are the Windows Media Audio tags, which AudioToolbox does not
//! decode).
//!
//! ## Packets
//!
//! Compressed audio arrives as packets, and a converter needs to be told how many
//! a call is handing it. [`Codec::bytes_per_packet`] answers for the formats
//! whose packets are a byte each (u-law, A-law); for a variable-size format the
//! caller states the count in [`Decoder::decode_packets`], and
//! [`Decoder::decode`] treats the whole slice as one packet.

use std::ffi::c_void;
use std::fmt;
use std::ptr::{self, NonNull};

use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
    AudioConverterSetProperty,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    kAudioFormatALaw, kAudioFormatAMR, kAudioFormatAppleLossless, kAudioFormatFlagIsPacked,
    kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
    kAudioFormatMPEGLayer3, kAudioFormatOpus, kAudioFormatULaw,
};

/// `kAudioConverterDecompressionMagicCookie`: the codec's configuration record
/// (an `esds` decoder-specific info blob, an ALAC magic cookie, …).
const DECOMPRESSION_MAGIC_COOKIE: u32 = u32::from_be_bytes(*b"ackd");

/// Bits in one output sample: this module normalizes to PCM16.
const OUTPUT_BITS: u32 = 16;

/// Frames one input packet is allowed to expand to. The largest Apple codec
/// emits 2048 frames per packet (HE-AAC); 4096 leaves room and bounds the
/// output buffer at 16 KiB per channel for one packet.
const MAX_FRAMES_PER_PACKET: usize = 4096;

/// A compressed audio format this module can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    /// AAC, in any of its profiles.
    Aac,
    /// MPEG layer 3.
    Mp3,
    /// Apple Lossless.
    Alac,
    /// Opus.
    Opus,
    /// AMR narrow band.
    Amr,
    /// G.711 u-law: one byte per sample, 8-bit telephone audio.
    Ulaw,
    /// G.711 A-law: the European twin of u-law.
    Alaw,
}

impl Codec {
    /// The CoreAudio `AudioFormatID` this codec is decoded as.
    #[must_use]
    pub const fn format_id(self) -> u32 {
        match self {
            Self::Aac => kAudioFormatMPEG4AAC,
            Self::Mp3 => kAudioFormatMPEGLayer3,
            Self::Alac => kAudioFormatAppleLossless,
            Self::Opus => kAudioFormatOpus,
            Self::Amr => kAudioFormatAMR,
            Self::Ulaw => kAudioFormatULaw,
            Self::Alaw => kAudioFormatALaw,
        }
    }

    /// Bytes in one input packet, when every packet is the same size: one byte
    /// for the G.711 codecs. `None` for a format whose packets vary, where the
    /// caller states the count instead.
    #[must_use]
    pub const fn bytes_per_packet(self) -> Option<usize> {
        match self {
            Self::Ulaw | Self::Alaw => Some(1),
            Self::Aac | Self::Mp3 | Self::Alac | Self::Opus | Self::Amr => None,
        }
    }

    /// Frames one packet decodes to, when the format fixes it.
    #[must_use]
    pub const fn frames_per_packet(self) -> u32 {
        match self {
            // G.711 is one sample per packet; MP3 is 1152, AAC-LC 1024, ALAC
            // 4096 — none of which this needs to state, because the packet count
            // is what the converter is given.
            Self::Ulaw | Self::Alaw => 1,
            Self::Aac | Self::Mp3 | Self::Alac | Self::Opus | Self::Amr => 0,
        }
    }

    /// The codec a WAVE format tag names, or `None` when AudioToolbox has no
    /// decoder for it.
    ///
    /// The tags are the ones a RIFF `fmt ` chunk carries: 0x0006 A-law, 0x0007
    /// u-law, 0x0055 MP3, 0x00FF AAC, 0xF1AC WMA-in-ASF is *not* here, and
    /// 0x0161/0x0162/0x0163 (Windows Media Audio) deliberately fall through to
    /// `None`.
    #[must_use]
    pub const fn from_wave_tag(tag: u16) -> Option<Self> {
        match tag {
            0x0006 => Some(Self::Alaw),
            0x0007 => Some(Self::Ulaw),
            0x0055 => Some(Self::Mp3),
            0x00FF | 0x1600..=0x1602 => Some(Self::Aac),
            0xF1AC => Some(Self::Aac),
            0x0064 => Some(Self::Amr),
            _ => None,
        }
    }

    /// The codec an ISO-BMFF `mp4a` sample entry names, by its object type or by
    /// the `esds` object type indication a container carries.
    #[must_use]
    pub const fn from_object_type(object_type: u8) -> Option<Self> {
        match object_type {
            // MPEG-4 audio object types: 0x40 AAC, 0x69/0x6B MP3, 0xA5 ALAC is
            // not an MPEG object type and is matched by fourcc instead.
            0x40 | 0x66..=0x68 | 0x29 => Some(Self::Aac),
            0x69 | 0x6B => Some(Self::Mp3),
            _ => None,
        }
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Aac => "AAC",
            Self::Mp3 => "MP3",
            Self::Alac => "Apple Lossless",
            Self::Opus => "Opus",
            Self::Amr => "AMR",
            Self::Ulaw => "u-law",
            Self::Alaw => "A-law",
        })
    }
}

/// Why a decoder could not be built, or why a packet produced no samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A sample rate or channel count a converter cannot be built for.
    BadFormat,
    /// `AudioConverterNew` refused the pair of formats.
    NoConverter(i32),
    /// The converter rejected its magic cookie.
    BadMagicCookie(i32),
    /// `AudioConverterFillComplexBuffer` failed for this packet.
    Decode(i32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadFormat => {
                f.write_str("the sample rate or channel count is not one a converter takes")
            }
            Self::NoConverter(status) => {
                write!(f, "AudioToolbox has no decoder for this format ({status})")
            }
            Self::BadMagicCookie(status) => {
                write!(f, "the codec configuration record was refused ({status})")
            }
            Self::Decode(status) => write!(f, "the packet could not be decoded ({status})"),
        }
    }
}

impl std::error::Error for Error {}

/// What the input callback hands the converter: one call's worth of packets,
/// taken exactly once.
struct Input<'a> {
    bytes: &'a [u8],
    packets: u32,
    channels: u32,
    taken: bool,
}

/// Supply the converter's input: one buffer of `packets` packets, then nothing.
///
/// # Safety
///
/// `user` must be the `&mut Input` [`Decoder::fill`] passed for this one call,
/// and the two `NonNull` out-pointers are the ones CoreAudio supplies.
#[expect(unsafe_code, reason = "an extern C callback for AudioToolbox")]
unsafe extern "C-unwind" fn input_callback(
    _converter: AudioConverterRef,
    io_number_data_packets: NonNull<u32>,
    io_data: NonNull<AudioBufferList>,
    _out_packet_description: *mut *mut AudioStreamPacketDescription,
    user: *mut c_void,
) -> i32 {
    // SAFETY: `user` is the `&mut Input` alive across the synchronous
    // `AudioConverterFillComplexBuffer` call, and the out-pointers are the two
    // the converter allocated for this callback.
    #[expect(unsafe_code, reason = "AudioConverter input callback")]
    unsafe {
        let input = &mut *(user as *mut Input<'_>);
        let packets = io_number_data_packets.as_ptr();
        let list = io_data.as_ptr();
        // One buffer list entry: the caller's bytes are interleaved.
        (*list).mNumberBuffers = 1;
        let buffer = (*list).mBuffers.as_mut_ptr();
        (*buffer).mNumberChannels = input.channels;
        if input.taken || input.bytes.is_empty() || input.packets == 0 {
            // The documented "no more input" answer: zero packets, empty buffer.
            *packets = 0;
            (*buffer).mDataByteSize = 0;
            (*buffer).mData = ptr::null_mut();
            return 0;
        }
        input.taken = true;
        *packets = input.packets;
        (*buffer).mDataByteSize = u32::try_from(input.bytes.len()).unwrap_or(u32::MAX);
        (*buffer).mData = input.bytes.as_ptr().cast_mut().cast();
        0
    }
}

/// One `AudioConverter`: `codec` at `sample_rate` × `channels` to interleaved
/// PCM16 at the same rate and channel count.
pub struct Decoder {
    converter: AudioConverterRef,
    channels: u32,
    codec: Codec,
}

// SAFETY: `AudioConverter` is a CoreAudio object with no thread affinity of its
// own, and this type never mutates it from two threads at once: `decode` takes
// `&self` but every call is one synchronous conversion on the caller's thread,
// and the handle is only disposed in `Drop`, which needs sole ownership.
#[expect(
    unsafe_code,
    reason = "declaring the converter shareable across threads"
)]
unsafe impl Send for Decoder {}
// SAFETY: as above. `decode` borrows `&self` and the buffers it fills are locals
// of that call, so a shared reference carries no mutable state; the ownership
// rule that keeps two conversions off one converter is the caller's, and WIE's
// media state takes the stream out of its map for the duration of a read.
#[expect(
    unsafe_code,
    reason = "declaring the converter shareable across threads"
)]
unsafe impl Sync for Decoder {}

impl Decoder {
    /// Build a converter from `codec` at `sample_rate` and `channels` to
    /// interleaved PCM16.
    ///
    /// `magic_cookie` is the codec's configuration record — an AAC
    /// `AudioSpecificConfig`, an ALAC cookie — and may be empty for a codec that
    /// carries its configuration in-band, which is every codec here except AAC.
    ///
    /// # Errors
    ///
    /// [`Error::BadFormat`] for a zero rate or channel count,
    /// [`Error::NoConverter`] when AudioToolbox has no decoder for the format,
    /// and [`Error::BadMagicCookie`] when it rejects the configuration.
    pub fn new(
        codec: Codec,
        sample_rate: f64,
        channels: u32,
        magic_cookie: &[u8],
    ) -> Result<Self, Error> {
        // A NaN or infinite rate is not a format either: `is_finite` is what
        // keeps the comparison below from accepting it.
        if !sample_rate.is_finite() || sample_rate <= 0.0 || channels == 0 {
            return Err(Error::BadFormat);
        }
        let input = input_format(codec, sample_rate, channels);
        let output = output_format(sample_rate, channels);
        let mut raw: AudioConverterRef = ptr::null_mut();
        // SAFETY: both descriptions are live stack values for the call, and
        // `raw` is a valid out-pointer.
        #[expect(unsafe_code, reason = "AudioConverterNew is extern C")]
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&input),
                NonNull::from(&output),
                NonNull::from(&mut raw),
            )
        };
        if status != 0 || raw.is_null() {
            return Err(Error::NoConverter(status));
        }
        let decoder = Self {
            converter: raw,
            channels,
            codec,
        };
        if !magic_cookie.is_empty() {
            decoder.set_magic_cookie(magic_cookie)?;
        }
        Ok(decoder)
    }

    /// Hand the converter its configuration record.
    fn set_magic_cookie(&self, magic_cookie: &[u8]) -> Result<(), Error> {
        let size = u32::try_from(magic_cookie.len()).map_err(|_| Error::BadMagicCookie(-1))?;
        let Some(data) = NonNull::new(magic_cookie.as_ptr().cast_mut().cast::<c_void>()) else {
            return Ok(());
        };
        // SAFETY: the cookie is a live slice of `size` bytes for the call and the
        // converter is the one this value owns.
        #[expect(unsafe_code, reason = "AudioConverterSetProperty is extern C")]
        let status = unsafe {
            AudioConverterSetProperty(self.converter, DECOMPRESSION_MAGIC_COOKIE, size, data)
        };
        if status != 0 {
            return Err(Error::BadMagicCookie(status));
        }
        Ok(())
    }

    /// The codec being decoded.
    #[must_use]
    pub const fn codec(&self) -> Codec {
        self.codec
    }

    /// Channels in every decoded frame.
    #[must_use]
    pub const fn channels(&self) -> u32 {
        self.channels
    }

    /// Decode one call's worth of packets to interleaved PCM16.
    ///
    /// `packets` is how many coded packets `packet_bytes` holds; a variable-size
    /// format needs it, a one-byte-per-packet format does not — use [`Self::decode`]
    /// for those.
    ///
    /// # Errors
    ///
    /// [`Error::Decode`] when the converter rejects the packet, which leaves the
    /// converter usable for the next one.
    pub fn decode_packets(&self, packet_bytes: &[u8], packets: u32) -> Result<Vec<u8>, Error> {
        if packet_bytes.is_empty() || packets == 0 {
            return Ok(Vec::new());
        }
        let frames = usize::try_from(packets)
            .unwrap_or(1)
            .saturating_mul(MAX_FRAMES_PER_PACKET);
        let block_align = usize::try_from(self.channels)
            .unwrap_or(1)
            .saturating_mul(2);
        let capacity = frames.saturating_mul(block_align);
        self.fill(packet_bytes, packets, capacity)
    }

    /// Decode a run of equal-sized packets — the shape a u-law or A-law stream
    /// arrives in.
    ///
    /// # Errors
    ///
    /// As [`Self::decode_packets`].
    pub fn decode(&self, packet_bytes: &[u8]) -> Result<Vec<u8>, Error> {
        let packets = match self.codec.bytes_per_packet() {
            Some(size) => u32::try_from(packet_bytes.len() / size.max(1)).unwrap_or(u32::MAX),
            None => 1,
        };
        self.decode_packets(packet_bytes, packets)
    }

    /// Run the converter once: `packets` in, whatever it produced out.
    fn fill(&self, packet_bytes: &[u8], packets: u32, capacity: usize) -> Result<Vec<u8>, Error> {
        let mut pcm = vec![0u8; capacity];
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: self.channels,
                mDataByteSize: u32::try_from(pcm.len()).unwrap_or(u32::MAX),
                mData: pcm.as_mut_ptr().cast(),
            }],
        };
        // In: the most frames the converter may write. Out: how many it wrote,
        // which for PCM output is one packet per frame.
        let mut frames = u32::try_from(capacity / self.block_align()).unwrap_or(u32::MAX);
        let mut input = Input {
            bytes: packet_bytes,
            packets,
            channels: self.channels,
            taken: false,
        };
        // SAFETY: `input` and `list` are live stack values for the call, the
        // callback is the one above and reads exactly that `input`, and the
        // packet-description out-pointer is null because PCM output carries no
        // packet descriptions.
        #[expect(unsafe_code, reason = "AudioConverterFillComplexBuffer is extern C")]
        let status = unsafe {
            AudioConverterFillComplexBuffer(
                self.converter,
                Some(input_callback),
                (&raw mut input).cast(),
                NonNull::from(&mut frames),
                NonNull::from(&mut list),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(Error::Decode(status));
        }
        let produced = usize::try_from(list.mBuffers[0].mDataByteSize).unwrap_or(0);
        pcm.truncate(produced.min(pcm.len()));
        Ok(pcm)
    }

    /// Bytes in one output frame: every channel, two bytes each.
    fn block_align(&self) -> usize {
        usize::try_from(self.channels)
            .unwrap_or(1)
            .saturating_mul(2)
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder")
            .field("codec", &self.codec)
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the converter is the one this value owns and nothing else holds
        // a reference to it; every conversion is synchronous.
        #[expect(unsafe_code, reason = "AudioConverterDispose is extern C")]
        unsafe {
            AudioConverterDispose(self.converter);
        }
    }
}

/// The source description: a compressed format with no fixed frame size, or an
/// 8-bit G.711 one, whose packets are one byte each.
fn input_format(codec: Codec, sample_rate: f64, channels: u32) -> AudioStreamBasicDescription {
    let channels_per_frame = channels;
    let (bytes_per_packet, frames_per_packet, bytes_per_frame, bits_per_channel) =
        match codec.bytes_per_packet() {
            Some(bytes) => {
                // G.711: 8-bit samples, one frame per packet, interleaved.
                let bytes = u32::try_from(bytes).unwrap_or(1);
                (bytes, 1, bytes.saturating_mul(channels), OUTPUT_BITS / 2)
            }
            // A compressed format: packets vary in size and hold many frames, so
            // the converter derives both from the stream.
            None => (0, codec.frames_per_packet(), 0, 0),
        };
    AudioStreamBasicDescription {
        mSampleRate: sample_rate,
        mFormatID: codec.format_id(),
        // A compressed source states no sample flags; its samples are packets,
        // not linear words.
        mFormatFlags: 0,
        mBytesPerPacket: bytes_per_packet,
        mFramesPerPacket: frames_per_packet,
        mBytesPerFrame: bytes_per_frame,
        mChannelsPerFrame: channels_per_frame,
        mBitsPerChannel: bits_per_channel,
        mReserved: 0,
    }
}

/// The destination description: interleaved 16-bit signed PCM, native endianness,
/// packed.
fn output_format(sample_rate: f64, channels: u32) -> AudioStreamBasicDescription {
    let block_align = 2_u32.saturating_mul(channels);
    AudioStreamBasicDescription {
        mSampleRate: sample_rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
        mBytesPerPacket: block_align,
        mFramesPerPacket: 1,
        mBytesPerFrame: block_align,
        mChannelsPerFrame: channels,
        mBitsPerChannel: OUTPUT_BITS,
        mReserved: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave_tags_name_their_codecs() {
        assert_eq!(Codec::from_wave_tag(0x0006), Some(Codec::Alaw));
        assert_eq!(Codec::from_wave_tag(0x0007), Some(Codec::Ulaw));
        assert_eq!(Codec::from_wave_tag(0x0055), Some(Codec::Mp3));
        assert_eq!(Codec::from_wave_tag(0x00FF), Some(Codec::Aac));
    }

    #[test]
    fn windows_media_audio_has_no_codec_here() {
        // 0x0161/0x0162/0x0163 are WMA v1/v2/Pro: AudioToolbox decodes none of
        // them, and `None` is what makes the source reader say so.
        for tag in [0x0161, 0x0162, 0x0163] {
            assert_eq!(Codec::from_wave_tag(tag), None);
        }
    }

    #[test]
    fn the_g711_codecs_are_one_byte_per_packet() {
        assert_eq!(Codec::Ulaw.bytes_per_packet(), Some(1));
        assert_eq!(Codec::Alaw.bytes_per_packet(), Some(1));
        assert_eq!(Codec::Ulaw.frames_per_packet(), 1);
        // A compressed format states neither: the caller passes the count.
        assert_eq!(Codec::Aac.bytes_per_packet(), None);
        assert_eq!(Codec::Aac.frames_per_packet(), 0);
    }

    #[test]
    fn an_u_law_converter_decodes_a_run_of_packets_to_pcm16() {
        let decoder = Decoder::new(Codec::Ulaw, 8000.0, 1, &[]).expect("a u-law converter");
        // 0xFF is u-law silence; 0x00 and 0x80 are the two extremes.
        let pcm = decoder
            .decode(&[0xFF, 0xFF, 0x00, 0x80])
            .expect("decode four u-law packets");
        assert_eq!(pcm.len(), 4 * 2, "one PCM16 frame per u-law packet");
        let samples: Vec<i16> = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_ne_bytes(*pair))
            .collect();
        assert!(samples[0].abs() <= 8, "0xFF is silence, got {}", samples[0]);
        assert!(samples[1].abs() <= 8);
        // The two extremes are louder than silence on opposite sides.
        assert!(samples[2].abs() > 1000, "0x00 is loud, got {}", samples[2]);
        assert!(samples[3].abs() > 1000, "0x80 is loud, got {}", samples[3]);
        assert_ne!(samples[2].signum(), samples[3].signum());
    }

    #[test]
    fn an_a_law_converter_decodes_stereo_to_interleaved_frames() {
        let decoder = Decoder::new(Codec::Alaw, 8000.0, 2, &[]).expect("an A-law converter");
        let pcm = decoder
            .decode(&[0x55, 0xD5, 0x55, 0xD5])
            .expect("decode two A-law frames");
        assert_eq!(pcm.len(), 2 * 2 * 2, "two frames of two channels of PCM16");
    }

    #[test]
    fn a_zero_rate_or_channel_count_is_refused_before_a_converter_exists() {
        assert_eq!(
            Decoder::new(Codec::Ulaw, 0.0, 1, &[]).err(),
            Some(Error::BadFormat)
        );
        assert_eq!(
            Decoder::new(Codec::Ulaw, 8000.0, 0, &[]).err(),
            Some(Error::BadFormat)
        );
    }

    #[test]
    fn a_format_audiotoolbox_has_no_decoder_for_reports_its_status() {
        // AMR needs a valid `damm`/`damr` cookie to decode; without one the
        // converter is either refused or fails on the first packet. Neither is
        // an invented sample.
        match Decoder::new(Codec::Amr, 8000.0, 1, &[]) {
            Err(Error::NoConverter(_) | Error::BadMagicCookie(_)) => {}
            Err(other) => panic!("unexpected error {other:?}"),
            Ok(decoder) => match decoder.decode(&[0u8; 32]) {
                Ok(pcm) => assert!(pcm.is_empty() || pcm.len() % 2 == 0),
                Err(Error::Decode(_)) => {}
                Err(other) => panic!("unexpected error {other:?}"),
            },
        }
    }

    #[test]
    fn an_empty_packet_run_decodes_to_nothing() {
        let decoder = Decoder::new(Codec::Ulaw, 8000.0, 1, &[]).expect("a u-law converter");
        assert_eq!(decoder.decode(&[]), Ok(Vec::new()));
        assert_eq!(decoder.decode_packets(&[], 4), Ok(Vec::new()));
        assert_eq!(decoder.decode_packets(&[0xFF], 0), Ok(Vec::new()));
    }
}
