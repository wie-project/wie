//! ISO base media file format (MP4 / M4A / MOV) video track demuxing.
//!
//! `symphonia` reads audio out of MP4; it does not read video tracks out of
//! anything, so the visual `trak` is walked here. This module is the sample
//! table and nothing else: it answers *which bytes are the next frame, when is
//! it presented, and how big is the picture* — the decoding is
//! [`super::h264`]'s problem, and the guest-facing media types are the parent
//! module's.
//!
//! ## What is parsed
//!
//! * `moov` → `trak` → `mdia` → `hdlr`/`mdhd`/`minf` → `stbl`, and `tkhd` for
//!   the presentation size.
//! * `stbl` → `stsd` (the first sample entry: its fourcc, its
//!   `VisualSampleEntry` width/height, and the `avcC` record when it has one),
//!   `stts`, `stsc`, `stsz`, `stco`/`co64` and, when present, `ctts`.
//!
//! Every size and offset is bounds-checked against the buffer it came from, so
//! a truncated or hostile file fails here rather than at a guest-visible
//! dereference. A sample whose bytes fall outside the file drops the track:
//! a partial sample table is not a stream anyone can read.
//!
//! `stss`, `stsd` descriptions other than the first, and edit lists (`elst`)
//! are not applied. That is a stated gap, not an oversight: each of them
//! changes *which* samples are keyframes or *shifts* the track's timeline, and
//! guessing would be worse than the container's own order.

use std::ops::Range;

/// ISO-BMFF sample sizes are counts, and a hostile `stsz` can claim billions.
/// One video track with more samples than this is not a file WIE will index:
/// 200 000 frames is over an hour at 50 fps.
const MAX_SAMPLES: usize = 200_000;

/// One coded sample of a video track, addressed inside the container.
#[derive(Debug, Clone, Copy)]
pub(super) struct IsoSample {
    /// Byte offset of the sample from the start of the file.
    pub offset: u64,
    pub size: u32,
    /// Decode timestamp, in [`IsoVideoTrack::timescale`] units.
    pub dts: u64,
    /// Composition offset: `pts = dts + composition`.
    pub composition: i64,
    pub duration: u32,
}

impl IsoSample {
    /// Presentation timestamp in `timescale` units, never negative.
    pub(super) fn pts(&self) -> u64 {
        let pts = i128::from(self.dts).saturating_add(i128::from(self.composition));
        u64::try_from(pts).unwrap_or(0)
    }
}

/// The first visual track of an MP4 container.
#[derive(Debug, Clone)]
pub(super) struct IsoVideoTrack {
    pub width: u16,
    pub height: u16,
    /// The sample entry's fourcc: `avc1`, `avc3`, `hvc1`, `vp09`, `av01`, …
    pub codec: [u8; 4],
    /// The codec's configuration record — the `AVCDecoderConfigurationRecord`
    /// from `avcC`, the `HEVCDecoderConfigurationRecord` from `hvcC` — and empty
    /// when the sample entry carries none.
    ///
    /// One field for both because it is one concept: the parameter sets a
    /// decoder needs before the first sample. An empty record is how a track
    /// states that it carries its configuration in-band.
    pub extradata: Vec<u8>,
    /// Ticks per second for `dts`, `duration` and `pts`.
    pub timescale: u32,
    /// The track's samples in decode order.
    pub samples: Vec<IsoSample>,
}

impl IsoVideoTrack {
    /// Frame rate as `(numerator, denominator)`, from the sample table's own
    /// delta.
    pub(super) fn frame_rate(&self) -> Option<(u32, u32)> {
        let delta = self.samples.first()?.duration;
        (delta != 0 && self.timescale != 0).then_some((self.timescale, delta))
    }

    /// A sample's presentation time in 100 ns units.
    pub(super) fn pts_100ns(&self, sample: &IsoSample) -> i64 {
        scale_to_100ns(sample.pts(), self.timescale)
    }

    /// A sample's duration in 100 ns units.
    pub(super) fn duration_100ns(&self, sample: &IsoSample) -> i64 {
        scale_to_100ns(u64::from(sample.duration), self.timescale)
    }

