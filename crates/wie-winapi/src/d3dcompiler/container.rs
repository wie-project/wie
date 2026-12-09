//! The DXBC container and the chunk tags this compiler writes and reads.
//!
//! ```text
//!   0  "DXBC"
//!   4  checksum[16]
//!  20  version (1)
//!  24  total size
//!  28  chunk count N
//!  32  chunk offset[N]        →  each chunk: FourCC, payload size, payload
//! ```
//!
//! Every chunk starts on a dword boundary and its payload length is the number
//! of bytes after the tag/size pair. [`build`] and [`parse`] are inverses, which
//! is what lets `D3DStripShader` and the blob-part exports rebuild a container
//! from a guest's own bytecode without knowing anything about its chunks.

/// The container magic (offset 0).
pub(super) const DXBC_MAGIC: [u8; 4] = *b"DXBC";
/// Magic (4) + checksum (16) + version (4) + total size (4) + chunk count (4).
pub(super) const HEADER_SIZE: usize = 32;
/// The container version `d3dcompiler` writes into the dword at offset 20.
pub(super) const VERSION: u32 = 1;
/// Every chunk starts on a dword boundary.
pub(super) const CHUNK_ALIGN: usize = 4;
/// A chunk is a 4-byte FourCC followed by a 4-byte payload length.
pub(super) const CHUNK_HEADER_SIZE: usize = 8;

/// Program chunk for shader model 4.x.
pub(super) const TAG_SHDR: [u8; 4] = *b"SHDR";
/// Program chunk for shader model 5.x.
pub(super) const TAG_SHEX: [u8; 4] = *b"SHEX";
/// Input signature (SM 4 and 5).
pub(super) const TAG_ISGN: [u8; 4] = *b"ISGN";
/// Output signature (SM 4 and 5).
pub(super) const TAG_OSGN: [u8; 4] = *b"OSGN";
/// Resource definitions.
pub(super) const TAG_RDEF: [u8; 4] = *b"RDEF";
/// One chunk of a container: its FourCC and its payload.
#[derive(Debug, Clone, Copy)]
pub(super) struct Chunk<'a> {
    pub(super) fourcc: [u8; 4],
    pub(super) payload: &'a [u8],
}

/// Read a little-endian dword, or `None` when the offset is out of range.
pub(super) fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slot = bytes.get(offset..offset.checked_add(4)?)?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(slot);
    Some(u32::from_le_bytes(raw))
}

/// Write a little-endian dword, ignoring an out-of-range offset.
pub(super) fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    if let Some(slot) = bytes.get_mut(offset..offset.saturating_add(4)) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

/// Split a container into its chunks, or `None` when the buffer is not a
/// well-formed container.
pub(super) fn parse(bytes: &[u8]) -> Option<Vec<Chunk<'_>>> {
    if !bytes.starts_with(&DXBC_MAGIC) {
        return None;
    }
    let count = usize::try_from(read_u32(bytes, 28)?).ok()?;
    // The offsets table must fit inside the container; the cap keeps a bogus
    // count from reserving host memory before the first probe fails.
    let mut chunks = Vec::with_capacity(count.min(16));
    for index in 0..count {
        let slot = HEADER_SIZE.checked_add(index.checked_mul(4)?)?;
        let offset = usize::try_from(read_u32(bytes, slot)?).ok()?;
        let fourcc_slot = bytes.get(offset..offset.checked_add(4)?)?;
        let mut fourcc = [0u8; 4];
        fourcc.copy_from_slice(fourcc_slot);
        let len = usize::try_from(read_u32(bytes, offset.checked_add(4)?)?).ok()?;
        let start = offset.checked_add(CHUNK_HEADER_SIZE)?;
        let payload = bytes.get(start..start.checked_add(len)?)?;
        chunks.push(Chunk { fourcc, payload });
    }
    Some(chunks)
}

/// Render a container from `chunks`: header, offsets table, then each chunk
/// padded to a dword boundary.
///
/// The checksum stays zero: it is an MD5 of the container, no MD5 is in this
/// crate's dependency set, and no consumer validates it (`d3dcompiler` recomputes
/// it rather than comparing).
pub(super) fn build(chunks: &[([u8; 4], &[u8])]) -> Vec<u8> {
    let table = chunks.len().saturating_mul(4);
    let mut out = vec![0u8; HEADER_SIZE.saturating_add(table)];
    let mut offsets = Vec::with_capacity(chunks.len());
    for (fourcc, payload) in chunks {
        offsets.push(u32::try_from(out.len()).unwrap_or(u32::MAX));
        let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(payload);
        while !out.len().is_multiple_of(CHUNK_ALIGN) {
            out.push(0);
        }
    }
    if let Some(magic) = out.get_mut(..DXBC_MAGIC.len()) {
        magic.copy_from_slice(&DXBC_MAGIC);
    }
    write_u32(&mut out, 20, VERSION);
    let total = u32::try_from(out.len()).unwrap_or(u32::MAX);
    write_u32(&mut out, 24, total);
    let count = u32::try_from(chunks.len()).unwrap_or(u32::MAX);
    write_u32(&mut out, 28, count);
    for (index, offset) in offsets.iter().enumerate() {
        let slot = HEADER_SIZE.saturating_add(index.saturating_mul(4));
        write_u32(&mut out, slot, *offset);
    }
    out
}

/// The first chunk whose tag is in `tags`.
pub(super) fn find<'a>(chunks: &[Chunk<'a>], tags: &[[u8; 4]]) -> Option<Chunk<'a>> {
    chunks
        .iter()
        .copied()
        .find(|chunk| tags.contains(&chunk.fourcc))
}

/// A chunk FourCC as the four characters `d3dcompiler` echoes in its comment
/// header, with unprintable bytes shown as `?`.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn fourcc_text(fourcc: &[u8; 4]) -> String {
    fourcc
        .iter()
        .map(|&byte| char::from(if byte.is_ascii_graphic() { byte } else { b'?' }))
        .collect()
}

/// A NUL-terminated string at `offset`, empty when the offset is junk.
pub(super) fn cstring(bytes: &[u8], offset: usize) -> String {
    let Some(rest) = bytes.get(offset..) else {
        return String::new();
    };
    let end = rest
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(rest.len());
    String::from_utf8_lossy(&rest[..end]).into_owned()
}

/// Append `text` and its NUL terminator to a chunk payload under construction,
/// returning the offset the string starts at.
pub(super) fn push_cstring(payload: &mut Vec<u8>, text: &str) -> u32 {
    let offset = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    payload.extend_from_slice(text.as_bytes());
    payload.push(0);
    offset
}
