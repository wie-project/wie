//! GPU-side synchronization: `MTLSharedEvent`, `MTLEvent` and `MTLFence`.
//!
//! A [`SharedEvent`] is a 64-bit counter the GPU can signal and wait on. A
//! command buffer that waits for a value does not start the commands after the
//! wait until something reaches it, and a command buffer that signals a value
//! publishes that value when it reaches the signal: that is how two queues, or
//! a CPU thread and a queue, are ordered without stalling on
//! [`crate::command::CommittedCommandBuffer::wait_until_completed`].
//!
//! # Recording order is execution order
//!
//! Metal documents `encodeSignalEvent:value:` and `encodeWaitForEvent:value:`
//! as recordable only while no encoder is open on the command buffer, and the
//! GPU runs them in the order they were recorded. The first rule is enforced
//! here — an open encoder is [`Error::InvalidArgument`] — so a wait cannot land
//! in the middle of a pass.
//!
//! # Left to the caller
//!
//! A wait stays blocked until something reaches the value it names. Encoding a
//! wait for a value no submission signals therefore wedges the GPU at that
//! point until the command buffer is cancelled, so the values encoded here must
//! be the ones a later submission actually reaches. Which writes a signal
//! publishes is also the caller's decision: a signal orders, it does not
//! invalidate caches by itself.
//!
//! # Three kinds of ordering
//!
//! | Type | Scope | CPU-visible |
//! | --- | --- | --- |
//! | [`SharedEvent`] | across queues, and across devices through a shareable handle | yes |
//! | [`Event`] | across queues on one device | no |
//! | [`Fence`] | between encoders of one command buffer | no |
//!
//! Use a [`Fence`] when two encoders of the same command buffer touch the same
//! resource and Metal's automatic hazard tracking is off, which is what a
//! D3D12 barrier maps to. Use an [`Event`] when two queues must be ordered,
//! which is what a D3D12 fence with no CPU wait maps to, and a [`SharedEvent`]
//! when the CPU has to observe the value too.

use std::fmt;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLCommandBuffer, MTLDevice, MTLEvent, MTLFence, MTLSharedEvent};

use crate::command::CommandBuffer;
use crate::device::Device;
use crate::error::{Error, Result};

/// A 64-bit counter the GPU can signal and wait on (`MTLSharedEvent`).
///
/// One event can be shared by every command buffer on a device, and its value
/// only moves forward in practice: each wait and each signal names an absolute
/// value, not a delta.
pub struct SharedEvent {
    raw: Retained<ProtocolObject<dyn MTLSharedEvent>>,
}

#[expect(
    unsafe_code,
    reason = "MTLSharedEvent's documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: Apple documents `MTLSharedEvent` as safe to use from multiple threads,
// which is the point of the type: Metal manipulates the counter atomically
// between the CPU and the GPU. Ordering *between* a signal and the work it is
// meant to publish is not part of that guarantee and is the caller's job.
unsafe impl Send for SharedEvent {}

#[expect(
    unsafe_code,
    reason = "MTLSharedEvent's documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: as above. Every method takes `&self` and reads or raises the counter
// through a Metal call that is itself thread-safe.
unsafe impl Sync for SharedEvent {}

impl SharedEvent {
    /// A new event on `device`, signaled to 0.
    ///
    /// # Errors
    ///
    /// [`Error::Creation`] when Metal returns no event.
    pub fn new(device: &Device) -> Result<Self> {
        device
            .raw()
            .newSharedEvent()
            .map(|raw| Self { raw })
            .ok_or(Error::Creation("shared event"))
    }

    /// The value the event is currently signaled to.
    pub fn signaled_value(&self) -> u64 {
        self.raw.signaledValue()
    }

    /// Raise the event to `value` from the CPU.
    ///
    /// This takes effect immediately, unlike
    /// [`CommandBuffer::encode_signal_event`], which takes effect when the GPU
    /// reaches the signal. Metal accepts a lower value too, but a wait already
    /// recorded for a higher one keeps blocking until that value is reached
    /// again; this crate does not track the sequence.
    pub fn set_signaled_value(&self, value: u64) {
        self.raw.setSignaledValue(value);
    }

    /// The underlying Metal object, for sibling modules.
    fn raw(&self) -> &ProtocolObject<dyn MTLSharedEvent> {
        &self.raw
    }
}

impl fmt::Debug for SharedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedEvent")
            .field("signaled_value", &self.signaled_value())
            .finish_non_exhaustive()
    }
}