    /// Index of the first sample at or after `units` of 100 ns, and its
    /// presentation time in the same unit.
    ///
    /// The table is searched in decode order, which is only presentation order
    /// for a stream without B-frames; a stream that has them still seeks
    /// correctly once frames are reordered, because the target is a *sample*
    /// boundary either way.
    pub(super) fn seek(&self, units: i64) -> Option<(usize, i64)> {
        self.samples
            .iter()
            .position(|sample| self.pts_100ns(sample) >= units)
            .map(|index| {
                let sample = self.samples.get(index);
                (index, sample.map_or(units, |sample| self.pts_100ns(sample)))
            })
    }
}

/// Walk `bytes` as an ISO-BMFF file and return its first visual track.
pub(super) fn open(bytes: &[u8]) -> Option<IsoVideoTrack> {
    let top = children(bytes, 0, bytes.len());
    let moov = top.iter().find(|entry| &entry.kind == b"moov")?;
    let traks = children(bytes, moov.body.start, moov.body.end);
    traks
        .iter()
        .filter(|entry| &entry.kind == b"trak")
        .find_map(|trak| parse_trak(bytes, trak))
}

/// One parsed box: its kind and the range of its payload.
#[derive(Debug, Clone)]
struct IsoBox {
    kind: [u8; 4],
    body: Range<usize>,
}

/// Every box laid out directly in `start..end`.
///
/// A box whose header does not fit, or whose length does not advance, ends the
/// walk: re-reading the same cursor forever is the one failure mode a box
/// walker must not have.
fn children(bytes: &[u8], start: usize, end: usize) -> Vec<IsoBox> {
    let mut out = Vec::new();
    let mut cursor = start;
    while cursor < end {
        let Some((entry, next)) = read_box(bytes, cursor, end) else {
            break;
        };
        out.push(entry);
        if next <= cursor {
            break;
        }
        cursor = next;
    }
    out
}

/// The box starting at `cursor`, clamped to `end`, and where the next one
/// starts.
fn read_box(bytes: &[u8], cursor: usize, end: usize) -> Option<(IsoBox, usize)> {
    let header = bytes.get(cursor..end)?;
    let size = read_be_u32(header, 0)?;
    let kind = read_fourcc(header, 4)?;
    // size 0 means "to the end of the enclosing box", size 1 means a 64-bit
    // length follows the type.
    let (length, header_len) = match size {
        0 => (u64::try_from(end.saturating_sub(cursor)).ok()?, 8usize),
        1 => (read_be_u64(header, 8)?, 16usize),
        other => (u64::from(other), 8usize),
    };
    let next = cursor.checked_add(usize::try_from(length).ok()?)?;
    let body_start = cursor.checked_add(header_len)?.min(end);
    let body_end = next.min(end);
    if body_start > body_end {
        return None;
    }
    Some((
        IsoBox {
            kind,
            body: body_start..body_end,
        },
        next,
    ))
}

/// A box's payload.
fn body<'a>(bytes: &'a [u8], entry: &IsoBox) -> &'a [u8] {
    bytes.get(entry.body.start..entry.body.end).unwrap_or(&[])
}

