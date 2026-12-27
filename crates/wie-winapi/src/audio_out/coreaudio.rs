//! The one `unsafe` module of the audio path: a raw binding to AudioToolbox's
//! `AudioQueue` output service, which is how WIE's mixed PCM reaches the
//! speakers on macOS, and to its input service, which is the microphone.
//!
//! # Why `AudioQueue` and not a crate
//!
//! WIE's hard constraint is `cargo tree --workspace -i cc` staying empty — the
//! host keeps a *no-C-compilation* property, which is what rules out `cpal`
//! (its macOS backend goes through `coreaudio-sys`, whose bindgen build script
//! needs a clang toolchain). `AudioQueue` is a plain C API in a system
//! framework, so linking it costs `#[link(name = "AudioToolbox", kind =
//! "framework")]` and no build script at all. It also does the two things this
//! path needs for free: it converts WIE's float32 bus to whatever the hardware
//! wants, and it pulls on its own real-time thread, so a guest that never polls
//! audio still hears its sound.
//!
//! # The ownership contract, in one place
//!
//! * `AudioQueueNewOutput` retains nothing of ours except the `user_data`
//!   pointer, which is a `Box<Shared>` this module leaks deliberately.
//! * The queue's callback runs on one of AudioQueue's own threads until
//!   `AudioQueueDispose(.., immediate = true)` returns; that call is the only
//!   point at which the `Box<Shared>` may be reclaimed, which is exactly where
//!   [`Device::drop`] does it.
//! * Every buffer is allocated by the queue (`AudioQueueAllocateBuffer`) and
//!   freed by the queue's disposal; the callback only fills one and hands it
//!   back with `AudioQueueEnqueueBuffer`.
//! * The mixer behind [`Shared`] is an `Arc<Mutex<..>>`, so the callback and
//!   the guest handlers never alias: [`AudioSink`](super::AudioSink) pulls under
//!   the same lock from the tests.
//!
//! `AudioQueue` is documented thread-safe (every function may be called from
//! any thread), which is what the `unsafe impl Send` on [`Device`] records.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use super::microphone::Captured;
use super::{Inner, OUTPUT_CHANNELS, OUTPUT_SAMPLE_RATE, PcmFormat, SampleKind};

/// `OSStatus` — a signed 32-bit status code; `0` is `noErr`.
type OSStatus = i32;
/// `AudioQueueRef` — an opaque queue handle.
type AudioQueueRef = *mut c_void;
/// `AudioQueueBufferRef`.
type AudioQueueBufferRef = *mut AudioQueueBuffer;

/// `AudioStreamBasicDescription` (`CoreAudioTypes.h`).
#[repr(C)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
}

/// `AudioQueueBuffer` (`AudioToolbox/AudioQueue.h`).
#[repr(C)]
struct AudioQueueBuffer {
    audio_data_bytes_capacity: u32,
    audio_data: *mut c_void,
    audio_data_byte_size: u32,
    user_data: *mut c_void,
    packet_description_capacity: u32,
    packet_descriptions: *mut c_void,
    packet_description_count: u32,
}

/// `kAudioFormatLinearPCM` — the four-character code `'lpcm'`.
const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
/// `kAudioFormatFlagIsFloat`.
const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
/// `kAudioFormatFlagIsSignedInteger`.
const K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
/// `kAudioFormatFlagIsPacked`.
const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
/// Bytes one bus frame occupies: two packed `f32` samples.
const BYTES_PER_FRAME: u32 = (OUTPUT_CHANNELS as u32) * 4;
/// Frames per queue buffer: 20 ms at 48 kHz. AudioQueue keeps three of them in
/// flight, so the path's own latency is ~60 ms before the guest's.
const BUFFER_FRAMES: u32 = OUTPUT_SAMPLE_RATE / 50;
/// Buffers kept in flight.
const BUFFER_COUNT: usize = 3;

