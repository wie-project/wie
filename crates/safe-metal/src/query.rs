//! Occlusion queries and GPU timestamps.
//!
//! Two Metal facilities answer "what did the GPU actually do": the visibility
//! result buffer, which records whether any sample, or how many, passed the
//! depth and stencil tests between two points of a render pass, and the counter
//! sample buffer, whose timestamp samples the CPU reads back after the command
//! buffer completes. They back a D3D occlusion query and a D3D timestamp or
//! disjoint query respectively.
//!
//! # The buffer is described once, at the pass
//!
//! Metal takes the query buffer when the pass is created
//! ([`RenderPassDescriptor::visibility_result_buffer`]) and takes only a
//! *byte offset into it* at each mode change
//! ([`RenderEncoder::set_visibility_result_mode`]). Both halves are here so the
//! offset can be checked against the buffer the pass actually holds — Metal
//! would otherwise write past the end of an allocation the caller sized.
//!
//! # Counters are optional
//!
//! A device that reports no GPU counter set, or none named
//! `MTLCommonCounterSetTimestamp`, cannot sample timestamps at all. Both
//! [`Device::sample_timestamps`] and [`CounterSampleBuffer::new`] report that as
//! [`Error::Unsupported`] rather than handing back zeroes that read as a real
//! measurement.

use std::ffi::c_void;
use std::fmt;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSRange, NSString};
use objc2_metal::{
    MTLCommonCounterSetTimestamp, MTLCounterSampleBuffer, MTLCounterSampleBufferDescriptor,
    MTLCounterSet, MTLDevice, MTLRenderCommandEncoder, MTLStorageMode, MTLTimestamp,
    MTLVisibilityResultMode,
};

use crate::buffer::Buffer;
use crate::device::Device;
use crate::error::{Error, Result, check_range};
use crate::render::{RenderEncoder, RenderPassDescriptor};

/// Bytes one occlusion-query result occupies in the visibility buffer.
///
/// Metal writes a 64-bit counter for both [`VisibilityMode::Boolean`] and
/// [`VisibilityMode::Counting`], so one result per slot, and the slot offset a
/// mode change names must be a multiple of it.
pub const VISIBILITY_SLOT_LEN: u64 = size_of::<u64>() as u64;

/// The label Metal requires on a counter sample buffer descriptor.
const COUNTER_SAMPLE_LABEL: &str = "safe-metal counter samples";

/// Bytes one resolved counter sample occupies: a `u64` timestamp.
const COUNTER_SAMPLE_LEN: u64 = size_of::<u64>() as u64;

/// What a render pass counts between two mode changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VisibilityMode {
    /// Stop counting. The slot keeps the value the last count wrote.
    Disabled,
    /// Write 1 to the slot when any sample passed the tests, 0 otherwise.
    Boolean,
    /// Write how many samples passed the tests.
    Counting,
}

impl VisibilityMode {
    /// The matching Metal mode.
    fn to_mtl(self) -> MTLVisibilityResultMode {
        match self {
            Self::Disabled => MTLVisibilityResultMode::Disabled,
            Self::Boolean => MTLVisibilityResultMode::Boolean,
            Self::Counting => MTLVisibilityResultMode::Counting,
        }
    }
}

/// A `u32` as Metal's `NSUInteger`.
fn to_ns(value: u32) -> Result<usize> {
    usize::try_from(value).map_err(|_| Error::Unsupported("value does not fit in NSUInteger"))
}

/// Apple's name for the timestamp counter set, as a Rust reference.
#[expect(
    unsafe_code,
    reason = "MTLCommonCounterSetTimestamp is an extern static, which Rust cannot prove refers to a valid object"
)]
fn timestamp_counter_set_name() -> &'static NSString {
    // SAFETY: Metal exports this as a `MTLCommonCounterSet const`, that is a
    // pointer to a constant `NSString` owned by the framework and never freed or
    // mutated, so a `'static` reference to it is valid for the process lifetime.
    unsafe { MTLCommonCounterSetTimestamp }
}

