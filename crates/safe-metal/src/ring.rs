//! A per-frame ring allocator over a shared buffer.
//!
//! One [`StorageMode::Shared`] buffer holds `frames` equal regions. A renderer
//! keeps `frames` in flight (see [`crate::command::FramesInFlight`]), calls
//! [`RingBuffer::begin_frame`] with the [`FrameSlot`] it just acquired, and
//! bumps constant data into that slot's region for the frame it is recording.
//!
//! Reusing a region only after its command buffer completed is what keeps a CPU
//! write from racing a GPU read (see the [`crate::buffer`] module docs), and the
//! slot is the proof of that: [`crate::command::FramesInFlight::acquire`] only
//! hands out a slot
//! whose previous frame has finished, so taking a slot rather than a bare index
//! makes the write into a region a previous frame may still read unrepresentable.
//! The slot must outlive the submission — keep it until
//! [`FrameSlot::signal_on_completion`] has been called on the command buffer
//! that reads this region, then let it drop.
//!
//! # Growth
//!
//! A frame that overflows its region makes the ring allocate a **new** buffer
//! with twice the region size and carry the live part of the current region
//! over, so offsets handed out earlier in the same frame still address the same
//! bytes. The old buffer is kept alive — command buffers already committed point
//! into it — until every slot has begun once more, i.e. until `frames` calls to
//! [`RingBuffer::begin_frame`] have happened, which is exactly when the GPU work
//! that could still read it has drained. The region size never shrinks for the
//! life of the ring.

use bytemuck::Pod;

use crate::buffer::{Buffer, StorageMode};
use crate::command::FrameSlot;
use crate::device::Device;
use crate::error::{Error, Result};
use crate::render::IndexRange;

/// Where one allocation landed: bind `ring.buffer()` at `offset` for `len`
/// bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RingAlloc {
    /// Byte offset inside [`RingBuffer::buffer`].
    pub offset: u64,
    /// Length in bytes.
    pub len: u64,
}

/// A `frames`-way ring of shared-buffer regions, one region per frame in
/// flight.
pub struct RingBuffer {
    device: Device,
    frames: usize,
    /// Bytes per frame region. Doubles on overflow, never shrinks.
    region_bytes: u64,
    /// The buffer holding every region: `frames * region_bytes` bytes.
    buffer: Buffer,
    /// Frame slot whose region `used` is measured in.
    slot: usize,
    /// Bytes handed out inside the current region.
    used: u64,
    /// Buffers the GPU may still read, tagged with the `frames_begun` counter at
    /// retirement. Released once every slot has begun again.
    retired: Vec<(u64, Buffer)>,
    /// Count of [`RingBuffer::begin_frame`] calls, for the retirement window.
    frames_begun: u64,
}

impl RingBuffer {
    /// Allocate a ring with `frames` regions of `bytes_per_frame` bytes each.
    pub fn new(device: &Device, bytes_per_frame: u64, frames: usize) -> Result<Self> {
        if bytes_per_frame == 0 {
            return Err(Error::InvalidArgument("ring frame size must be non-zero"));
        }
        if frames == 0 {
            return Err(Error::InvalidArgument("ring needs at least one frame"));
        }
        let buffer = Buffer::new(
            device,
            total_bytes(bytes_per_frame, frames)?,
            StorageMode::Shared,
        )?;
        Ok(Self {
            device: device.clone(),
            frames,
            region_bytes: bytes_per_frame,
            buffer,
            slot: 0,
            used: 0,
            retired: Vec::new(),
            frames_begun: 0,
        })
    }

    /// Reset the ring to the region of `slot`, the frame whose GPU work has
    /// finished.
    ///
    /// Taking the [`FrameSlot`] rather than its index is what ties the write to
    /// the frame: a slot only exists while [`crate::command::FramesInFlight`]
    /// vouches that its previous use has drained, and the caller keeps it alive
    /// until the new frame's command buffer completes
    /// ([`FrameSlot::signal_on_completion`]). Nothing in this module can check
    /// that the slot outlives the submission; that is the one part of the
    /// contract left to the caller.
    ///
    /// Also releases buffers retired long enough ago that no in-flight command
    /// buffer can still reference them.
    pub fn begin_frame(&mut self, slot: &FrameSlot) -> Result<()> {
        self.begin_frame_index(slot.index())
    }