#[link(name = "AudioToolbox", kind = "framework")]
#[expect(
    unsafe_code,
    reason = "the AudioToolbox C ABI has no safe Rust binding and no safe wrapper crate without a C toolchain"
)]
unsafe extern "C" {
    /// `AudioQueueNewOutput(inFormat, inCallbackProc, inUserData,
    /// inCallbackRunLoop, inCallbackRunLoopMode, inFlags, outAQ)`.
    fn AudioQueueNewOutput(
        format: *const AudioStreamBasicDescription,
        callback: extern "C" fn(*mut c_void, AudioQueueRef, AudioQueueBufferRef),
        user_data: *mut c_void,
        run_loop: *mut c_void,
        run_loop_mode: *mut c_void,
        flags: u32,
        out_queue: *mut AudioQueueRef,
    ) -> OSStatus;
    /// `AudioQueueNewInput`: as `AudioQueueNewOutput`, its callback also gets the
    /// start time and the packets of the buffer.
    fn AudioQueueNewInput(
        format: *const AudioStreamBasicDescription,
        callback: extern "C" fn(
            *mut c_void,
            AudioQueueRef,
            AudioQueueBufferRef,
            *const c_void,
            u32,
            *const c_void,
        ),
        user_data: *mut c_void,
        run_loop: *mut c_void,
        run_loop_mode: *mut c_void,
        flags: u32,
        out_queue: *mut AudioQueueRef,
    ) -> OSStatus;
    /// `AudioQueueAllocateBuffer(inAQ, inBufferByteSize, outBuffer)`.
    fn AudioQueueAllocateBuffer(
        queue: AudioQueueRef,
        byte_size: u32,
        out_buffer: *mut AudioQueueBufferRef,
    ) -> OSStatus;
    /// `AudioQueueEnqueueBuffer(inAQ, inBuffer, inNumPacketDescs,
    /// inPacketDescs)`.
    fn AudioQueueEnqueueBuffer(
        queue: AudioQueueRef,
        buffer: AudioQueueBufferRef,
        packet_description_count: u32,
        packet_descriptions: *const c_void,
    ) -> OSStatus;
    /// `AudioQueueStart(inAQ, inStartTime)`.
    fn AudioQueueStart(queue: AudioQueueRef, start_time: *const c_void) -> OSStatus;
    /// `AudioQueueDispose(inAQ, inImmediate)`.
    fn AudioQueueDispose(queue: AudioQueueRef, immediate: u8) -> OSStatus;
}

/// The mixer handle the callback reaches the sink through.
///
/// Heap-allocated and owned by [`Device`]; AudioQueue holds only the raw
/// pointer, which is why the `Box` outlives the queue's disposal rather than
/// the queue handle.
struct Shared {
    inner: Arc<Mutex<Inner>>,
}

/// A started `AudioQueue` output device.
pub(super) struct Device {
    /// The queue. Never null: [`open`] only builds a `Device` from a successful
    /// creation.
    queue: NonNull<c_void>,
    /// The `Box<Shared>` the callback's `user_data` points at, reclaimed in
    /// [`Device::drop`] after the queue is disposed.
    shared: *mut Shared,
}

// SAFETY: `AudioQueue` is documented thread-safe — the queue may be started,
// stopped, disposed and refilled from any thread, and its callback arrives on
// audio queue's own thread. The pointers this struct holds are opaque handles
// to that thread-safe object, and the `Shared` box is only read under the
// mixer's mutex. Nothing here is a Rust-side alias.
#[expect(
    unsafe_code,
    reason = "the AudioQueue handle is an opaque C pointer that is thread-safe by documentation, not by type"
)]
unsafe impl Send for Device {}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreAudioDevice")
            .field("buffer_frames", &BUFFER_FRAMES)
            .field("buffers", &BUFFER_COUNT)
            .finish()
    }
}

