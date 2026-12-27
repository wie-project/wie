//! Command queues, command buffers and frame pacing.
//!
//! # Encoder ownership
//!
//! Metal allows one encoder per command buffer at a time, and only while that
//! buffer is not yet committed. `begin_encoder` on the buffer claims an
//! "encoder open" flag and returns an `EncoderGuard` that clears the flag when
//! it drops; a second claim while the flag is set fails with
//! [`Error::InvalidArgument`]. The render and blit modules create their
//! encoders from `EncoderGuard::raw` so the flag is always held while an
//! encoder exists, and so `commit` cannot run underneath an unfinished
//! encoder.
//!
//! # Frame pacing
//!
//! [`FramesInFlight`] caps how far the CPU may record ahead of the GPU.

use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandQueue};

use crate::error::{Error, Result};

/// Where a command buffer is in its lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CompletionStatus {
    /// Created but not yet enqueued.
    NotEnqueued,
    /// Enqueued on its queue, not yet committed.
    Enqueued,
    /// Committed to its queue, not yet scheduled.
    Committed,
    /// Scheduled for execution; dependencies resolved.
    Scheduled,
    /// Finished successfully.
    Completed,
    /// Aborted, or finished with an error; see [`CommittedCommandBuffer::error`].
    Error,
    /// A status this crate does not name.
    Unknown,
}

impl CompletionStatus {
    fn from_mtl(status: MTLCommandBufferStatus) -> Self {
        match status {
            MTLCommandBufferStatus::NotEnqueued => Self::NotEnqueued,
            MTLCommandBufferStatus::Enqueued => Self::Enqueued,
            MTLCommandBufferStatus::Committed => Self::Committed,
            MTLCommandBufferStatus::Scheduled => Self::Scheduled,
            MTLCommandBufferStatus::Completed => Self::Completed,
            MTLCommandBufferStatus::Error => Self::Error,
            _ => Self::Unknown,
        }
    }

    /// Whether the buffer has finished, with or without an error.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Error)
    }
}

/// A completion handler handed to this crate, which must run at most once.
type OnceHandler = Mutex<Option<Box<dyn FnOnce(CompletionStatus) + Send>>>;

/// The block signature `addCompletedHandler:` takes.
type CompletedBlock = RcBlock<dyn Fn(NonNull<ProtocolObject<dyn MTLCommandBuffer>>)>;

/// A serial queue of command buffers for one device.
///
/// Safe to share between threads: Metal documents `MTLCommandQueue` as
/// thread-safe.
pub struct CommandQueue {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLCommandQueue>>,
}

/// One batch of GPU work. Encoders are created from it; it is submitted with
/// [`CommandBuffer::commit`].
///
/// # Retained resources
///
/// This crate relies on the command buffer retaining every resource an encoder
/// binds: `retainedReferences` defaults to `true`, this crate creates buffers
/// through the retaining `commandBuffer()` variant and never through
/// `commandBufferWithUnretainedReferences()`, and nothing ever clears the flag.
/// That is what lets [`crate::render::RenderEncoder::set_pipeline`],
/// [`crate::render::RenderEncoder::set_vertex_buffer`] and the blit copies take
/// `&T` instead of borrowing the resource for as long as the submission lives:
/// dropping the Rust wrapper after binding leaves Metal's own reference.
pub struct CommandBuffer {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    encoder_open: Cell<bool>,
}

/// A committed command buffer, waiting on or finished with the GPU work it
/// recorded.
pub struct CommittedCommandBuffer {
    raw: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

/// Proof that a command buffer has no encoder open, held until the encoder is
/// ended.
///
/// Dropping the guard releases the buffer for the next encoder, or for
/// [`CommandBuffer::commit`].
pub(crate) struct EncoderGuard<'a> {
    buffer: &'a CommandBuffer,
}

/// Bounds how many frames the CPU may record ahead of the GPU, so CPU-visible
/// memory a frame wrote is not rewritten while the GPU still reads it.
///
/// Safe to share between threads: [`FramesInFlight::acquire`] is a blocking
/// wait on a condvar, not a spin.
pub struct FramesInFlight {
    inner: Arc<Frames>,
}

