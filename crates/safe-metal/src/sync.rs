//! GPU-side synchronization (`MTLSharedEvent`).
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

use std::fmt;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLCommandBuffer, MTLDevice, MTLEvent, MTLSharedEvent};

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
}