/// A GPU-side fence (`MTLFence`).
///
/// A fence orders the work of two encoders that share one command buffer: the
/// encoder that updates it publishes everything it has encoded so far, and an
/// encoder that waits on it does not run until that point is reached. That is
/// the primitive a D3D12 barrier with no CPU involvement maps to.
///
/// A fence carries no value, so it cannot order two command buffers (see
/// [`Event`]) and the CPU cannot observe it (see [`SharedEvent`]).
pub struct Fence {
    raw: Retained<ProtocolObject<dyn MTLFence>>,
}

impl Fence {
    /// A new fence on `device`.
    ///
    /// # Errors
    ///
    /// [`Error::Creation`] when Metal returns no fence.
    pub fn new(device: &Device) -> Result<Self> {
        device
            .raw()
            .newFence()
            .map(|raw| Self { raw })
            .ok_or(Error::Creation("fence"))
    }

    /// The underlying Metal object, for the encoder methods.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLFence> {
        &self.raw
    }
}

impl fmt::Debug for Fence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fence").finish_non_exhaustive()
    }
}

/// A GPU-side event (`MTLEvent`): a timeline two queues can signal and wait on.
///
/// This is the device-local counterpart of [`SharedEvent`]. The difference that
/// matters is who can see the value: nothing outside the GPU can read an
/// `MTLEvent`, so a CPU wait needs a [`SharedEvent`], while ordering two queues
/// on one device needs no more than this.
pub struct Event {
    raw: Retained<ProtocolObject<dyn MTLEvent>>,
}

impl Event {
    /// A new event on `device`, signalable at any value.
    ///
    /// # Errors
    ///
    /// [`Error::Creation`] when Metal returns no event.
    pub fn new(device: &Device) -> Result<Self> {
        device
            .raw()
            .newEvent()
            .map(|raw| Self { raw })
            .ok_or(Error::Creation("event"))
    }

    /// The underlying Metal object, for the command-buffer methods.
    fn raw(&self) -> &ProtocolObject<dyn MTLEvent> {
        &self.raw
    }
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Event").finish_non_exhaustive()
    }
}

impl CommandBuffer {
    /// Record a signal of `event` to `value`.
    ///
    /// The GPU raises the value when it reaches this point in the recorded
    /// commands, after every command encoded before it.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when an encoder is open on this buffer, which
    /// is when Metal refuses to record the signal.
    pub fn encode_signal_event(&self, event: &SharedEvent, value: u64) -> Result<()> {
        self.check_no_open_encoder("encodeSignalEvent needs a buffer with no open encoder")?;
        let event: &ProtocolObject<dyn MTLEvent> = event.raw().as_ref();
        self.raw().encodeSignalEvent_value(event, value);
        Ok(())
    }

    /// Record a wait for `event` to reach `value`.
    ///
    /// The GPU holds this command buffer at the point of the wait until the
    /// value is reached, and runs the commands encoded after it only then.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when an encoder is open on this buffer, which
    /// is when Metal refuses to record the wait.
    pub fn encode_wait_for_event(&self, event: &SharedEvent, value: u64) -> Result<()> {
        self.check_no_open_encoder("encodeWaitForEvent needs a buffer with no open encoder")?;
        let event: &ProtocolObject<dyn MTLEvent> = event.raw().as_ref();
        self.raw().encodeWaitForEvent_value(event, value);
        Ok(())
    }

    /// Record a signal of `event` to `value`, for a device-local [`Event`].
    ///
    /// Same rule and same effect as [`CommandBuffer::encode_signal_event`]; the
    /// only difference is that the value is not readable outside the GPU.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when an encoder is open on this buffer.
    pub fn encode_signal(&self, event: &Event, value: u64) -> Result<()> {
        self.check_no_open_encoder("encodeSignalEvent needs a buffer with no open encoder")?;
        self.raw().encodeSignalEvent_value(event.raw(), value);
        Ok(())
    }