/// One acquired frame: an index for the ring buffers of that frame, released
/// when the GPU finishes with it.
///
/// Dropping an unsignalled slot releases it immediately, so an aborted frame
/// cannot starve [`FramesInFlight::acquire`] of slots.
pub struct FrameSlot {
    inner: Arc<Frames>,
    index: usize,
    released: bool,
}

struct Frames {
    max: usize,
    state: Mutex<FrameState>,
    freed: Condvar,
}

struct FrameState {
    available: usize,
    next: usize,
}

impl CommandQueue {
    /// A new, uncommitted command buffer from this queue.
    ///
    /// # Errors
    ///
    /// [`Error::Creation`] when Metal returns no command buffer.
    pub fn command_buffer(&self) -> Result<CommandBuffer> {
        self.raw
            .commandBuffer()
            .map(CommandBuffer::new)
            .ok_or(Error::Creation("command buffer"))
    }

    /// A label Metal shows in its debugger and in error reports.
    pub fn set_label(&self, label: &str) {
        self.raw.setLabel(Some(&NSString::from_str(label)));
    }
}

impl CommandBuffer {
    pub(crate) fn new(raw: Retained<ProtocolObject<dyn MTLCommandBuffer>>) -> Self {
        Self {
            raw,
            encoder_open: Cell::new(false),
        }
    }

    /// A label Metal shows in its debugger and in error reports.
    pub fn set_label(&self, label: &str) {
        self.raw.setLabel(Some(&NSString::from_str(label)));
    }

    /// Register a handler that runs once, on a Metal-owned thread, after the
    /// buffer has finished. Nothing else may be added after
    /// [`CommandBuffer::commit`], so this must be called before it.
    #[expect(
        unsafe_code,
        reason = "Metal takes a completion handler as a raw block pointer, and calls it with a \
                  raw command buffer pointer"
    )]
    pub fn add_completed_handler(&self, handler: impl FnOnce(CompletionStatus) + Send + 'static) {
        // Metal calls the block as `Fn`, but a handler handed to this crate is
        // `FnOnce`; the mutex turns "run once" into a take.
        let pending: OnceHandler = Mutex::new(Some(Box::new(handler)));
        let block: CompletedBlock = RcBlock::new(
            move |buffer: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                let Some(handler) = pending
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .take()
                else {
                    return;
                };
                // SAFETY: Metal passes the command buffer this handler was
                // registered on, which it keeps alive until the handler
                // returns.
                let status = CompletionStatus::from_mtl(unsafe { buffer.as_ref() }.status());
                handler(status);
            },
        );
        // SAFETY: `block` is a copied block whose signature matches
        // `MTLCommandBufferHandler`, and `addCompletedHandler:` retains its own
        // reference before returning, so the block outlives this call.
        unsafe {
            self.raw.addCompletedHandler(RcBlock::as_ptr(&block));
        }
    }

    /// Claim the right to record one encoder, or fail if one is already open.
    ///
    /// The returned guard clears the claim when it drops, so the borrow it
    /// takes also prevents committing a buffer an encoder is still writing to.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when another encoder is open on this buffer.
    pub(crate) fn begin_encoder(&self) -> Result<EncoderGuard<'_>> {
        if self.encoder_open.replace(true) {
            return Err(Error::InvalidArgument(
                "a command buffer holds one encoder at a time",
            ));
        }
        Ok(EncoderGuard { buffer: self })
    }

    /// Reject a command Metal documents as recordable only while the buffer has
    /// no current encoder.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] carrying `what` when an encoder is open.
    pub(crate) fn check_no_open_encoder(&self, what: &'static str) -> Result<()> {
        if self.encoder_open.get() {
            return Err(Error::InvalidArgument(what));
        }
        Ok(())
    }

    /// Commit the recorded work to the GPU. Consuming `self` is what makes
    /// encoding after commit impossible.
    pub fn commit(self) -> CommittedCommandBuffer {
        self.raw.commit();
        CommittedCommandBuffer { raw: self.raw }
    }

    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLCommandBuffer> {
        &self.raw
    }
}