/// Open and start an output device that pulls from `inner`.
///
/// `None` when the host has no usable output device (a headless CI runner, a
/// disabled audio service): the caller then keeps the in-memory sink, which is
/// why a missing device is a warning at most and never a failure.
#[expect(
    unsafe_code,
    reason = "creating the queue, its buffers and its callback wiring is raw AudioToolbox C"
)]
pub(super) fn open(inner: Arc<Mutex<Inner>>) -> Option<Device> {
    // Packed native-endian `f32`, interleaved: the bus format, which the queue
    // converts to whatever the hardware runs at.
    let format = AudioStreamBasicDescription {
        sample_rate: f64::from(OUTPUT_SAMPLE_RATE),
        format_id: K_AUDIO_FORMAT_LINEAR_PCM,
        format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
        bytes_per_packet: BYTES_PER_FRAME,
        frames_per_packet: 1,
        bytes_per_frame: BYTES_PER_FRAME,
        channels_per_frame: OUTPUT_CHANNELS as u32,
        bits_per_channel: 32,
    };
    let shared = Box::into_raw(Box::new(Shared { inner }));
    let mut queue: AudioQueueRef = ptr::null_mut();

    // SAFETY: `format` and `shared` outlive the call (both are locals the queue
    // copies or retains), the callback is a `'static` `extern "C"` function, and
    // `queue` is a valid out-pointer. A null run loop and mode are the
    // documented way to ask for the queue's own callback thread.
    let status = unsafe {
        AudioQueueNewOutput(
            &format,
            output_callback,
            shared.cast(),
            ptr::null_mut(),
            ptr::null_mut(),
            0,
            &mut queue,
        )
    };
    let Some(queue) = NonNull::new(queue).filter(|_| status == 0) else {
        if let Some(unused) = NonNull::new(queue) {
            // SAFETY: a queue we are about to abandon; disposing it releases the
            // CoreAudio allocations it made. No callback can be running: the
            // queue was never started.
            unsafe { AudioQueueDispose(unused.as_ptr(), 1) };
        }
        // SAFETY: the queue never took ownership of the box, so this is its only
        // owner.
        unsafe { drop(Box::from_raw(shared)) };
        tracing::warn!(status, "AudioQueueNewOutput failed");
        return None;
    };

    let device = Device { queue, shared };
    if !device.fill_and_enqueue(BUFFER_COUNT) {
        drop(device);
        return None;
    }
    // SAFETY: `self.queue` is the queue `AudioQueueNewOutput` just created and
    // `Device` has not been dropped, which is the only invalidation point.
    let started = unsafe { AudioQueueStart(device.queue.as_ptr(), ptr::null()) };
    if started != 0 {
        tracing::warn!(started, "AudioQueueStart failed");
        drop(device);
        return None;
    }
    Some(device)
}

/// The queue's callback: refill one played-out buffer from the mixer and hand it
/// back.
///
/// Runs on an AudioQueue thread. Silence is what a starved mixer produces —
/// the device's clock must keep running, so this never waits for the guest.
#[expect(
    unsafe_code,
    reason = "an AudioQueue callback is handed raw pointers the queue owns, and must hand the buffer back"
)]
extern "C" fn output_callback(
    user_data: *mut c_void,
    queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    if user_data.is_null() || buffer.is_null() || queue.is_null() {
        return;
    }
    // SAFETY: `user_data` is the `Box<Shared>` that `open` leaked and that
    // `Device::drop` frees only after `AudioQueueDispose` has returned, so the
    // callback cannot run once it is gone.
    let shared = unsafe { &*user_data.cast::<Shared>() };
    // SAFETY: the queue owns this buffer for the duration of the callback and
    // passes it back to us exactly once per playback; disposing the queue is the
    // only way `buffer` could be freed, and that cannot happen while a callback
    // is running.
    let buffer = unsafe { &mut *buffer };
    if buffer.audio_data.is_null() || buffer.audio_data_bytes_capacity == 0 {
        return;
    }
    let frames = (buffer.audio_data_bytes_capacity / BYTES_PER_FRAME) as usize;
    let mut mixed = vec![0.0f32; frames * OUTPUT_CHANNELS];
    shared
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pull(&mut mixed);
    // SAFETY: `audio_data` points at `audio_data_bytes_capacity` bytes owned by
    // the queue, and `mixed` is exactly `frames * 8` bytes, which is at most the
    // capacity. The two do not overlap: one is the queue's buffer, the other a
    // fresh local vector.
    unsafe {
        ptr::copy_nonoverlapping(
            mixed.as_ptr().cast::<u8>(),
            buffer.audio_data.cast::<u8>(),
            mixed.len() * 4,
        );
    }
    buffer.audio_data_byte_size = (mixed.len() * 4) as u32;
    // SAFETY: `queue` is the live queue that handed us this buffer, and the
    // buffer is filled and no longer referenced by this thread once the call
    // returns. A refill carries no packet descriptions, which is what a
    // constant-bitrate linear PCM stream wants (`inNumPacketDescs = 0`).
    unsafe { AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()) };
}

