//! Submission, and what tells a guest that the GPU is done.
//!
//! `vkQueueSubmit` encodes and returns; Metal calls back when the work is
//! finished. The waits then sleep without the state lock, so the guest's other
//! threads go on. Semaphores need nothing: there is one queue, and Metal runs it
//! in order.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::encode::Encoder;
use super::{
    Fields, HandlerContext, VK_ERROR_DEVICE_LOST, VK_EVENT_RESET, VK_EVENT_SET, VK_NOT_READY,
    VK_SUCCESS, VK_TIMEOUT, VulkanState, WinApiHandlerResult, arg, finish_result, finish_success,
    finish_with_id, offset_of, u32_arg, u64_at,
};

/// Work that takes the GPU longer than this is stuck.
const LONGEST_WAIT: Duration = Duration::from_secs(10);

/// What the GPU has still to finish.
#[derive(Debug, Default)]
pub(crate) struct Timeline {
    in_flight: Mutex<u64>,
    changed: Condvar,
}

impl Timeline {
    fn lock(&self) -> MutexGuard<'_, u64> {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn start(&self) {
        let mut in_flight = self.lock();
        *in_flight = in_flight.saturating_add(1);
    }

    /// Wake the waits. What they look at must be set before.
    pub(crate) fn finish(&self) {
        let mut in_flight = self.lock();
        *in_flight = in_flight.saturating_sub(1);
        self.changed.notify_all();
    }

    /// Sleep until `done`, given the number of submissions still running.
    /// `false` when `limit` passes first.
    pub(crate) fn wait(&self, limit: Duration, done: impl Fn(u64) -> bool) -> bool {
        let deadline = Instant::now() + limit.min(LONGEST_WAIT);
        let mut in_flight = self.lock();
        while !done(*in_flight) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            in_flight = self
                .changed
                .wait_timeout(in_flight, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

/// A `VkFence` or `VkEvent`: set by the GPU's completion or by the guest.
pub(crate) type Flag = Arc<AtomicBool>;

pub(crate) fn is_set(flag: &Flag) -> bool {
    flag.load(Ordering::Acquire)
}

pub(crate) fn set(flag: &Flag, value: bool) {
    flag.store(value, Ordering::Release);
}

// ── Submission ─────────────────────────────────────────────────────────────

/// Encode `buffers` into one Metal command buffer and start it.
fn run(state: &VulkanState, buffers: &[u64], fence: u64) -> Result<(), String> {
    let failed = |error: safe_metal::Error| error.to_string();
    let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
    let commands = gpu.queue().command_buffer().map_err(failed)?;
    let mut encoder = Encoder::new(state, &commands);
    for buffer in buffers {
        encoder.run_buffer(*buffer);
    }
    let finished = encoder.finish();
    let fence = state.fences.get(&fence).cloned();
    let timeline = Arc::clone(&state.timeline);
    commands.add_completed_handler(move |status| {
        if status != safe_metal::command::CompletionStatus::Completed {
            tracing::warn!(target: "wiegui", ?status, "Vulkan: the GPU did not finish a submission");
        }
        for step in finished {
            step.run();
        }
        if let Some(fence) = fence {
            set(&fence, true);
        }
        timeline.finish();
    });
    state.timeline.start();
    crate::gpu::stats::add_command_buffer();
    let _committed = commands.commit();
    Ok(())
}

fn submit(
    ctx: &mut HandlerContext<'_>,
    buffers: &[u64],
    fence: u64,
) -> Result<WinApiHandlerResult> {
    let state: &VulkanState = ctx.state.vulkan();
    let code = match crate::port::releasing(|| run(state, buffers, fence)) {
        Ok(()) => VK_SUCCESS,
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, "Vulkan: submission failed");
            VK_ERROR_DEVICE_LOST
        }
    };
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkQueueSubmit`.
pub(crate) fn handle_vk_queue_submit(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (count, list, fence) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    let mut buffers = Vec::new();
    for index in 0..u64::from(count) {
        let info = Fields::<72>::read(ctx.engine, offset_of(list, index * 72))?;
        for buffer in 0..u64::from(info.u32(40)) {
            buffers.push(u64_at(ctx.engine, info.u64(48), buffer * 8)?);
        }
    }
    submit(ctx, &buffers, fence)
}

/// Handles `vulkan-1.dll!vkQueueSubmit2`.
pub(crate) fn handle_vk_queue_submit2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (count, list, fence) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    let mut buffers = Vec::new();
    for index in 0..u64::from(count) {
        let info = Fields::<64>::read(ctx.engine, offset_of(list, index * 64))?;
        for buffer in 0..u64::from(info.u32(32)) {
            buffers.push(u64_at(ctx.engine, info.u64(40), buffer * 32 + 16)?);
        }
    }
    submit(ctx, &buffers, fence)
}

/// Handles `vulkan-1.dll!vkQueueWaitIdle` and `vkDeviceWaitIdle`.
pub(crate) fn handle_vk_wait_idle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let timeline = Arc::clone(&ctx.state.vulkan().timeline);
    ctx.unlocked(
        move |_| timeline.wait(LONGEST_WAIT, |in_flight| in_flight == 0),
        |ctx, idle| {
            finish_result(
                ctx,
                if idle {
                    VK_SUCCESS
                } else {
                    VK_ERROR_DEVICE_LOST
                },
            )
        },
    )
}

// ── Fences ─────────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateFence`.
pub(crate) fn handle_vk_create_fence(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let signaled = Fields::<24>::read(ctx.engine, info)?.u32(16) & 1 != 0;
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.fences.insert(id, Arc::new(AtomicBool::new(signaled)));
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkResetFences`.
pub(crate) fn handle_vk_reset_fences(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (count, list) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    for index in 0..u64::from(count) {
        let fence = u64_at(ctx.engine, list, index * 8)?;
        if let Some(fence) = ctx.state.vulkan().fences.get(&fence) {
            set(fence, false);
        }
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetFenceStatus`.
pub(crate) fn handle_vk_get_fence_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let fence = arg(ctx.engine, 1)?;
    let ready = ctx.state.vulkan().fences.get(&fence).is_some_and(is_set);
    finish_result(ctx, if ready { VK_SUCCESS } else { VK_NOT_READY })
}

/// Handles `vulkan-1.dll!vkWaitForFences`.
pub(crate) fn handle_vk_wait_for_fences(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (count, list) = (u32_arg(ctx, 1)?, arg(ctx.engine, 2)?);
    let (all, timeout) = (u32_arg(ctx, 3)? != 0, arg(ctx.engine, 4)?);
    let mut fences = Vec::new();
    for index in 0..u64::from(count) {
        let fence = u64_at(ctx.engine, list, index * 8)?;
        fences.extend(ctx.state.vulkan().fences.get(&fence).cloned());
    }
    let done = move || {
        if all {
            fences.iter().all(is_set)
        } else {
            fences.is_empty() || fences.iter().any(is_set)
        }
    };
    if done() {
        return finish_success(ctx);
    }
    if timeout == 0 {
        return finish_result(ctx, VK_TIMEOUT);
    }
    let timeline = Arc::clone(&ctx.state.vulkan().timeline);
    ctx.unlocked(
        move |_| timeline.wait(Duration::from_nanos(timeout), |_| done()),
        |ctx, done| finish_result(ctx, if done { VK_SUCCESS } else { VK_TIMEOUT }),
    )
}

// ── Events ──────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateEvent`.
pub(crate) fn handle_vk_create_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 3)?;
    let state = ctx.state.vulkan();
    let id = state.next_id();
    state.events.insert(id, Flag::default());
    finish_with_id(ctx, out, id)
}

