//! H.264 decoding for an MP4 video track.
//!
//! Two translations stand between an ISO-BMFF sample and a frame a guest can
//! read, and they are the whole of this module:
//!
//! * **Length-prefixed to Annex-B.** An MP4 sample is a run of NAL units each
//!   prefixed by its own length (`avcC`'s `lengthSizeMinusOne` says how wide);
//!   `rusty_h264`'s decoder reads Annex-B, where the separator is a start code.
//!   The `avcC` record's own SPS and PPS are prepended to every keyframe, so a
//!   seek that lands mid-GOP still has parameter sets in the decoder.
//! * **I420 to NV12.** The decoder produces planar 4:2:0; `MFVideoFormat_NV12`
//!   is that plane pair interleaved, which is the layout a D3D11 texture upload
//!   wants.
//!
//! Reordering B-frames is [`super::ReaderRecord`]'s job, not this module's: a
//! decoder returns one picture per access unit in decode order, and the sample
//! table already knows each one's presentation time.

use std::fmt;

/// Annex-B start code, four bytes — the three-byte form is a prefix of it, and
/// the decoder accepts both.
const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// The NAL length prefix `avcC` names.
const MIN_NAL_LEN: usize = 1;
/// The widest NAL length prefix that can be wider than the start code itself.
const MAX_NAL_LEN: usize = 4;

/// H.264 NAL unit type 5: a coded slice of an IDR picture, i.e. a keyframe.
const NAL_TYPE_IDR: u8 = 5;

/// One H.264 decoder over one track's samples.
pub(super) struct H264Stream {
    decoder: rusty_h264_decoder::Decoder,
    /// SPS and PPS from `avcC`, already Annex-B framed.
    parameter_sets: Vec<u8>,
    nal_len_size: usize,
    /// No keyframe has been fed yet, so the first access unit carries the
    /// parameter sets.
    needs_parameter_sets: bool,
}

/// The underlying decoder is opaque; what is worth printing is how the
/// bitstream is framed.
impl fmt::Debug for H264Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("H264Stream")
            .field("nal_len_size", &self.nal_len_size)
            .field("parameter_sets", &self.parameter_sets.len())
            .finish_non_exhaustive()
    }
}

impl H264Stream {
    /// Open a decoder over `avcC`'s configuration record.
    ///
    /// `None` when the record is truncated or names a three-byte prefix, which
    /// is the one `lengthSizeMinusOne` value the format forbids.
    pub(super) fn open(avcc: &[u8]) -> Option<Self> {
        let (parameter_sets, nal_len_size) = parse_avcc(avcc)?;
        Some(Self {
            decoder: rusty_h264_decoder::Decoder::new(),
            parameter_sets,
            nal_len_size,
            needs_parameter_sets: true,
        })
    }

    /// Decode one access unit, returning its frame as NV12.
    ///
    /// `None` when the unit held no coded picture (a parameter-set-only unit),
    /// or when the decoder rejected it: a stream WIE cannot decode must not
    /// become a frozen frame the guest cannot tell from a real one. A keyframe
    /// is identified by the caller, which knows the sample table.
    pub(super) fn decode(&mut self, access_unit: &[u8], keyframe: bool) -> Option<Vec<u8>> {
        let annex_b = self.annex_b(access_unit, keyframe);
        let frame = self.decoder.decode(&annex_b).ok()??;
        Some(to_nv12(
            frame.width,
            frame.height,
            &frame.y,
            &frame.u,
            &frame.v,
        ))
    }

    /// Whether an access unit contains an IDR slice.
    ///
    /// The sample table does not say: `stss` is optional and WIE does not apply
    /// it, but every encoder writes a keyframe as an IDR, so the NAL type is a
    /// better answer than the table's silence. Reading it also costs one pass
    /// over the length prefixes that [`Self::annex_b`] is about to walk anyway.
    pub(super) fn is_keyframe(&self, access_unit: &[u8]) -> bool {
        let mut cursor = 0usize;
        while let Some(length) = read_prefix(access_unit, cursor, self.nal_len_size) {
            let start = cursor.saturating_add(self.nal_len_size);
            if let Some(header) = access_unit.get(start)
                && (*header & 0x1F) == NAL_TYPE_IDR
            {
                return true;
            }
            cursor = start.saturating_add(length);
        }
        false
    }