impl Device {
    /// Allocate `count` buffers, fill them from the mixer and queue them, so the
    /// device has something to play the moment it starts.
    #[expect(
        unsafe_code,
        reason = "allocating, filling and enqueueing AudioQueue buffers is raw C"
    )]
    fn fill_and_enqueue(&self, count: usize) -> bool {
        let byte_size = BUFFER_FRAMES * BYTES_PER_FRAME;
        for _ in 0..count {
            let mut buffer: AudioQueueBufferRef = ptr::null_mut();
            // SAFETY: `self.queue` is live, and the size is the one the queue
            // then reports back through `audio_data_bytes_capacity`.
            let allocated =
                unsafe { AudioQueueAllocateBuffer(self.queue.as_ptr(), byte_size, &mut buffer) };
            if allocated != 0 || buffer.is_null() {
                tracing::warn!(allocated, "AudioQueueAllocateBuffer failed");
                return false;
            }
            // SAFETY: the queue just allocated `buffer`; filling it here is the
            // same operation the callback performs, and the allocation cannot be
            // freed while this `Device` is alive.
            let filled = unsafe { &mut *buffer };
            let frames = (filled.audio_data_bytes_capacity / BYTES_PER_FRAME) as usize;
            let mut mixed = vec![0.0f32; frames * OUTPUT_CHANNELS];
            // SAFETY: `self.shared` is the box this `Device` owns; it is freed in
            // `drop`, which cannot run while `self` is borrowed here.
            let shared = unsafe { &*self.shared };
            shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pull(&mut mixed);
            if filled.audio_data.is_null() {
                return false;
            }
            // SAFETY: same non-overlap and capacity argument as the callback.
            unsafe {
                ptr::copy_nonoverlapping(
                    mixed.as_ptr().cast::<u8>(),
                    filled.audio_data.cast::<u8>(),
                    mixed.len() * 4,
                );
            }
            filled.audio_data_byte_size = (mixed.len() * 4) as u32;
            // SAFETY: `buffer` came from this live queue and is ours until the
            // call returns, after which the queue owns it.
            let enqueued =
                unsafe { AudioQueueEnqueueBuffer(self.queue.as_ptr(), buffer, 0, ptr::null()) };
            if enqueued != 0 {
                tracing::warn!(enqueued, "AudioQueueEnqueueBuffer failed");
                return false;
            }
        }
        true
    }
}

impl Drop for Device {
    #[expect(
        unsafe_code,
        reason = "disposing the queue is what makes reclaiming the callback's box sound, and both are C calls"
    )]
    fn drop(&mut self) {
        // SAFETY: `self.queue` was created by `AudioQueueNewOutput` and is
        // disposed exactly here, once. `immediate = true` stops playback and
        // guarantees no callback is in flight when it returns, which is what
        // makes reclaiming `self.shared` next sound.
        unsafe {
            AudioQueueDispose(self.queue.as_ptr(), 1);
        }
        // SAFETY: `self.shared` came from `Box::into_raw` in `open`, is the only
        // such pointer, and no callback can reach it any more.
        unsafe { drop(Box::from_raw(self.shared)) };
    }
}

/// A recording `AudioQueue`.
pub(super) struct Input {
    queue: NonNull<c_void>,
    /// The `Arc` the callback's `user_data` stands for, given up in `drop`.
    captured: *const Mutex<Captured>,
}

// SAFETY: as for [`Device`], the queue is thread-safe by documentation, and what
// the callback shares with this side is behind a mutex.
#[expect(
    unsafe_code,
    reason = "the AudioQueue handle is an opaque C pointer that is thread-safe by documentation, not by type"
)]
unsafe impl Send for Input {}

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreAudioInput").finish_non_exhaustive()
    }
}