/// Parse one `trak`, or `None` when it does not describe a visual track.
fn parse_trak(bytes: &[u8], trak: &IsoBox) -> Option<IsoVideoTrack> {
    let kids = children(bytes, trak.body.start, trak.body.end);
    let mdia = kids.iter().find(|entry| &entry.kind == b"mdia")?;
    let media = children(bytes, mdia.body.start, mdia.body.end);

    // `hdlr`'s handler_type follows version/flags and a pre_defined word.
    let hdlr = media.iter().find(|entry| &entry.kind == b"hdlr")?;
    if body(bytes, hdlr).get(8..12)? != b"vide" {
        return None;
    }

    let mdhd = media.iter().find(|entry| &entry.kind == b"mdhd")?;
    let timescale = parse_mdhd(body(bytes, mdhd))?;

    let minf = media.iter().find(|entry| &entry.kind == b"minf")?;
    let minf_kids = children(bytes, minf.body.start, minf.body.end);
    let stbl = minf_kids.iter().find(|entry| &entry.kind == b"stbl")?;
    let table = children(bytes, stbl.body.start, stbl.body.end);

    let stsd = table.iter().find(|entry| &entry.kind == b"stsd")?;
    let entry = parse_stsd(body(bytes, stsd))?;

    let stts = read_child(bytes, &table, b"stts")
        .map(parse_stts)
        .unwrap_or_default();
    let stsc = read_child(bytes, &table, b"stsc")
        .map(parse_stsc)
        .unwrap_or_default();
    let stsz = read_child(bytes, &table, b"stsz").map(parse_stsz)??;
    let chunks = read_child(bytes, &table, b"stco")
        .and_then(|payload| parse_chunk_offsets(payload, false))
        .or_else(|| {
            read_child(bytes, &table, b"co64")
                .and_then(|payload| parse_chunk_offsets(payload, true))
        })?;
    // Without a `ctts` every sample is presented when it is decoded.
    let composition = read_child(bytes, &table, b"ctts")
        .map(parse_ctts)
        .unwrap_or_default();

    let samples = build_samples(bytes.len(), &stsz, &chunks, &stsc, &stts, &composition)?;

    // `tkhd` carries the presentation size; the sample entry carries the coded
    // size. MF's frame size is the one a decoder emits, so prefer the sample
    // entry and fall back to the track header.
    let width = if entry.width != 0 {
        entry.width
    } else {
        kids.iter()
            .find(|candidate| &candidate.kind == b"tkhd")
            .and_then(|tkhd| parse_tkhd(body(bytes, tkhd)))
            .map_or(0, |(width, _)| width)
    };
    let height = if entry.height != 0 {
        entry.height
    } else {
        kids.iter()
            .find(|candidate| &candidate.kind == b"tkhd")
            .and_then(|tkhd| parse_tkhd(body(bytes, tkhd)))
            .map_or(0, |(_, height)| height)
    };
    (width != 0 && height != 0).then_some(IsoVideoTrack {
        width,
        height,
        codec: entry.codec,
        extradata: entry.extradata,
        timescale,
        samples,
    })
}

/// The payload of the first child box of `kind` in the already-walked `table`.
fn read_child<'a>(bytes: &'a [u8], table: &[IsoBox], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let entry = table.iter().find(|entry| &entry.kind == kind)?;
    Some(body(bytes, entry))
}

/// `mdhd` → the media timescale.
fn parse_mdhd(payload: &[u8]) -> Option<u32> {
    // version 0: creation(4) modification(4) timescale(4) duration(4)
    // version 1: creation(8) modification(8) timescale(4) duration(8)
    let offset = if *payload.first()? == 1 { 20 } else { 12 };
    let timescale = read_be_u32(payload, offset)?;
    (timescale != 0).then_some(timescale)
}

/// `tkhd` → the track's display width and height, in whole pixels.
fn parse_tkhd(payload: &[u8]) -> Option<(u16, u16)> {
    // The matrix sits between the layer fields and the size, so the size's
    // offset is version-dependent.
    let offset = if *payload.first()? == 1 { 88 } else { 76 };
    // Both fields are 16.16 fixed point; the integer part is what MF reports.
    let width = read_be_u32(payload, offset)?.checked_shr(16)?;
    let height = read_be_u32(payload, offset + 4)?.checked_shr(16)?;
    let width = u16::try_from(width).ok()?;
    let height = u16::try_from(height).ok()?;
    (width != 0 && height != 0).then_some((width, height))
}

/// The first sample entry of an `stsd` box.
#[derive(Debug, Clone)]
struct SampleEntry {
    codec: [u8; 4],
    width: u16,
    height: u16,
    extradata: Vec<u8>,
}

fn parse_stsd(payload: &[u8]) -> Option<SampleEntry> {
    // version/flags(4) entry_count(4), then the entries.
    let entry_count = read_be_u32(payload, 4)?;
    if entry_count == 0 {
        return None;
    }
    let entries = payload.get(8..)?;
    let size = usize::try_from(read_be_u32(entries, 0)?).ok()?;
    let codec = read_fourcc(entries, 4)?;
    // The entry's own length bounds every offset read below.
    let entry_start = payload.len().checked_sub(entries.len())?;
    let entry_end = entry_start.checked_add(size)?.min(payload.len());
    let entry = payload.get(entry_start..entry_end)?;
    // A `VisualSampleEntry`'s width/height follow the six reserved bytes, the
    // data reference index and the twelve pre_defined/reserved bytes.
    let width = read_be_u16(entry, 32)?;
    let height = read_be_u16(entry, 34)?;
    // The first of `avcC` (H.264) or `hvcC` (HEVC): whichever the sample entry
    // names itself with, it is the one that carries this track's parameter sets.
    let extradata = children(entry, 86.min(entry.len()), entry.len())
        .iter()
        .find(|child| &child.kind == b"avcC" || &child.kind == b"hvcC")
        .map(|child| body(entry, child).to_vec())
        .unwrap_or_default();
    Some(SampleEntry {
        codec,
        width,
        height,
        extradata,
    })
}