    /// `begin_frame` by index, for tests that exercise the range check and for
    /// code that already holds a validated index.
    fn begin_frame_index(&mut self, slot: usize) -> Result<()> {
        let frames = as_u64(self.frames)?;
        if as_u64(slot)? >= frames {
            return Err(Error::OutOfBounds {
                what: "ring frame slot",
                start: as_u64(slot)?,
                len: 1,
                limit: frames,
            });
        }
        self.slot = slot;
        self.used = 0;
        self.frames_begun = self.frames_begun.saturating_add(1);
        self.retired
            .retain(|(retired_at, _)| self.frames_begun.saturating_sub(*retired_at) < frames);
        Ok(())
    }

    /// Copy `data` into the current region, starting at the next offset whose
    /// position *in the buffer* is a multiple of `align`, and describe where it
    /// landed.
    ///
    /// `align` must be a non-zero power of two; Metal wants 256 for constant
    /// buffers, and the ring does not silently round up to that because vertex
    /// and index data do not need it. The alignment is on
    /// [`RingAlloc::offset`], not on the offset inside the region: a region
    /// starts at `slot * region_bytes`, which need not be a multiple of
    /// `align`, and it is the absolute offset that reaches Metal.
    pub fn alloc<T: Pod>(&mut self, data: &[T], align: u64) -> Result<RingAlloc> {
        if align == 0 || !align.is_power_of_two() {
            return Err(Error::InvalidArgument(
                "ring allocation alignment must be a non-zero power of two",
            ));
        }
        let bytes = bytemuck::cast_slice(data);
        let len = as_u64(bytes.len())?;
        let mut offset = self.aligned_offset(align)?;
        while !fits(offset, len, self.region_bytes) {
            self.grow(align, len)?;
            offset = self.aligned_offset(align)?;
        }
        let end = offset
            .checked_add(len)
            .ok_or_else(|| overflow(offset, len))?;
        self.used = end;
        let landed = RingAlloc {
            offset: self
                .region_start(self.region_bytes)?
                .checked_add(offset)
                .ok_or_else(|| overflow(offset, len))?,
            len,
        };
        if len > 0 {
            self.buffer.write::<u8>(landed.offset, bytes)?;
        }
        Ok(landed)
    }

    /// Upload a 16-bit index list into the current region and return where it
    /// landed together with the vertex range it names.
    ///
    /// This is the pairing that cannot go stale: the range is computed from the
    /// same bytes the allocation holds, so a draw that binds
    /// [`RingAlloc::offset`] of this allocation cannot state a range the buffer
    /// does not honour. Feed both to
    /// [`RenderEncoder::draw_indexed_primitives`](crate::render::RenderEncoder::draw_indexed_primitives).
    ///
    /// Metal requires an index buffer offset that is a multiple of the index
    /// size, which is the alignment the allocation uses.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `indices` is empty, plus what
    /// [`RingBuffer::alloc`] reports.
    pub fn alloc_indices_u16(&mut self, indices: &[u16]) -> Result<(RingAlloc, IndexRange)> {
        let range = IndexRange::of_u16(indices)?;
        let alloc = self.alloc(indices, as_u64(align_of::<u16>())?)?;
        Ok((alloc, range))
    }

    /// Upload a 32-bit index list into the current region and return where it
    /// landed together with the vertex range it names.
    ///
    /// As [`RingBuffer::alloc_indices_u16`], for 32-bit indices.
    pub fn alloc_indices_u32(&mut self, indices: &[u32]) -> Result<(RingAlloc, IndexRange)> {
        let range = IndexRange::of_u32(indices)?;
        let alloc = self.alloc(indices, as_u64(align_of::<u32>())?)?;
        Ok((alloc, range))
    }

    /// The buffer every allocation points into. Bind it together with
    /// [`RingAlloc::offset`].
    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// Where an allocation aligned to `align` may start: the first byte at or
    /// after the region cursor whose offset in the buffer is a multiple of
    /// `align`.
    fn aligned_offset(&self, align: u64) -> Result<u64> {
        let start = self.region_start(self.region_bytes)?;
        let absolute = start
            .checked_add(self.used)
            .ok_or_else(|| overflow(start, self.used))?;
        Ok(round_up(absolute, align)?.saturating_sub(start))
    }