impl<'a> RenderPassDescriptor<'a> {
    /// Record occlusion-query results into `buffer`.
    ///
    /// Every pass that counts needs this before [`crate::render::begin`]; a mode
    /// change without it is [`Error::InvalidArgument`] at the encoder. `buffer`
    /// must have room for at least one 64-bit slot
    /// ([`VISIBILITY_SLOT_LEN`]), and the pass keeps at most that much: a
    /// `set_visibility_result_mode` offset past the end is rejected rather than
    /// written.
    pub fn visibility_result_buffer(&mut self, buffer: &'a Buffer) {
        self.visibility = Some(buffer);
    }
}

impl RenderEncoder<'_> {
    /// Start, change or stop counting into `offset` of the pass's visibility
    /// buffer.
    ///
    /// `offset` is in bytes and must be a multiple of [`VISIBILITY_SLOT_LEN`],
    /// which is what makes each slot a whole counter; the slot must also lie
    /// inside the buffer the pass was given.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pass has no visibility buffer, when
    /// the offset is not slot-aligned, or when the pass has already ended, and
    /// [`Error::OutOfBounds`] when the slot reaches past the buffer.
    pub fn set_visibility_result_mode(&mut self, mode: VisibilityMode, offset: u32) -> Result<()> {
        let capacity = self.visibility_capacity().ok_or(Error::InvalidArgument(
            "the render pass has no visibility result buffer",
        ))?;
        let start = u64::from(offset);
        if !start.is_multiple_of(VISIBILITY_SLOT_LEN) {
            return Err(Error::InvalidArgument(
                "a visibility result offset must be a multiple of 8",
            ));
        }
        check_range(
            "visibility result slot",
            start,
            VISIBILITY_SLOT_LEN,
            capacity,
        )?;
        // The pass owns a visibility buffer of `capacity` bytes and the slot
        // `offset..offset + 8` was just checked to fit inside it, which is the
        // whole contract Metal documents for `offset`.
        self.raw_encoder()?
            .setVisibilityResultMode_offset(mode.to_mtl(), to_ns(offset)?);
        Ok(())
    }
}

/// One CPU and one GPU timestamp, sampled as close to each other as Metal can
/// manage.
///
/// Two of these taken before and after a submission give the GPU's own elapsed
/// time without the CPU-side jitter a clock read outside Metal carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timestamps {
    cpu: u64,
    gpu: u64,
}

impl Timestamps {
    /// The CPU clock at the sample, in nanoseconds.
    pub fn cpu(&self) -> u64 {
        self.cpu
    }

    /// The GPU clock at the sample, in GPU timestamp units.
    pub fn gpu(&self) -> u64 {
        self.gpu
    }
}

impl Device {
    /// Sample the CPU and GPU clocks together.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the device reports no GPU counter sets, which
    /// is how a device without timestamp sampling answers this.
    #[expect(
        unsafe_code,
        reason = "sampleTimestamps:gpuTimestamp: writes through two pointers in objc2-metal"
    )]
    pub fn sample_timestamps(&self) -> Result<Timestamps> {
        if self.raw().counterSets().is_none() {
            return Err(Error::Unsupported(
                "this device reports no GPU counter sets",
            ));
        }
        let mut cpu: MTLTimestamp = 0;
        let mut gpu: MTLTimestamp = 0;
        // SAFETY: both pointers come from live locals that outlive the call, and
        // Metal only writes one `MTLTimestamp` (a `u64`) through each.
        unsafe {
            self.raw()
                .sampleTimestamps_gpuTimestamp(NonNull::from(&mut cpu), NonNull::from(&mut gpu));
        }
        Ok(Timestamps { cpu, gpu })
    }
}

/// A buffer Metal writes timestamp samples into (`MTLCounterSampleBuffer`).
///
/// Samples are recorded while encoding and become readable only after the
/// command buffer completes; [`CounterSampleBuffer::resolve`] reads them back as
/// one `u64` per sample.
pub struct CounterSampleBuffer {
    raw: Retained<ProtocolObject<dyn MTLCounterSampleBuffer>>,
    sample_count: u32,
}