/// `stts` → `(sample_count, sample_delta)` runs.
fn parse_stts(payload: &[u8]) -> Vec<(u32, u32)> {
    let count = read_be_u32(payload, 4).unwrap_or(0);
    let mut runs = Vec::new();
    for index in 0..count {
        let base = 8usize.saturating_add(usize::try_from(index).unwrap_or(0).saturating_mul(8));
        let Some(samples) = read_be_u32(payload, base) else {
            break;
        };
        let Some(delta) = read_be_u32(payload, base.saturating_add(4)) else {
            break;
        };
        runs.push((samples, delta));
    }
    runs
}

/// `stsc` → `(first_chunk, samples_per_chunk)` runs, both 1-based.
fn parse_stsc(payload: &[u8]) -> Vec<(u32, u32)> {
    let count = read_be_u32(payload, 4).unwrap_or(0);
    let mut runs = Vec::new();
    for index in 0..count {
        let base = 8usize.saturating_add(usize::try_from(index).unwrap_or(0).saturating_mul(12));
        let Some(first) = read_be_u32(payload, base) else {
            break;
        };
        let Some(per_chunk) = read_be_u32(payload, base.saturating_add(4)) else {
            break;
        };
        // The third field is the sample description index; only the first
        // description is read, so it is not applied.
        runs.push((first, per_chunk));
    }
    runs
}

/// `stsz` → per-sample byte sizes.
///
/// `None` when the table is malformed; `Some(None)` is not a case the caller
/// distinguishes, so the nested `Option` is flattened at the call site.
fn parse_stsz(payload: &[u8]) -> Option<Vec<u32>> {
    let uniform = read_be_u32(payload, 4)?;
    let count = usize::try_from(read_be_u32(payload, 8)?).ok()?;
    if count > MAX_SAMPLES {
        return None;
    }
    if uniform != 0 {
        return Some(vec![uniform; count]);
    }
    let mut sizes = Vec::with_capacity(count);
    for index in 0..count {
        let base = 12usize.saturating_add(index.saturating_mul(4));
        sizes.push(read_be_u32(payload, base)?);
    }
    Some(sizes)
}

/// `stco`/`co64` → 32- or 64-bit chunk offsets from the start of the file.
fn parse_chunk_offsets(payload: &[u8], wide: bool) -> Option<Vec<u64>> {
    let count = usize::try_from(read_be_u32(payload, 4)?).ok()?;
    if count > MAX_SAMPLES {
        return None;
    }
    let stride = if wide { 8 } else { 4 };
    let mut offsets = Vec::with_capacity(count);
    for index in 0..count {
        let base = 8usize.saturating_add(index.saturating_mul(stride));
        let offset = if wide {
            read_be_u64(payload, base)?
        } else {
            u64::from(read_be_u32(payload, base)?)
        };
        offsets.push(offset);
    }
    Some(offsets)
}

/// `ctts` → `(sample_count, composition_offset)` runs.
fn parse_ctts(payload: &[u8]) -> Vec<(u32, i64)> {
    let count = read_be_u32(payload, 4).unwrap_or(0);
    let mut runs = Vec::new();
    for index in 0..count {
        let base = 8usize.saturating_add(usize::try_from(index).unwrap_or(0).saturating_mul(8));
        let Some(samples) = read_be_u32(payload, base) else {
            break;
        };
        // The offset is signed in version 1 and unsigned in version 0; reading
        // it as signed is right for both, because a version-0 offset above
        // 2^31 is not a timestamp anyone means.
        let Some(offset) = read_be_u32(payload, base.saturating_add(4)) else {
            break;
        };
        runs.push((samples, i64::from(offset as i32)));
    }
    runs
}