    /// Double the region size until `offset + len` fits, then move to a new
    /// buffer, carrying the live part of the current region across.
    fn grow(&mut self, align: u64, len: u64) -> Result<()> {
        let mut region_bytes = self.region_bytes;
        loop {
            region_bytes = region_bytes
                .checked_mul(2)
                .ok_or_else(|| overflow(self.used, len))?;
            if fits(round_up(self.used, align)?, len, region_bytes) {
                break;
            }
        }
        let new_buffer = Buffer::new(
            &self.device,
            total_bytes(region_bytes, self.frames)?,
            StorageMode::Shared,
        )?;
        if self.used > 0 {
            let old_start = self.region_start(self.region_bytes)?;
            let new_start = self.region_start(region_bytes)?;
            let mut scratch = Vec::new();
            scratch
                .try_reserve_exact(as_usize(self.used)?)
                .map_err(|_| Error::Creation("ring growth scratch"))?;
            scratch.resize(as_usize(self.used)?, 0);
            self.buffer.read::<u8>(old_start, &mut scratch)?;
            new_buffer.write::<u8>(new_start, &scratch)?;
        }
        let old = std::mem::replace(&mut self.buffer, new_buffer);
        self.region_bytes = region_bytes;
        self.retired.push((self.frames_begun, old));
        Ok(())
    }

    /// Byte offset of `slot`'s region in a buffer with `region_bytes` per frame.
    fn region_start(&self, region_bytes: u64) -> Result<u64> {
        let slot = as_u64(self.slot)?;
        slot.checked_mul(region_bytes)
            .ok_or_else(|| overflow(slot, region_bytes))
    }
}

impl std::fmt::Debug for RingBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RingBuffer")
            .field("frames", &self.frames)
            .field("region_bytes", &self.region_bytes)
            .field("slot", &self.slot)
            .field("used", &self.used)
            .field("retired", &self.retired.len())
            .finish_non_exhaustive()
    }
}

/// Whether `offset..offset + len` fits in a region of `region_bytes`.
fn fits(offset: u64, len: u64, region_bytes: u64) -> bool {
    match offset.checked_add(len) {
        Some(end) => end <= region_bytes,
        None => false,
    }
}

fn round_up(value: u64, align: u64) -> Result<u64> {
    let padded = value
        .checked_add(align - 1)
        .ok_or_else(|| overflow(value, align))?;
    padded
        .checked_div(align)
        .and_then(|blocks| blocks.checked_mul(align))
        .ok_or_else(|| overflow(value, align))
}

fn total_bytes(region_bytes: u64, frames: usize) -> Result<u64> {
    let frames = as_u64(frames)?;
    region_bytes
        .checked_mul(frames)
        .ok_or_else(|| overflow(region_bytes, frames))
}

fn overflow(start: u64, len: u64) -> Error {
    Error::OutOfBounds {
        what: "ring allocation",
        start,
        len,
        limit: u64::MAX,
    }
}

fn as_u64(value: usize) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::InvalidArgument("size exceeds u64"))
}