fn set_event(ctx: &mut HandlerContext<'_>, value: bool) -> Result<WinApiHandlerResult> {
    let event = arg(ctx.engine, 1)?;
    if let Some(event) = ctx.state.vulkan().events.get(&event) {
        set(event, value);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkSetEvent`.
pub(crate) fn handle_vk_set_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_event(ctx, true)
}

/// Handles `vulkan-1.dll!vkResetEvent`.
pub(crate) fn handle_vk_reset_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_event(ctx, false)
}

/// Handles `vulkan-1.dll!vkGetEventStatus`.
pub(crate) fn handle_vk_get_event_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let event = arg(ctx.engine, 1)?;
    let ready = ctx.state.vulkan().events.get(&event).is_some_and(is_set);
    finish_result(ctx, if ready { VK_EVENT_SET } else { VK_EVENT_RESET })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wait ends when the completion handler has set the fence, and not before.
    #[test]
    fn a_wait_ends_with_the_submission() {
        let timeline = Arc::new(Timeline::default());
        let fence = Flag::default();
        timeline.start();
        assert!(!timeline.wait(Duration::ZERO, |_| is_set(&fence)));
        let gpu = (Arc::clone(&timeline), Arc::clone(&fence));
        let thread = std::thread::spawn(move || {
            set(&gpu.1, true);
            gpu.0.finish();
        });
        assert!(timeline.wait(LONGEST_WAIT, |_| is_set(&fence)));
        assert!(timeline.wait(LONGEST_WAIT, |in_flight| in_flight == 0));
        thread.join().expect("the thread ends");
    }
}