/// Interleave the sample tables into one sample list.
///
/// `None` when a sample's bytes fall outside `file_len`: a table that
/// addresses past the end of its own file is not a table WIE will hand out.
fn build_samples(
    file_len: usize,
    sizes: &[u32],
    chunks: &[u64],
    stsc: &[(u32, u32)],
    stts: &[(u32, u32)],
    ctts: &[(u32, i64)],
) -> Option<Vec<IsoSample>> {
    if sizes.is_empty() || chunks.is_empty() {
        return None;
    }
    let mut samples = Vec::with_capacity(sizes.len());
    let mut next = 0usize;

    for (chunk_index, chunk_offset) in chunks.iter().enumerate() {
        let chunk_number = u32::try_from(chunk_index).ok()?.checked_add(1)?;
        // The run whose `first_chunk` is the greatest one at or before this
        // chunk describes it.
        let per_chunk = stsc
            .iter()
            .rev()
            .find(|(first, _)| *first <= chunk_number)
            .map_or(1, |(_, per_chunk)| *per_chunk);
        let count = usize::try_from(per_chunk).ok()?;
        let mut offset = *chunk_offset;
        for _ in 0..count {
            let size = *sizes.get(next)?;
            let end = offset.checked_add(u64::from(size))?;
            if end > u64::try_from(file_len).ok()? {
                return None;
            }
            samples.push(IsoSample {
                offset,
                size,
                dts: 0,
                composition: 0,
                duration: 0,
            });
            offset = end;
            next = next.checked_add(1)?;
        }
    }

    // `stts` fills the decode timeline: run k repeats its delta `sample_count`
    // times, each sample's duration being that delta.
    let mut cursor = 0u64;
    let mut index = 0usize;
    for (count, delta) in stts {
        let count = usize::try_from(*count).unwrap_or(0);
        for _ in 0..count {
            let Some(sample) = samples.get_mut(index) else {
                break;
            };
            sample.dts = cursor;
            sample.duration = *delta;
            cursor = cursor.saturating_add(u64::from(*delta));
            index = index.saturating_add(1);
        }
        if index >= samples.len() {
            break;
        }
    }

    // A stream with B-frames states composition offsets; without them
    // presentation order is decode order.
    let mut index = 0usize;
    for (count, offset) in ctts {
        let count = usize::try_from(*count).unwrap_or(0);
        for _ in 0..count {
            let Some(sample) = samples.get_mut(index) else {
                break;
            };
            sample.composition = *offset;
            index = index.saturating_add(1);
        }
        if index >= samples.len() {
            break;
        }
    }

    Some(samples)
}

/// `ticks` of a `timescale`-per-second clock in 100 ns units.
fn scale_to_100ns(ticks: u64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let scaled = u128::from(ticks)
        .saturating_mul(10_000_000)
        .checked_div(u128::from(timescale))
        .unwrap_or(0);
    i64::try_from(scaled).unwrap_or(i64::MAX)
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slot = bytes.get(offset..offset.checked_add(4)?)?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(slot);
    Some(u32::from_be_bytes(raw))
}

fn read_be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slot = bytes.get(offset..offset.checked_add(2)?)?;
    let mut raw = [0u8; 2];
    raw.copy_from_slice(slot);
    Some(u16::from_be_bytes(raw))
}

fn read_be_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let slot = bytes.get(offset..offset.checked_add(8)?)?;
    let mut raw = [0u8; 8];
    raw.copy_from_slice(slot);
    Some(u64::from_be_bytes(raw))
}

fn read_fourcc(bytes: &[u8], offset: usize) -> Option<[u8; 4]> {
    let slot = bytes.get(offset..offset.checked_add(4)?)?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(slot);
    Some(raw)
}

/// A hand-built ISO-BMFF fixture: one `avc1` track whose samples are whatever
/// the caller says they are.
///
/// Shared with the reader's tests in the parent module, which is why it lives
/// here rather than behind each test module's own copy: the box layout is the
/// thing under test, and two builders would drift.
#[cfg(test)]
pub(crate) mod fixture {
    /// One ISO-BMFF box: a 32-bit length, the fourcc, then `payload`.
    pub(crate) fn iso_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        let length = u32::try_from(payload.len().saturating_add(8)).expect("box length fits u32");
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    /// A box with a version/flags word in front of its payload.
    fn full_box(kind: &[u8; 4], version: u8, payload: &[u8]) -> Vec<u8> {
        let mut body = vec![version, 0, 0, 0];
        body.extend_from_slice(payload);
        iso_box(kind, &body)
    }