impl CounterSampleBuffer {
    /// Create a buffer for `sample_count` timestamp samples.
    ///
    /// The storage is shared, so [`CounterSampleBuffer::resolve`] needs no blit
    /// to copy the samples out, and the buffer is one counter set: the timestamp
    /// set, which is the one a D3D timestamp query reads.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `sample_count` is zero,
    /// [`Error::Unsupported`] when the device has no timestamp counter set, and
    /// [`Error::Creation`] when Metal refuses the buffer.
    #[expect(
        unsafe_code,
        reason = "MTLCounterSampleBufferDescriptor::setSampleCount: is unsafe in objc2-metal"
    )]
    pub fn new(device: &Device, sample_count: u32) -> Result<Self> {
        if sample_count == 0 {
            return Err(Error::InvalidArgument(
                "a counter sample buffer needs at least one sample",
            ));
        }
        let counter_sets = device.raw().counterSets().ok_or(Error::Unsupported(
            "this device reports no GPU counter sets",
        ))?;
        let timestamp_set = timestamp_counter_set_name();
        let counter_set = counter_sets
            .iter()
            .find(|set| set.name().isEqualToString(timestamp_set))
            .ok_or(Error::Unsupported(
                "this device has no timestamp counter set",
            ))?;
        let descriptor = MTLCounterSampleBufferDescriptor::new();
        descriptor.setCounterSet(Some(&counter_set));
        descriptor.setLabel(&NSString::from_str(COUNTER_SAMPLE_LABEL));
        descriptor.setStorageMode(MTLStorageMode::Shared);
        // SAFETY: `sample_count` was checked non-zero and fits in NSUInteger on
        // every Apple target.
        unsafe {
            descriptor.setSampleCount(to_ns(sample_count)?);
        }
        let raw = device
            .raw()
            .newCounterSampleBufferWithDescriptor_error(&descriptor)
            .map_err(|_| Error::Creation("counter sample buffer"))?;
        Ok(Self { raw, sample_count })
    }

    /// How many samples the buffer holds.
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Read every sample the buffer holds, oldest first.
    ///
    /// A sample that Metal could not resolve comes back as
    /// `MTLCounterErrorValue` rather than as an error, which is Metal's choice:
    /// the caller decides whether one bad sample invalidates a query.
    ///
    /// # Errors
    ///
    /// [`Error::Creation`] when Metal returns no data, and
    /// [`Error::InvalidArgument`] when the returned data is not one 64-bit value
    /// per sample.
    #[expect(
        unsafe_code,
        reason = "resolveCounterRange: and NSData's getBytes:length: are both unchecked in objc2"
    )]
    pub fn resolve(&self) -> Result<Vec<u64>> {
        let range = NSRange {
            location: 0,
            length: to_ns(self.sample_count)?,
        };
        // SAFETY: the range asks for exactly the samples the buffer was created
        // with, so Metal reads only slots that were allocated.
        let data = unsafe { self.raw.resolveCounterRange(range) }
            .ok_or(Error::Creation("counter sample resolve"))?;
        let expected = usize::try_from(COUNTER_SAMPLE_LEN)
            .ok()
            .and_then(|len| len.checked_mul(usize::try_from(self.sample_count).ok()?))
            .ok_or(Error::Unsupported("sample count does not fit in memory"))?;
        if data.length() != expected {
            return Err(Error::InvalidArgument(
                "resolved counter data is not one 64-bit value per sample",
            ));
        }
        let mut samples = vec![0u64; usize::try_from(self.sample_count).unwrap_or(0)];
        let pointer = NonNull::new(samples.as_mut_ptr().cast::<c_void>())
            .ok_or(Error::InvalidArgument("sample vector has no address"))?;
        // SAFETY: `pointer` addresses `samples.len() * 8` bytes, which is the
        // `expected` length just compared against the data's own length, and
        // `getBytes:length:` writes exactly that many bytes.
        unsafe { data.getBytes_length(pointer, expected) };
        Ok(samples)
    }
}