/// Record from the default input device into `captured`. The queue converts to
/// `format`.
#[expect(
    unsafe_code,
    reason = "creating the queue, its buffers and its callback wiring is raw AudioToolbox C"
)]
pub(super) fn open_input(format: PcmFormat, captured: Arc<Mutex<Captured>>) -> Option<Input> {
    let sample_bytes = format.kind.sample_bytes() as u32;
    let frame_bytes = sample_bytes * u32::from(format.channels);
    let kind_flags = match format.kind {
        SampleKind::U8 => 0,
        SampleKind::I16 | SampleKind::I32 => K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER,
        SampleKind::F32 => K_AUDIO_FORMAT_FLAG_IS_FLOAT,
    };
    let description = AudioStreamBasicDescription {
        sample_rate: f64::from(format.sample_rate),
        format_id: K_AUDIO_FORMAT_LINEAR_PCM,
        format_flags: kind_flags | K_AUDIO_FORMAT_FLAG_IS_PACKED,
        bytes_per_packet: frame_bytes,
        frames_per_packet: 1,
        bytes_per_frame: frame_bytes,
        channels_per_frame: u32::from(format.channels),
        bits_per_channel: sample_bytes * 8,
    };
    let captured = Arc::into_raw(captured);
    let mut queue: AudioQueueRef = ptr::null_mut();
    // SAFETY: `description` outlives the call, the callback is `'static`, `queue`
    // is a valid out-pointer, and `captured` stays alive until `Input::drop`.
    let status = unsafe {
        AudioQueueNewInput(
            &description,
            input_callback,
            captured.cast_mut().cast(),
            ptr::null_mut(),
            ptr::null_mut(),
            0,
            &mut queue,
        )
    };
    let Some(queue) = NonNull::new(queue).filter(|_| status == 0) else {
        // SAFETY: no queue was made, so this is the only owner of the count that
        // `Arc::into_raw` left.
        unsafe { drop(Arc::from_raw(captured)) };
        tracing::warn!(status, "AudioQueueNewInput failed");
        return None;
    };
    // From here on, dropping it undoes everything.
    let input = Input { queue, captured };
    let byte_size = (format.sample_rate / 50).max(1) * frame_bytes;
    for _ in 0..BUFFER_COUNT {
        let mut buffer: AudioQueueBufferRef = ptr::null_mut();
        // SAFETY: the queue is live and `buffer` is a valid out-pointer.
        let allocated =
            unsafe { AudioQueueAllocateBuffer(input.queue.as_ptr(), byte_size, &mut buffer) };
        if allocated != 0 || buffer.is_null() {
            tracing::warn!(allocated, "AudioQueueAllocateBuffer failed");
            return None;
        }
        // SAFETY: the queue just allocated `buffer`, and gets it back empty.
        let enqueued =
            unsafe { AudioQueueEnqueueBuffer(input.queue.as_ptr(), buffer, 0, ptr::null()) };
        if enqueued != 0 {
            tracing::warn!(enqueued, "AudioQueueEnqueueBuffer failed");
            return None;
        }
    }
    // SAFETY: the queue is live; a null start time means now.
    let started = unsafe { AudioQueueStart(input.queue.as_ptr(), ptr::null()) };
    if started != 0 {
        tracing::warn!(started, "no microphone: AudioQueueStart failed");
        return None;
    }
    Some(input)
}

/// Keep what one buffer recorded, and hand the buffer back to be filled again.
#[expect(
    unsafe_code,
    reason = "an AudioQueue callback is handed raw pointers the queue owns, and must hand the buffer back"
)]
extern "C" fn input_callback(
    user_data: *mut c_void,
    queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
    _start_time: *const c_void,
    _packet_count: u32,
    _packet_descriptions: *const c_void,
) {
    if user_data.is_null() || buffer.is_null() || queue.is_null() {
        return;
    }
    // SAFETY: `user_data` is the `Arc` that `Input::drop` gives up only after
    // `AudioQueueDispose` has returned, when no callback runs any more.
    let captured = unsafe { &*user_data.cast::<Mutex<Captured>>() };
    // SAFETY: the buffer is ours until it is enqueued again below.
    let (data, len) = unsafe { ((*buffer).audio_data, (*buffer).audio_data_byte_size) };
    if !data.is_null() {
        // SAFETY: the queue filled `len` bytes at `data`, and does not touch them
        // before the buffer is enqueued again.
        let recorded = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len as usize) };
        captured
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(recorded);
    }
    // SAFETY: `queue` is the live queue that handed us this buffer. It refuses
    // the buffer while it is being stopped, which is all right.
    unsafe { AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()) };
}

impl Drop for Input {
    #[expect(
        unsafe_code,
        reason = "disposing the queue is what makes giving up the callback's Arc sound, and both are C calls"
    )]
    fn drop(&mut self) {
        // SAFETY: the queue is live and disposed exactly here, once. `immediate =
        // true` leaves no callback in flight when it returns.
        unsafe { AudioQueueDispose(self.queue.as_ptr(), 1) };
        // SAFETY: the pointer is from `Arc::into_raw` in `open_input`, and no
        // callback can reach it any more.
        unsafe { drop(Arc::from_raw(self.captured)) };
    }
}