    /// An `avc1` visual sample entry carrying `avcc` as its decoder config.
    fn avc1_entry(width: u16, height: u16, avcc: &[u8]) -> Vec<u8> {
        // The first 78 bytes are the `VisualSampleEntry` header: six reserved
        // bytes, the data reference index, then the geometry and the compressor
        // name, up to the child boxes.
        let mut payload = vec![0u8; 78];
        payload
            .get_mut(6..8)
            .expect("data reference index")
            .copy_from_slice(&1u16.to_be_bytes());
        payload
            .get_mut(24..26)
            .expect("width field")
            .copy_from_slice(&width.to_be_bytes());
        payload
            .get_mut(26..28)
            .expect("height field")
            .copy_from_slice(&height.to_be_bytes());
        payload
            .get_mut(74..76)
            .expect("depth field")
            .copy_from_slice(&24u16.to_be_bytes());
        if !avcc.is_empty() {
            payload.extend_from_slice(&iso_box(b"avcC", avcc));
        }
        iso_box(b"avc1", &payload)
    }

    /// `stsd` describing one `avc1` entry.
    fn stsd(width: u16, height: u16, avcc: &[u8]) -> Vec<u8> {
        let mut payload = 1u32.to_be_bytes().to_vec();
        payload.extend_from_slice(&avc1_entry(width, height, avcc));
        full_box(b"stsd", 0, &payload)
    }

    /// `stts` with one run: `count` samples of `delta` ticks each.
    fn stts(count: u32, delta: u32) -> Vec<u8> {
        let mut payload = 1u32.to_be_bytes().to_vec();
        payload.extend_from_slice(&count.to_be_bytes());
        payload.extend_from_slice(&delta.to_be_bytes());
        full_box(b"stts", 0, &payload)
    }