impl fmt::Debug for CounterSampleBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CounterSampleBuffer")
            .field("sample_count", &self.sample_count)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{ColorAttachment, begin};
    use crate::texture::{PixelFormat, Texture, TextureDescriptor, TextureUsage};

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    #[test]
    fn one_slot_is_one_64_bit_counter() {
        assert_eq!(VISIBILITY_SLOT_LEN, 8);
    }

    #[test]
    fn a_pass_without_a_visibility_buffer_rejects_a_mode_change() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_usage(TextureUsage::RENDER_TARGET),
        )
        .expect("texture");
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&texture))
            .expect("colour attachment");
        let command_buffer = queue.command_buffer().expect("command buffer");
        let mut encoder = begin(&command_buffer, &pass).expect("render encoder");
        assert!(matches!(
            encoder.set_visibility_result_mode(VisibilityMode::Counting, 0),
            Err(Error::InvalidArgument(_))
        ));
        encoder.end();
    }

    #[test]
    fn a_visibility_pass_checks_the_slot_against_the_buffer() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_usage(TextureUsage::RENDER_TARGET),
        )
        .expect("texture");
        let buffer = Buffer::new(&device, 16, crate::buffer::StorageMode::Shared).expect("buffer");
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&texture))
            .expect("colour attachment");
        pass.visibility_result_buffer(&buffer);
        let command_buffer = queue.command_buffer().expect("command buffer");
        let mut encoder = begin(&command_buffer, &pass).expect("render encoder");
        assert!(
            encoder
                .set_visibility_result_mode(VisibilityMode::Counting, 8)
                .is_ok(),
            "the second slot fits in a 16-byte buffer"
        );
        assert!(matches!(
            encoder.set_visibility_result_mode(VisibilityMode::Counting, 12),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            encoder.set_visibility_result_mode(VisibilityMode::Boolean, 16),
            Err(Error::OutOfBounds { .. })
        ));
        encoder.end();
    }

    #[test]
    fn a_pass_rejects_a_visibility_buffer_shorter_than_one_slot() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_usage(TextureUsage::RENDER_TARGET),
        )
        .expect("texture");
        let buffer = Buffer::new(&device, 4, crate::buffer::StorageMode::Shared).expect("buffer");
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&texture))
            .expect("colour attachment");
        pass.visibility_result_buffer(&buffer);
        let command_buffer = queue.command_buffer().expect("command buffer");
        assert!(matches!(
            begin(&command_buffer, &pass),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn timestamp_sampling_either_works_or_says_it_is_unsupported() {
        let Some(device) = device() else {
            return;
        };
        match device.sample_timestamps() {
            Ok(timestamps) => {
                assert!(
                    timestamps.gpu() != 0 || timestamps.cpu() != 0,
                    "a supported sample returned two zero clocks"
                );
            }
            Err(Error::Unsupported(_)) => {}
            Err(other) => panic!("unexpected failure: {other}"),
        }
    }

    #[test]
    fn a_counter_sample_buffer_rejects_zero_samples() {
        let Some(device) = device() else {
            return;
        };
        assert!(matches!(
            CounterSampleBuffer::new(&device, 0),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn counter_samples_resolve_to_one_value_per_sample() {
        let Some(device) = device() else {
            return;
        };
        let buffer = match CounterSampleBuffer::new(&device, 2) {
            Ok(buffer) => buffer,
            Err(Error::Unsupported(_)) => return,
            Err(other) => panic!("unexpected failure: {other}"),
        };
        assert_eq!(buffer.sample_count(), 2);
        let samples = buffer.resolve().expect("resolve counter samples");
        assert_eq!(
            samples.len(),
            2,
            "resolve did not return one value per sample"
        );
    }
}