impl EncoderGuard<'_> {
    /// The underlying Metal object, to create this frame's encoder from.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLCommandBuffer> {
        self.buffer.raw()
    }
}

impl Drop for EncoderGuard<'_> {
    fn drop(&mut self) {
        self.buffer.encoder_open.set(false);
    }
}

impl CommittedCommandBuffer {
    /// Block until the GPU has finished this buffer, and report how it finished.
    pub fn wait_until_completed(&self) -> CompletionStatus {
        self.raw.waitUntilCompleted();
        self.status()
    }

    /// Where the buffer is now.
    pub fn status(&self) -> CompletionStatus {
        CompletionStatus::from_mtl(self.raw.status())
    }

    /// Metal's error for a buffer that finished with one.
    pub fn error(&self) -> Option<Error> {
        self.raw
            .error()
            .map(|error| Error::CommandBuffer(error.localizedDescription().to_string()))
    }
}

impl FramesInFlight {
    /// Allow at most `max` frames to be in flight at once.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `max` is zero, which would block
    /// [`FramesInFlight::acquire`] forever.
    pub fn new(max: usize) -> Result<Self> {
        if max == 0 {
            return Err(Error::InvalidArgument(
                "frames in flight must be at least 1",
            ));
        }
        Ok(Self {
            inner: Arc::new(Frames {
                max,
                state: Mutex::new(FrameState {
                    available: max,
                    next: 0,
                }),
                freed: Condvar::new(),
            }),
        })
    }

    /// Take the next frame slot, blocking while `max` frames are in flight.
    pub fn acquire(&self) -> FrameSlot {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while state.available == 0 {
            state = self
                .inner
                .freed
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        state.available -= 1;
        let index = state.next;
        state.next = (state.next + 1) % self.inner.max;
        drop(state);
        FrameSlot {
            inner: Arc::clone(&self.inner),
            index,
            released: false,
        }
    }

    /// How many frames may be in flight at once.
    pub fn max(&self) -> usize {
        self.inner.max
    }

    /// How many slots are free right now.
    pub fn available(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .available
    }
}

impl FrameSlot {
    /// Index of this frame in `0..max`, for the per-frame ring buffers.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Release this slot when `buffer` finishes on the GPU.
    ///
    /// An unsignalled slot is released when it drops instead, so a frame that
    /// never reaches `commit` cannot deadlock the next one.
    pub fn signal_on_completion(&mut self, buffer: &CommandBuffer) {
        if self.released {
            return;
        }
        self.released = true;
        let frames = Arc::clone(&self.inner);
        buffer.add_completed_handler(move |_status| frames.release());
    }
}

impl Drop for FrameSlot {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.inner.release();
    }
}