    /// `stsc` with one run: every chunk holds `per_chunk` samples.
    fn stsc(per_chunk: u32) -> Vec<u8> {
        let mut payload = 1u32.to_be_bytes().to_vec();
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&per_chunk.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes());
        full_box(b"stsc", 0, &payload)
    }

    /// `stsz` with one uniform sample size.
    fn stsz(size: u32, count: u32) -> Vec<u8> {
        let mut payload = size.to_be_bytes().to_vec();
        payload.extend_from_slice(&count.to_be_bytes());
        full_box(b"stsz", 0, &payload)
    }

    /// `stco` with one chunk at `offset`.
    fn stco(offset: u32) -> Vec<u8> {
        let mut payload = 1u32.to_be_bytes().to_vec();
        payload.extend_from_slice(&offset.to_be_bytes());
        full_box(b"stco", 0, &payload)
    }

    /// A minimal MP4 holding one H.264 track.
    ///
    /// `mdat` comes before `moov` so the chunk offset is known before the header
    /// is written: `moov` is at the end, which is legal and is what every
    /// streamed MP4 does.
    pub(crate) fn mp4_avc1(samples: &[Vec<u8>], avcc: &[u8], width: u16, height: u16) -> Vec<u8> {
        let mut ftyp_payload = Vec::new();
        ftyp_payload.extend_from_slice(b"isom");
        ftyp_payload.extend_from_slice(&512u32.to_be_bytes());
        ftyp_payload.extend_from_slice(b"isomavc1");
        let ftyp = iso_box(b"ftyp", &ftyp_payload);

        let mut media = Vec::new();
        for sample in samples {
            media.extend_from_slice(sample);
        }
        let mdat = iso_box(b"mdat", &media);
        let first_chunk = u32::try_from(ftyp.len().saturating_add(8)).expect("chunk offset");
        let count = u32::try_from(samples.len()).expect("sample count");
        let size = u32::try_from(samples.first().map_or(0, Vec::len)).expect("sample size");
        // A 30 kHz timescale with a 1000-tick delta is exactly 30 fps.
        let delta = 1_000u32;
        let timescale = 30_000u32;

        let mut stbl_payload = Vec::new();
        stbl_payload.extend_from_slice(&stsd(width, height, avcc));
        stbl_payload.extend_from_slice(&stts(count, delta));
        stbl_payload.extend_from_slice(&stsc(count));
        stbl_payload.extend_from_slice(&stsz(size, count));
        stbl_payload.extend_from_slice(&stco(first_chunk));
        let stbl = iso_box(b"stbl", &stbl_payload);

        let mut minf_payload = Vec::new();
        // `hdlr` inside `minf` is optional for a reader that never looks at it;
        // the one that decides track kind lives in `mdia`.
        minf_payload.extend_from_slice(&stbl);
        let minf = iso_box(b"minf", &minf_payload);

        let mut hdlr_payload = 0u32.to_be_bytes().to_vec();
        hdlr_payload.extend_from_slice(b"vide");
        hdlr_payload.extend_from_slice(&[0u8; 12]);
        hdlr_payload.extend_from_slice(b"WIE\0");
        let hdlr = full_box(b"hdlr", 0, &hdlr_payload);

        // version/flags are prepended by `full_box`, so the payload is
        // creation, modification, timescale and duration.
        let mut mdhd_payload = vec![0u8; 16];
        mdhd_payload
            .get_mut(8..12)
            .expect("timescale")
            .copy_from_slice(&timescale.to_be_bytes());
        mdhd_payload
            .get_mut(12..16)
            .expect("duration")
            .copy_from_slice(&delta.saturating_mul(count).to_be_bytes());
        mdhd_payload.extend_from_slice(&[0u8; 4]);
        let mdhd = full_box(b"mdhd", 0, &mdhd_payload);

        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&mdhd);
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&minf);
        let mdia = iso_box(b"mdia", &mdia_payload);

        // `tkhd` is 84 bytes with version/flags; the payload below starts after
        // them, so width and height land at payload offsets 72 and 76.
        let mut tkhd_payload = vec![0u8; 80];
        tkhd_payload
            .get_mut(8..12)
            .expect("track id")
            .copy_from_slice(&1u32.to_be_bytes());
        tkhd_payload
            .get_mut(72..76)
            .expect("width")
            .copy_from_slice(&(u32::from(width) << 16).to_be_bytes());
        tkhd_payload
            .get_mut(76..80)
            .expect("height")
            .copy_from_slice(&(u32::from(height) << 16).to_be_bytes());
        let tkhd = full_box(b"tkhd", 0, &tkhd_payload);

        let mut trak_payload = Vec::new();
        trak_payload.extend_from_slice(&tkhd);
        trak_payload.extend_from_slice(&mdia);
        let trak = iso_box(b"trak", &trak_payload);

        let moov = iso_box(b"moov", &trak);

        let mut out = ftyp;
        out.extend_from_slice(&mdat);
        out.extend_from_slice(&moov);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::mp4_avc1;
    use super::*;

    /// An `avcC` record naming a four-byte NAL prefix and carrying one SPS and
    /// one PPS.
    fn avcc() -> Vec<u8> {
        let mut record = vec![1, 0x42, 0x00, 0x1E, 0xFF, 0xE1];
        record.extend_from_slice(&[0x00, 0x02, 0x67, 0x42]);
        record.push(0x01);
        record.extend_from_slice(&[0x00, 0x01, 0x68]);
        record
    }

    fn sample(payload: u8) -> Vec<u8> {
        // One four-byte-prefixed NAL of two bytes, type 5 (an IDR slice).
        vec![0, 0, 0, 2, 0x65, payload]
    }

    #[test]
    fn an_mp4_video_track_reports_its_geometry_and_samples() {
        let track = open(&mp4_avc1(
            &[sample(0xAA), sample(0xBB), sample(0xCC)],
            &avcc(),
            16,
            16,
        ))
        .expect("the fixture is a visual track");

        assert_eq!(track.codec, *b"avc1");
        assert_eq!((track.width, track.height), (16, 16));
        assert_eq!(track.timescale, 30_000);
        assert_eq!(track.extradata, avcc());
        assert_eq!(track.samples.len(), 3);

        // The sample table is a real index: each sample is six bytes of the
        // container, in order, one 30 fps frame apart — 33.3 ms, or 333 333 of
        // Media Foundation's 100 ns units.
        let first = track.samples.first().expect("first sample");
        assert_eq!(first.size, 6);
        assert_eq!(first.duration, 1_000);
        assert_eq!(track.pts_100ns(first), 0);
        assert_eq!(track.duration_100ns(first), 333_333);
        let second = track.samples.get(1).expect("second sample");
        assert_eq!(second.dts, 1_000);
        assert_eq!(track.pts_100ns(second), 333_333);
        assert_eq!(second.offset, first.offset + 6);
    }

    /// Rename every occurrence of `from` to `to` in a built container.
    ///
    /// Every one: the fixture lists `avc1` as a compatible brand in `ftyp` as
    /// well as naming its sample entry that, and a partial rename would leave the
    /// two disagreeing.
    fn rename(bytes: &mut [u8], from: [u8; 4], to: [u8; 4]) {
        while let Some(index) = bytes.windows(4).position(|window| window == from) {
            bytes[index..index + 4].copy_from_slice(&to);
        }
    }

    #[test]
    fn an_hevc_sample_entry_hands_over_its_hvc_c_record() {
        // The same fixture, renamed: `hvc1` is as long as `avc1` and `hvcC` as
        // long as `avcC`, so the container stays valid and only the codec's
        // name changes.
        let mut bytes = mp4_avc1(&[sample(1)], &avcc(), 16, 16);
        rename(&mut bytes, *b"avc1", *b"hvc1");
        rename(&mut bytes, *b"avcC", *b"hvcC");

        let track = open(&bytes).expect("the fixture is a visual track");
        assert_eq!(track.codec, *b"hvc1");
        // HEVC's parameter sets are the configuration record too: one field
        // carries whichever the sample entry names itself with.
        assert_eq!(track.extradata, avcc());
    }

    #[test]
    fn the_frame_rate_comes_from_the_sample_deltas() {
        let track = open(&mp4_avc1(&[sample(1), sample(2)], &avcc(), 16, 16))
            .expect("the fixture is a visual track");
        assert_eq!(track.frame_rate(), Some((30_000, 1_000)));
    }

    #[test]
    fn seeking_lands_on_the_first_sample_at_or_after_the_target() {
        let track = open(&mp4_avc1(
            &[sample(1), sample(2), sample(3)],
            &avcc(),
            16,
            16,
        ))
        .expect("the fixture is a visual track");
        assert_eq!(track.seek(0), Some((0, 0)));
        assert_eq!(track.seek(1), Some((1, 333_333)));
        assert_eq!(track.seek(333_333), Some((1, 333_333)));
        // Between two sample times: the later one, which is where a decoder can
        // resume without inventing a frame.
        assert_eq!(track.seek(400_000), Some((2, 666_666)));
        assert_eq!(track.seek(10_000_000), None);
    }

    #[test]
    fn an_audio_trak_is_not_a_visual_track() {
        let mut bytes = mp4_avc1(&[sample(1)], &avcc(), 16, 16);
        // Rewrite the handler type from `vide` to `soun`; the walk must stop
        // at the handler rather than guessing from the sample entry.
        let vide = b"vide";
        let position = bytes
            .windows(4)
            .position(|window| window == vide)
            .expect("the fixture carries a video handler");
        bytes
            .get_mut(position..position + 4)
            .expect("handler type")
            .copy_from_slice(b"soun");
        assert!(open(&bytes).is_none());
    }

    #[test]
    fn a_sample_addressing_past_the_end_of_the_file_drops_the_track() {
        let mut bytes = mp4_avc1(&[sample(1)], &avcc(), 16, 16);
        // The chunk offset is the only 32-bit big-endian word that equal to the
        // mdat payload start; inflating every `stco` entry past the file makes
        // the table address bytes that are not there.
        let stco = bytes
            .windows(4)
            .position(|window| window == b"stco")
            .expect("the fixture has a chunk offset table");
        let offset_at = stco + 12;
        bytes
            .get_mut(offset_at..offset_at + 4)
            .expect("chunk offset")
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(open(&bytes).is_none());
    }

    #[test]
    fn a_truncated_file_is_refused_rather_than_read_past() {
        let bytes = mp4_avc1(&[sample(1)], &avcc(), 16, 16);
        // A prefix that ends inside the box table.
        for end in [4usize, 12, 20, 40] {
            assert!(open(bytes.get(..end).unwrap_or(&[])).is_none());
        }
    }
}
