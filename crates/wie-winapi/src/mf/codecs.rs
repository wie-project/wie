//! What a refused byte stream was trying to be.
//!
//! `symphonia` and [`super::h264`] decide what WIE *can* decode. This module
//! answers the other question, and it is the one a guest can act on: given the
//! bytes the reader refused, is the codec one WIE knows and has no decoder for,
//! or is the file not readable at all? The two answers are different HRESULTs —
//! `MF_E_TOPO_CODEC_NOT_FOUND` versus `MF_E_UNSUPPORTED_BYTESTREAM_TYPE` — and
//! the first one, with the codec named in a trace line, is what makes a
//! `ReadSample` failure diagnosable instead of a shrug.
//!
//! ## What is recognised
//!
//! The Windows Media family, in the containers that carry it: an ASF file
//! (`WMV`/`WMA`), a RIFF/WAVE stream whose `fmt ` tag is one of the WMA tags,
//! and the `WMV3`/`WVC1` fourccs wherever they appear — an AVI header, an MP4
//! sample entry, a thumbnail. Nothing else: a codec this module does not
//! recognise stays `MF_E_UNSUPPORTED_BYTESTREAM_TYPE`, because "I cannot read
//! this" is the true answer when WIE cannot even name what it is looking at.
//!
//! [`super::law`] is the other half of the same question — the codecs that
//! *are* decodable through AudioToolbox — and it is asked first.

use super::MF_E_UNSUPPORTED_BYTESTREAM_TYPE;

/// `MF_E_TOPO_CODEC_NOT_FOUND`: the decoder for this codec could not be found.
pub(super) const MF_E_TOPO_CODEC_NOT_FOUND: u64 = 0xC00D_5212;

/// How much of a file is scanned for a fourcc. An MP4's `stsd` lives in `moov`,
/// which is usually in the first megabytes of a streamed file and always after
/// `ftyp`; 512 KiB covers a header even with an `mdat` in front of it, and bounds
/// the work a hostile file can ask for.
const SCAN: usize = 512 * 1024;

/// The ASF header object's GUID, big-endian, as the first 16 bytes of a
/// `WMV`/`WMA` file.
const ASF_HEADER: [u8; 16] = [
    0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C,
];

/// The Windows Media codecs, by the fourcc they announce themselves with.
const WINDOWS_MEDIA_VIDEO: [(&[u8; 4], &str); 4] = [
    (b"WMV3", "Windows Media Video 9"),
    (b"wmv3", "Windows Media Video 9"),
    (b"WVC1", "VC-1"),
    (b"wvc1", "VC-1"),
];

/// A codec (or a container) WIE recognises and cannot decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Found {
    /// A codec inside a container that might otherwise be readable.
    Codec(&'static str),
    /// A container that is Windows Media end to end.
    Container(&'static str),
}

impl Found {
    /// The name a trace line reports.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Codec(name) | Self::Container(name) => name,
        }
    }
}

/// The Windows Media codec `bytes` carries, or `None` when this is not a file
/// WIE can name.
pub(super) fn identify(bytes: &[u8]) -> Option<Found> {
    if bytes.starts_with(&ASF_HEADER) {
        return Some(Found::Container("ASF (Windows Media)"));
    }
    if let Some(name) = wave_tag_codec(bytes) {
        return Some(Found::Codec(name));
    }
    let window = bytes.get(..bytes.len().min(SCAN)).unwrap_or(bytes);
    for (fourcc, name) in WINDOWS_MEDIA_VIDEO {
        if window
            .windows(fourcc.len())
            .any(|seen| seen == fourcc.as_slice())
        {
            return Some(Found::Codec(name));
        }
    }
    None
}

/// The HRESULT a refused byte stream deserves, naming the codec in a trace line
/// when WIE knows it.
pub(super) fn refused(bytes: &[u8]) -> u64 {
    match identify(bytes) {
        Some(found) => {
            tracing::debug!(
                codec = found.name(),
                "Media Foundation has no decoder for this codec"
            );
            MF_E_TOPO_CODEC_NOT_FOUND
        }
        None => MF_E_UNSUPPORTED_BYTESTREAM_TYPE,
    }
}