    /// Restart from the next keyframe after a seek.
    pub(super) fn reset(&mut self) {
        self.decoder = rusty_h264_decoder::Decoder::new();
        self.needs_parameter_sets = true;
    }

    /// Re-frame one length-prefixed access unit as Annex-B.
    fn annex_b(&mut self, access_unit: &[u8], keyframe: bool) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(access_unit.len().saturating_add(self.parameter_sets.len()));
        if keyframe || self.needs_parameter_sets {
            out.extend_from_slice(&self.parameter_sets);
            self.needs_parameter_sets = false;
        }
        let mut cursor = 0usize;
        while let Some(length) = read_prefix(access_unit, cursor, self.nal_len_size) {
            let start = cursor.saturating_add(self.nal_len_size);
            let end = start.saturating_add(length);
            let Some(nal) = access_unit.get(start..end) else {
                break;
            };
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(nal);
            cursor = end;
        }
        out
    }
}

/// Split an `AVCDecoderConfigurationRecord` into Annex-B parameter sets and the
/// NAL length prefix width.
fn parse_avcc(avcc: &[u8]) -> Option<(Vec<u8>, usize)> {
    // version(1) profile(1) compatibility(1) level(1), then six reserved bits
    // and the 2-bit `lengthSizeMinusOne`.
    let nal_len_size = usize::from(*avcc.get(4)? & 0x03).saturating_add(MIN_NAL_LEN);
    if !(MIN_NAL_LEN..=MAX_NAL_LEN).contains(&nal_len_size) || nal_len_size == 3 {
        return None;
    }
    let mut out = Vec::new();
    let mut cursor = 6usize;
    // The low five bits of byte 5 are the SPS count.
    let sps_count = usize::from(avcc.get(5)? & 0x1F);
    cursor = copy_parameter_sets(avcc, cursor, sps_count, &mut out)?;
    let pps_count = usize::from(*avcc.get(cursor)?);
    cursor = cursor.saturating_add(1);
    copy_parameter_sets(avcc, cursor, pps_count, &mut out)?;
    // An `avc3` track carries its parameter sets in the samples, so an empty
    // record is legal: the bitstream supplies them.
    Some((out, nal_len_size))
}

/// Append `count` two-byte-length-prefixed NAL units from `cursor` to `out`,
/// returning the cursor past them.
fn copy_parameter_sets(
    avcc: &[u8],
    mut cursor: usize,
    count: usize,
    out: &mut Vec<u8>,
) -> Option<usize> {
    for _ in 0..count {
        let length = usize::from(read_be_u16(avcc, cursor)?);
        let start = cursor.checked_add(2)?;
        let end = start.checked_add(length)?;
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(avcc.get(start..end)?);
        cursor = end;
    }
    Some(cursor)
}

/// A little-endian-free big-endian read: ISO-BMFF is big-endian throughout.
fn read_be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slot = bytes.get(offset..offset.checked_add(2)?)?;
    let mut raw = [0u8; 2];
    raw.copy_from_slice(slot);
    Some(u16::from_be_bytes(raw))
}

/// The `width`-byte length prefix at `cursor`, or `None` when it does not fit.
fn read_prefix(bytes: &[u8], cursor: usize, width: usize) -> Option<usize> {
    let slot = bytes.get(cursor..cursor.checked_add(width)?)?;
    Some(slot.iter().fold(0usize, |value, byte| {
        value.saturating_mul(256).saturating_add(usize::from(*byte))
    }))
}