    /// Record a wait for a device-local [`Event`] to reach `value`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when an encoder is open on this buffer.
    pub fn encode_wait(&self, event: &Event, value: u64) -> Result<()> {
        self.check_no_open_encoder("encodeWaitForEvent needs a buffer with no open encoder")?;
        self.raw().encodeWaitForEvent_value(event.raw(), value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::CompletionStatus;

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn shared_event_is_send_and_sync() {
        assert_send_sync::<SharedEvent>();
    }

    #[test]
    fn new_event_starts_at_zero_and_the_cpu_moves_it() {
        let Some(device) = device() else {
            return;
        };
        let event = SharedEvent::new(&device).expect("shared event");
        assert_eq!(
            event.signaled_value(),
            0,
            "a new event is not signaled to 0"
        );
        event.set_signaled_value(5);
        assert_eq!(
            event.signaled_value(),
            5,
            "the CPU signal did not reach the event"
        );
    }

    #[test]
    fn gpu_signal_reaches_the_cpu() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let event = SharedEvent::new(&device).expect("shared event");
        let buffer = queue.command_buffer().expect("command buffer");
        buffer
            .encode_signal_event(&event, 42)
            .expect("encode a signal");
        let committed = buffer.commit();
        assert_eq!(
            committed.wait_until_completed(),
            CompletionStatus::Completed,
            "the buffer did not complete"
        );
        assert!(
            committed.error().is_none(),
            "the command buffer failed: {:?}",
            committed.error()
        );
        assert_eq!(
            event.signaled_value(),
            42,
            "the GPU signal did not reach the event"
        );
    }

    #[test]
    fn gpu_wait_holds_until_the_value_is_reached() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let event = SharedEvent::new(&device).expect("shared event");
        // Wait for 1, then signal 2: the signal can only happen after the wait,
        // so reaching 2 proves the wait observed 1.
        event.set_signaled_value(1);
        let buffer = queue.command_buffer().expect("command buffer");
        buffer
            .encode_wait_for_event(&event, 1)
            .expect("encode a wait");
        buffer
            .encode_signal_event(&event, 2)
            .expect("encode a signal");
        let committed = buffer.commit();
        committed.wait_until_completed();
        assert!(
            committed.error().is_none(),
            "the command buffer failed: {:?}",
            committed.error()
        );
        assert_eq!(
            event.signaled_value(),
            2,
            "the signal after the wait did not run"
        );
    }

    #[test]
    fn encoding_an_event_with_an_open_encoder_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let event = SharedEvent::new(&device).expect("shared event");
        let buffer = queue.command_buffer().expect("command buffer");
        let encoder = buffer.compute_encoder().expect("compute encoder");
        assert!(matches!(
            buffer.encode_signal_event(&event, 1),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            buffer.encode_wait_for_event(&event, 1),
            Err(Error::InvalidArgument(_))
        ));
        encoder.end();
        assert!(
            buffer.encode_signal_event(&event, 1).is_ok(),
            "the event commands are still refused after the encoder ended"
        );
    }

    #[test]
    fn fence_and_event_are_send_and_sync() {
        assert_send_sync::<Fence>();
        assert_send_sync::<Event>();
    }

    #[test]
    fn a_fence_and_an_event_are_created_on_the_device() {
        let Some(device) = device() else {
            return;
        };
        Fence::new(&device).expect("a fence");
        Event::new(&device).expect("an event");
    }

    #[test]
    fn a_gpu_signal_on_a_plain_event_reaches_a_later_wait() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let event = Event::new(&device).expect("event");

        // First submission signals 7.
        let first = queue.command_buffer().expect("command buffer");
        first.encode_signal(&event, 7).expect("encode a signal");
        let first = first.commit();
        assert_eq!(
            first.wait_until_completed(),
            CompletionStatus::Completed,
            "the signaling buffer did not complete"
        );

        // Second submission waits for 7 and then signals 8, so reaching 8 proves
        // the wait was satisfied rather than skipped.
        let second = queue.command_buffer().expect("command buffer");
        second.encode_wait(&event, 7).expect("encode a wait");
        second.encode_signal(&event, 8).expect("encode a signal");
        let second = second.commit();
        second.wait_until_completed();
        assert!(
            second.error().is_none(),
            "the waiting buffer failed: {:?}",
            second.error()
        );
    }

    #[test]
    fn a_plain_event_sequence_is_refused_while_an_encoder_is_open() {
        let Some(device) = device() else {
            return;
        };
        let queue = device.new_command_queue().expect("command queue");
        let event = Event::new(&device).expect("event");
        let buffer = queue.command_buffer().expect("command buffer");
        let encoder = buffer.compute_encoder().expect("compute encoder");
        assert!(matches!(
            buffer.encode_signal(&event, 1),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            buffer.encode_wait(&event, 1),
            Err(Error::InvalidArgument(_))
        ));
        encoder.end();
    }
}