/// The WMA variant a RIFF/WAVE stream's `fmt ` tag names, when it is one of them.
fn wave_tag_codec(bytes: &[u8]) -> Option<&'static str> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12)? != b"WAVE" {
        return None;
    }
    let tag = wave_format_tag(bytes)?;
    match tag {
        0x0160 => Some("Windows Media Audio 1"),
        0x0161 => Some("Windows Media Audio 2"),
        0x0162 => Some("Windows Media Audio Pro"),
        0x0163 => Some("Windows Media Audio Lossless"),
        _ => None,
    }
}

/// The `wFormatTag` of a RIFF/WAVE stream's `fmt ` chunk.
///
/// The same chunk [`super::law`] reads its sample format out of; that module needs
/// the rest of it, this one only the tag.
fn wave_format_tag(bytes: &[u8]) -> Option<u16> {
    let mut offset = 12_usize;
    while offset.saturating_add(8) <= bytes.len() {
        let id = bytes.get(offset..offset.saturating_add(4))?;
        let size = u32::from_le_bytes(bytes.get(offset + 4..offset + 8)?.try_into().ok()?);
        let body = offset.saturating_add(8);
        if id == b"fmt " {
            let tag = bytes.get(body..body.checked_add(2)?)?;
            return Some(u16::from_le_bytes(tag.try_into().ok()?));
        }
        // Chunks are word-aligned: an odd size is padded with one byte.
        let declared = usize::try_from(size).ok()?;
        let padded = declared.saturating_add(declared & 1);
        offset = body.checked_add(padded)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(tag: u16) -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&36_u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes()); // mono
        bytes.extend_from_slice(&8000_u32.to_le_bytes());
        bytes.extend_from_slice(&8000_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&8_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes
    }

    #[test]
    fn an_asf_file_is_a_container_wie_knows() {
        let mut bytes = ASF_HEADER.to_vec();
        bytes.extend_from_slice(&[0u8; 32]);
        assert_eq!(
            identify(&bytes),
            Some(Found::Container("ASF (Windows Media)"))
        );
    }

    #[test]
    fn each_wma_wave_tag_is_named() {
        assert_eq!(
            identify(&wave(0x0160)),
            Some(Found::Codec("Windows Media Audio 1"))
        );
        assert_eq!(
            identify(&wave(0x0161)),
            Some(Found::Codec("Windows Media Audio 2"))
        );
        assert_eq!(
            identify(&wave(0x0162)),
            Some(Found::Codec("Windows Media Audio Pro"))
        );
        assert_eq!(
            identify(&wave(0x0163)),
            Some(Found::Codec("Windows Media Audio Lossless"))
        );
    }

    #[test]
    fn a_wmv3_fourcc_is_named_wherever_it_sits() {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(b"\0\0\0\0AVI ");
        bytes.extend_from_slice(&[0u8; 64]);
        bytes.extend_from_slice(b"WMV3");
        assert_eq!(
            identify(&bytes),
            Some(Found::Codec("Windows Media Video 9"))
        );
    }

    #[test]
    fn a_pcm_wave_file_is_not_a_missing_codec() {
        // 0x0001 is ordinary PCM: symphonia reads it, and if it cannot then the
        // stream is unsupported rather than undecodable.
        assert_eq!(identify(&wave(0x0001)), None);
    }

    #[test]
    fn an_unrecognised_stream_is_unsupported_rather_than_undecodable() {
        assert_eq!(identify(b"not a media file at all"), None);
        assert_eq!(
            refused(b"not a media file at all"),
            MF_E_UNSUPPORTED_BYTESTREAM_TYPE
        );
        assert_eq!(refused(&wave(0x0161)), MF_E_TOPO_CODEC_NOT_FOUND);
    }

    #[test]
    fn a_truncated_riff_header_is_not_mistaken_for_a_codec() {
        assert_eq!(identify(b"RIFF"), None);
        assert_eq!(identify(b"RIFF\0\0\0\0WAVE"), None);
        assert_eq!(identify(b"RIFF\0\0\0\0WAVEfmt "), None);
    }
}