/// Interleave an I420 frame's chroma planes into an NV12 buffer: a full luma
/// plane, then `U V U V …` by row at half resolution.
fn to_nv12(width: usize, height: usize, y: &[u8], u: &[u8], v: &[u8]) -> Vec<u8> {
    let luma = width.saturating_mul(height);
    let chroma_width = width / 2;
    let chroma_height = height / 2;
    let chroma = chroma_width.saturating_mul(chroma_height);
    let mut out = Vec::with_capacity(luma.saturating_add(chroma.saturating_mul(2)));
    out.extend_from_slice(y.get(..luma).unwrap_or(y));
    // A plane shorter than the picture implies is padded rather than panicking:
    // the decoder crops to `width`/`height`, but an odd final row is legal.
    out.resize(luma, 0);
    for row in 0..chroma_height {
        for column in 0..chroma_width {
            let index = row.saturating_mul(chroma_width).saturating_add(column);
            out.push(u.get(index).copied().unwrap_or(128));
            out.push(v.get(index).copied().unwrap_or(128));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal `AVCDecoderConfigurationRecord`: one SPS of two bytes and one
    /// PPS of one byte.
    fn avcc_record(nal_len_size: u8) -> Vec<u8> {
        let mut record = vec![1, 0x42, 0x00, 0x1E, 0xFC | (nal_len_size - 1), 0xE1];
        record.extend_from_slice(&[0x00, 0x02, 0x67, 0x42]);
        record.push(0x01);
        record.extend_from_slice(&[0x00, 0x01, 0x68]);
        record
    }

    #[test]
    fn an_avcc_record_yields_annex_b_parameter_sets() {
        let (sets, width) = parse_avcc(&avcc_record(4)).expect("a well-formed record parses");
        assert_eq!(width, 4);
        assert_eq!(
            sets,
            [&START_CODE[..], &[0x67, 0x42], &START_CODE, &[0x68]].concat()
        );
    }

    #[test]
    fn a_record_with_a_three_byte_prefix_is_refused() {
        assert!(parse_avcc(&avcc_record(3)).is_none());
        assert!(
            parse_avcc(&[1, 0x42]).is_none(),
            "a truncated record has no sets"
        );
    }

    #[test]
    fn a_length_prefixed_unit_becomes_a_start_code_run() {
        let mut stream = H264Stream {
            decoder: rusty_h264_decoder::Decoder::new(),
            parameter_sets: vec![0x00, 0x00, 0x00, 0x01, 0x67],
            nal_len_size: 1,
            needs_parameter_sets: true,
        };
        // Two one-byte length prefixes, each followed by a two-byte NAL.
        let unit = [2u8, 0x65, 0xAA, 2, 0x41, 0xBB];
        let annex_b = stream.annex_b(&unit, false);
        assert_eq!(
            annex_b,
            [
                &[0x00, 0x00, 0x00, 0x01, 0x67][..],
                &[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA],
                &[0x00, 0x00, 0x00, 0x01, 0x41, 0xBB],
            ]
            .concat()
        );
        // The parameter sets ride on the first unit only, until a keyframe.
        let again = stream.annex_b(&unit, false);
        assert_eq!(
            again,
            [&START_CODE[..], &[0x65, 0xAA], &START_CODE, &[0x41, 0xBB]].concat()
        );
        let keyframe = stream.annex_b(&unit, true);
        assert_eq!(keyframe.len(), again.len() + 5);
    }

    #[test]
    fn nv12_interleaves_the_chroma_planes() {
        // 4x2: two luma rows, one chroma row of two samples each.
        let y = [1, 2, 3, 4, 5, 6, 7, 8];
        let u = [10, 11];
        let v = [20, 21];
        let nv12 = to_nv12(4, 2, &y, &u, &v);
        assert_eq!(
            nv12,
            [1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 11, 21],
            "luma plane first, then U V per chroma sample"
        );
    }

    #[test]
    fn a_short_plane_is_padded_rather_than_dropped() {
        let nv12 = to_nv12(2, 2, &[9], &[], &[]);
        assert_eq!(nv12.len(), 4 + 2);
        assert_eq!(nv12.get(..4), Some(&[9u8, 0, 0, 0][..]));
        assert_eq!(nv12.get(4..), Some(&[128u8, 128][..]), "neutral chroma");
    }
}