fn as_usize(value: u64) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| Error::InvalidArgument("size does not fit the platform's NSUInteger"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::FramesInFlight;

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    /// Begin a frame on `index` of `ring`, through a real [`FrameSlot`].
    ///
    /// A `FramesInFlight` of `index + 1` slots hands them out in order, so this
    /// acquires and drops its way up to the index the test wants while going
    /// through the same API a renderer uses.
    fn begin_frame(ring: &mut RingBuffer, index: usize) {
        let frames = FramesInFlight::new(index + 1).expect("frames in flight");
        let mut slot = frames.acquire();
        for _ in 0..index {
            drop(slot);
            slot = frames.acquire();
        }
        assert_eq!(slot.index(), index);
        ring.begin_frame(&slot)
            .expect("the frame slot is inside the ring");
    }

    fn read_back(ring: &RingBuffer, alloc: RingAlloc) -> Vec<u8> {
        let mut out = vec![0u8; usize::try_from(alloc.len).unwrap()];
        ring.buffer().read(alloc.offset, &mut out).unwrap();
        out
    }

    #[test]
    fn allocates_on_256_byte_boundaries() {
        let Some(device) = device() else {
            return;
        };
        let mut ring = RingBuffer::new(&device, 1024, 3).unwrap();
        begin_frame(&mut ring, 0);
        let first = ring.alloc(&[1u8; 4], 256).unwrap();
        let second = ring.alloc(&[2u8; 4], 256).unwrap();
        let third = ring.alloc(&[3u8; 4], 256).unwrap();
        assert_eq!(first.offset, 0);
        assert_eq!(second.offset, 256);
        assert_eq!(third.offset, 512);
        assert_eq!(read_back(&ring, first), [1u8; 4]);
        assert_eq!(read_back(&ring, third), [3u8; 4]);
    }

    #[test]
    fn begin_frame_resets_the_slot_cursor() {
        let Some(device) = device() else {
            return;
        };
        let mut ring = RingBuffer::new(&device, 1024, 3).unwrap();
        begin_frame(&mut ring, 1);
        let first = ring.alloc(&[9u8; 8], 256).unwrap();
        assert_eq!(first.offset, 1024);
        begin_frame(&mut ring, 1);
        let reused = ring.alloc(&[9u8; 8], 256).unwrap();
        assert_eq!(reused.offset, 1024);
        begin_frame(&mut ring, 2);
        let other_slot = ring.alloc(&[9u8; 8], 256).unwrap();
        assert_eq!(other_slot.offset, 2048);
    }

    #[test]
    fn growth_doubles_and_keeps_earlier_allocation_readable() {
        let Some(device) = device() else {
            return;
        };
        let mut ring = RingBuffer::new(&device, 256, 2).unwrap();
        assert_eq!(ring.buffer().len(), 512);
        begin_frame(&mut ring, 0);
        let small = ring.alloc(&[7u8; 16], 256).unwrap();
        assert_eq!(small.offset, 0);
        let big = ring.alloc(&[0u8; 512], 256).unwrap();
        assert_eq!(ring.buffer().len(), 2048);
        assert_eq!(big.offset, 256);
        assert_eq!(big.len, 512);
        assert_eq!(read_back(&ring, small), [7u8; 16]);
        assert_eq!(read_back(&ring, big), vec![0u8; 512]);
    }

    #[test]
    fn growth_never_shrinks() {
        let Some(device) = device() else {
            return;
        };
        let mut ring = RingBuffer::new(&device, 256, 2).unwrap();
        begin_frame(&mut ring, 0);
        ring.alloc(&[0u8; 1024], 256).unwrap();
        let grown = ring.buffer().len();
        begin_frame(&mut ring, 1);
        ring.alloc(&[0u8; 8], 256).unwrap();
        assert_eq!(ring.buffer().len(), grown);
    }

    #[test]
    fn slot_out_of_range_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let mut ring = RingBuffer::new(&device, 256, 2).unwrap();
        // The index form is the only way to name a slot no `FramesInFlight`
        // would hand out, which is why the range check stays.
        assert!(matches!(
            ring.begin_frame_index(2),
            Err(Error::OutOfBounds { limit: 2, .. })
        ));
    }

    #[test]
    fn bad_alignment_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let mut ring = RingBuffer::new(&device, 256, 2).unwrap();
        begin_frame(&mut ring, 0);
        assert!(matches!(
            ring.alloc(&[0u8; 4], 0),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            ring.alloc(&[0u8; 4], 3),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn allocation_aligns_the_offset_in_the_buffer_not_the_region() {
        let Some(device) = device() else {
            return;
        };
        // Ten bytes per region, so region 1 starts at byte 10 — not a multiple
        // of the four-byte alignment an index allocation asks for.
        let mut ring = RingBuffer::new(&device, 10, 2).unwrap();
        begin_frame(&mut ring, 1);
        let alloc = ring.alloc(&[0u32; 1], 4).unwrap();
        assert_eq!(alloc.offset, 12, "the offset Metal sees is aligned");
        assert_eq!(alloc.offset % 4, 0);
    }

    #[test]
    fn index_allocations_pair_the_range_with_the_bytes() {
        let Some(device) = device() else {
            return;
        };
        let mut ring = RingBuffer::new(&device, 256, 2).unwrap();
        begin_frame(&mut ring, 0);

        let indices: [u16; 3] = [2, 0, 1];
        let (u16_alloc, u16_range) = ring.alloc_indices_u16(&indices).unwrap();
        assert_eq!((u16_range.min(), u16_range.max()), (0, 2));
        assert_eq!(u16_alloc.len, 6);
        assert_eq!(u16_alloc.offset % 2, 0);
        assert_eq!(
            read_back(&ring, u16_alloc),
            bytemuck::cast_slice::<u16, u8>(&indices)
        );

        let wide: [u32; 2] = [9, 5];
        let (u32_alloc, u32_range) = ring.alloc_indices_u32(&wide).unwrap();
        assert_eq!((u32_range.min(), u32_range.max()), (5, 9));
        assert_eq!(u32_alloc.len, 8);
        assert_eq!(u32_alloc.offset % 4, 0);
        assert_eq!(
            read_back(&ring, u32_alloc),
            bytemuck::cast_slice::<u32, u8>(&wide)
        );

        assert!(matches!(
            ring.alloc_indices_u16(&[]),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            ring.alloc_indices_u32(&[]),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn empty_ring_arguments_are_rejected() {
        let Some(device) = device() else {
            return;
        };
        assert!(RingBuffer::new(&device, 0, 2).is_err());
        assert!(RingBuffer::new(&device, 256, 0).is_err());
    }
}
