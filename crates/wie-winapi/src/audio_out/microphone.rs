//! The host's microphone, recording in a guest stream's own format.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{PcmFormat, coreaudio};

/// Recorded bytes nobody has read yet, oldest first.
#[derive(Debug, Default)]
pub(super) struct Captured {
    bytes: VecDeque<u8>,
    /// Past this many bytes the oldest go.
    limit: usize,
}

impl Captured {
    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend(bytes);
        let excess = self.bytes.len().saturating_sub(self.limit);
        self.bytes.drain(..excess);
    }
}

/// A microphone that records until it is dropped.
#[derive(Debug)]
pub struct Microphone {
    format: PcmFormat,
    captured: Arc<Mutex<Captured>>,
    device: Option<coreaudio::Input>,
}

impl Microphone {
    /// Start recording, `None` when the host has nothing to record with. macOS
    /// asks the user the first time.
    #[must_use]
    pub fn open(format: PcmFormat) -> Option<Self> {
        let mut microphone = Self::without_device(format);
        microphone.device = Some(coreaudio::open_input(
            // One channel, which every microphone has.
            PcmFormat::new(format.sample_rate, 1, format.kind),
            Arc::clone(&microphone.captured),
        )?);
        Some(microphone)
    }

    fn without_device(format: PcmFormat) -> Self {
        let a_second = format.sample_rate as usize * format.kind.sample_bytes();
        Self {
            format,
            captured: Arc::new(Mutex::new(Captured {
                bytes: VecDeque::new(),
                limit: a_second.saturating_mul(10),
            })),
            device: None,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Captured> {
        self.captured.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How long until `frames` frames are there, 0 when they are.
    #[must_use]
    pub fn ms_until(&self, frames: u64) -> u32 {
        let there = self.lock().bytes.len() / self.format.kind.sample_bytes();
        let missing = frames.saturating_sub(there as u64);
        let rate = u64::from(self.format.sample_rate.max(1));
        u32::try_from(missing.saturating_mul(1000).div_ceil(rate)).unwrap_or(u32::MAX >> 1)
    }

    /// Take up to `len` bytes of whole frames, the one channel copied to all of
    /// the stream's.
    #[must_use]
    pub fn read(&self, len: usize) -> Vec<u8> {
        let sample = self.format.kind.sample_bytes();
        let channels = usize::from(self.format.channels.max(1));
        let mut captured = self.lock();
        let frames = (len / (sample * channels)).min(captured.bytes.len() / sample);
        let mono: Vec<u8> = captured.bytes.drain(..frames * sample).collect();
        mono.chunks_exact(sample)
            .flat_map(|frame| std::iter::repeat_n(frame, channels).flatten().copied())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_out::SampleKind;

    #[test]
    fn one_recorded_channel_fills_all_of_the_streams() {
        let microphone = Microphone::without_device(PcmFormat::new(1_000, 2, SampleKind::I16));
        assert_eq!(microphone.ms_until(3), 3);
        microphone.lock().push(&[1, 2, 3, 4, 5]);
        assert_eq!(microphone.ms_until(3), 1);
        assert_eq!(microphone.ms_until(2), 0);
        assert_eq!(microphone.read(4), [1, 2, 1, 2]);
        assert_eq!(microphone.read(100), [3, 4, 3, 4], "half a sample waits");

        let old = vec![0; 20_000];
        microphone.lock().push(&old);
        assert_eq!(microphone.lock().bytes.len(), 20_000, "the oldest go");
    }
}