impl Frames {
    fn release(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.available < self.max {
            state.available += 1;
        }
        drop(state);
        self.freed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Device;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(2);
    const SETTLE: Duration = Duration::from_millis(200);

    fn queue() -> Option<CommandQueue> {
        Device::system_default()
            .ok()
            .and_then(|device| device.new_command_queue().ok())
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn queue_and_frames_are_send_and_sync() {
        assert_send_sync::<CommandQueue>();
        assert_send_sync::<FramesInFlight>();
        assert_send_sync::<FrameSlot>();
    }

    #[test]
    fn empty_command_buffer_completes() {
        let Some(queue) = queue() else {
            return;
        };
        queue.set_label("safe-metal test queue");
        let buffer = queue.command_buffer().expect("command buffer");
        buffer.set_label("empty");
        let committed = buffer.commit();
        committed.wait_until_completed();
        assert_eq!(committed.status(), CompletionStatus::Completed);
        assert!(
            committed.error().is_none(),
            "empty buffer reported an error"
        );
    }

    #[test]
    fn completion_handler_runs_exactly_once() {
        let Some(queue) = queue() else {
            return;
        };
        let buffer = queue.command_buffer().expect("command buffer");
        let runs = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let counter = Arc::clone(&runs);
        buffer.add_completed_handler(move |status| {
            assert_eq!(status, CompletionStatus::Completed);
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });
        let committed = buffer.commit();
        committed.wait_until_completed();
        rx.recv_timeout(TIMEOUT)
            .expect("completion handler never ran");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(
            rx.recv_timeout(SETTLE).is_err(),
            "completion handler ran more than once"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn command_buffers_retain_what_encoders_bind() {
        let Some(queue) = queue() else {
            return;
        };
        let buffer = queue.command_buffer().expect("command buffer");
        // render.rs and blit.rs take `&Buffer` / `&Texture` / `&Pipeline` and drop
        // them while the pass is still recording. That is only sound because the
        // command buffer holds its own reference to each bound resource.
        assert!(
            buffer.raw().retainedReferences(),
            "the crate relies on retainedReferences staying true"
        );
    }

    #[test]
    fn encoder_claim_is_exclusive() {
        let Some(queue) = queue() else {
            return;
        };
        let buffer = queue.command_buffer().expect("command buffer");
        let guard = buffer.begin_encoder().expect("first encoder");
        assert!(
            buffer.begin_encoder().is_err(),
            "a second encoder was allowed while one is open"
        );
        drop(guard);
        assert!(
            buffer.begin_encoder().is_ok(),
            "the encoder flag was not released by the guard"
        );
    }

    #[test]
    fn frames_in_flight_rejects_zero() {
        assert!(FramesInFlight::new(0).is_err());
        assert_eq!(FramesInFlight::new(3).expect("frames").max(), 3);
    }

    #[test]
    fn fourth_acquire_blocks_until_a_slot_frees() {
        let frames = Arc::new(FramesInFlight::new(3).expect("frames"));
        let held: Vec<FrameSlot> = (0..3).map(|_| frames.acquire()).collect();
        assert_eq!(frames.available(), 0);
        assert_eq!(
            held.iter().map(FrameSlot::index).collect::<Vec<_>>(),
            [0, 1, 2]
        );

        let (tx, rx) = mpsc::channel();
        let worker = {
            let frames = Arc::clone(&frames);
            thread::spawn(move || {
                let slot = frames.acquire();
                let _ = tx.send(slot.index());
            })
        };

        assert!(
            rx.recv_timeout(SETTLE).is_err(),
            "the fourth acquire returned while three frames were in flight"
        );
        drop(held);
        let index = rx
            .recv_timeout(TIMEOUT)
            .expect("the fourth acquire stayed blocked");
        assert!(index < 3, "frame index {index} outside 0..3");
        worker.join().expect("worker thread panicked");
    }

    #[test]
    fn dropped_unsignalled_slot_frees_immediately() {
        let frames = Arc::new(FramesInFlight::new(3).expect("frames"));
        for _ in 0..2 {
            let held: Vec<FrameSlot> = (0..3).map(|_| frames.acquire()).collect();
            assert_eq!(frames.available(), 0);
            drop(held);
            assert_eq!(frames.available(), 3, "dropped slots were not released");
        }

        let (tx, rx) = mpsc::channel();
        let worker = {
            let frames = Arc::clone(&frames);
            thread::spawn(move || {
                let slot = frames.acquire();
                let _ = tx.send(slot.index());
            })
        };
        rx.recv_timeout(TIMEOUT)
            .expect("acquire deadlocked after the slots were dropped");
        worker.join().expect("worker thread panicked");
    }

    #[test]
    fn slot_signalled_on_completion_frees_once() {
        let Some(queue) = queue() else {
            return;
        };
        let frames = Arc::new(FramesInFlight::new(1).expect("frames"));
        let mut slot = frames.acquire();
        assert_eq!(frames.available(), 0);
        let buffer = queue.command_buffer().expect("command buffer");
        slot.signal_on_completion(&buffer);
        let committed = buffer.commit();
        committed.wait_until_completed();
        drop(slot);
        assert_eq!(
            frames.available(),
            1,
            "the completion handler did not release"
        );

        let (tx, rx) = mpsc::channel();
        let worker = {
            let frames = Arc::clone(&frames);
            thread::spawn(move || {
                let slot = frames.acquire();
                let _ = tx.send(slot.index());
            })
        };
        rx.recv_timeout(TIMEOUT)
            .expect("the released slot was not handed out again");
        worker.join().expect("worker thread panicked");
    }
}
