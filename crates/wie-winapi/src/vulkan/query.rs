//! `VkQueryPool` — occlusion, timestamps and pipeline statistics.
//!
//! # Three query types, two of them real
//!
//! - **Occlusion.** A pool owns a `StorageMode::Shared` Metal buffer, one
//!   `u64` slot per query. A render scope attaches it as the pass's visibility
//!   result buffer and `vkCmdBeginQuery` switches Metal's counting mode on at
//!   that slot, so the number a guest reads is the number of samples that
//!   passed the depth and stencil tests between the two calls.
//! - **Timestamps.** Metal's counterpart is `MTLCounterSampleBuffer`, which
//!   `safe_metal` exposes but `MTLRenderCommandEncoder` has no
//!   `sampleCountersInBuffer` binding for, so a timestamp is the host's
//!   monotonic clock read when the submission executes. That is the same
//!   nanosecond-resolution CPU clock the D3D12 path reports, and it is honest
//!   about what it measures: the moment the command reached the queue, not the
//!   moment the GPU's counter was sampled mid-pass.
//! - **Pipeline statistics.** Counted on the host from the draws a scope
//!   recorded (vertices, primitives, vertex invocations). The counters Metal
//!   has no query for — clipping, tessellation — stay zero, which reads as
//!   "this host did not count that" rather than as a measurement of nothing.
//!
//! # Availability
//!
//! Vulkan separates "the result is ready" from "the result is zero". A query is
//! available once a submission has executed the command that produced it, which
//! this host knows exactly (submission is synchronous), so
//! `vkGetQueryPoolResults` answers `VK_NOT_READY` only for a query no
//! submission has run. `VK_QUERY_RESULT_WAIT_BIT` therefore always succeeds,
//! because the queue is already idle.

use anyhow::Result;

use super::command::Recorded;
use super::{
    HandlerContext, VK_ERROR_INITIALIZATION_FAILED, VK_ERROR_OUT_OF_HOST_MEMORY, VK_NOT_READY,
    VK_SUCCESS, WinApiHandlerResult, arg, finish_result, finish_success, offset_of, u32_at,
};

/// `VK_QUERY_TYPE_OCCLUSION`.
pub(crate) const TYPE_OCCLUSION: u32 = 0;
/// `VK_QUERY_TYPE_TIMESTAMP`.
pub(crate) const TYPE_TIMESTAMP: u32 = 1;
/// `VK_QUERY_TYPE_PIPELINE_STATISTICS`.
pub(crate) const TYPE_PIPELINE_STATISTICS: u32 = 2;

/// How many `u64` a pipeline-statistics query reports.
const STATISTIC_COUNT: usize = super::graphics::STATISTIC_COUNT;

/// Bytes one occlusion result occupies in the Metal visibility buffer.
pub(crate) const OCCLUSION_SLOT_LEN: u64 = 8;

/// `VK_QUERY_RESULT_64_BIT`.
const RESULT_64_BIT: u32 = 8;
/// `VK_QUERY_RESULT_WITH_AVAILABILITY_BIT`.
const RESULT_WITH_AVAILABILITY: u32 = 2;
/// `VK_QUERY_RESULT_WAIT_BIT`.
const RESULT_WAIT: u32 = 1;

/// One `VkQueryPool`.
#[derive(Debug)]
pub(crate) struct QueryPool {
    /// `VkQueryType`.
    pub(crate) query_type: u32,
    /// `queryCount`.
    pub(crate) count: u32,
    /// `pipelineStatistics`, as `VkQueryPipelineStatisticFlagBits`.
    pub(crate) statistics: u32,
    /// The results a guest reads back: one per query for occlusion and
    /// timestamps, [`STATISTIC_COUNT`] per query for statistics.
    pub(crate) results: Vec<u64>,
    /// Whether each query has been produced by a submission.
    pub(crate) available: Vec<bool>,
    /// The Metal buffer the visibility results land in, for an occlusion pool
    /// on a host with a GPU.
    #[cfg(target_os = "macos")]
    pub(crate) buffer: Option<safe_metal::buffer::Buffer>,
}

impl QueryPool {
    /// The Metal buffer Metal writes occlusion results into.
    #[cfg(target_os = "macos")]
    pub(crate) fn metal_buffer(&self) -> Option<&safe_metal::buffer::Buffer> {
        self.buffer.as_ref()
    }

    /// Where query `query`'s results start in [`Self::results`].
    fn offset_of(&self, query: u32) -> Option<usize> {
        let width = self.stride();
        let start = usize::try_from(query).ok()?.checked_mul(width)?;
        (start.checked_add(width)? <= self.results.len()).then_some(start)
    }

    /// How many `u64` one query of this pool occupies.
    fn stride(&self) -> usize {
        if self.query_type == TYPE_PIPELINE_STATISTICS {
            STATISTIC_COUNT
        } else {
            1
        }
    }

    /// Forget every result in `first..first + count`, as `vkCmdResetQueryPool`
    /// and a later submission of it must.
    pub(crate) fn reset(&mut self, first: u32, count: u32) {
        let end = first.saturating_add(count).min(self.count);
        let mut query = first;
        while query < end {
            if let Some(start) = self.offset_of(query) {
                let width = self.stride();
                for slot in self.results.iter_mut().skip(start).take(width) {
                    *slot = 0;
                }
                if let Some(entry) = self.available.get_mut(usize::try_from(query).unwrap_or(0)) {
                    *entry = false;
                }
            }
            query = query.saturating_add(1);
        }
    }

    /// Store one query's value, and mark it available.
    pub(crate) fn set(&mut self, query: u32, value: u64) {
        if let Some(start) = self.offset_of(query)
            && let Some(slot) = self.results.get_mut(start)
        {
            *slot = value;
        }
        if let Some(entry) = self
            .available
            .get_mut(usize::try_from(query).unwrap_or(usize::MAX))
        {
            *entry = true;
        }
    }

    /// Store one query's pipeline statistics.
    ///
    /// Only the counters the pool's `VkQueryPipelineStatisticFlagBits` name are
    /// written: a counter a guest did not ask for reads zero, which is what
    /// Vulkan says an unrequested statistic is.
    pub(crate) fn set_statistics(&mut self, query: u32, counts: &[u64; STATISTIC_COUNT]) {
        let requested = self.statistics;
        if let Some(start) = self.offset_of(query) {
            for (index, (slot, count)) in
                self.results.iter_mut().skip(start).zip(counts).enumerate()
            {
                let bit = 1_u32.checked_shl(u32::try_from(index).unwrap_or(u32::MAX));
                *slot = match bit {
                    Some(bit) if requested & bit == 0 => 0,
                    _ => *count,
                };
            }
            if let Some(entry) = self
                .available
                .get_mut(usize::try_from(query).unwrap_or(usize::MAX))
            {
                *entry = true;
            }
        }
    }

    /// Whether every query in `first..first + count` has a result.
    fn all_available(&self, first: u32, count: u32) -> bool {
        (0..count).all(|offset| {
            self.available
                .get(usize::try_from(first.saturating_add(offset)).unwrap_or(usize::MAX))
                .copied()
                .unwrap_or(false)
        })
    }
}

// ── Handlers ───────────────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateQueryPool`.
pub(crate) fn handle_vk_create_query_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let pool_out = arg(ctx.engine, 3)?;
    if create_info == 0 || pool_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkQueryPoolCreateInfo`: sType(0) pNext(8) flags(16) queryType(20)
    // queryCount(24) pipelineStatistics(28). `sType` is
    // `VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO` (11).
    if u32_at(ctx.engine, create_info, 0)? != 11 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let query_type = u32_at(ctx.engine, create_info, 20)?;
    let count = u32_at(ctx.engine, create_info, 24)?;
    let statistics = u32_at(ctx.engine, create_info, 28)?;
    if !matches!(
        query_type,
        TYPE_OCCLUSION | TYPE_TIMESTAMP | TYPE_PIPELINE_STATISTICS
    ) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let width = if query_type == TYPE_PIPELINE_STATISTICS {
        STATISTIC_COUNT
    } else {
        1
    };
    let Some(len) = usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(width))
    else {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    };

    #[cfg(target_os = "macos")]
    let buffer = match (query_type, ctx.state.vulkan().gpu_of(device)) {
        (TYPE_OCCLUSION, Some(gpu)) => {
            match safe_metal::buffer::Buffer::new(
                gpu.device(),
                u64::from(count).saturating_mul(OCCLUSION_SLOT_LEN),
                safe_metal::buffer::StorageMode::Shared,
            ) {
                Ok(buffer) => Some(buffer),
                Err(error) => {
                    tracing::warn!(
                        target: "wiegui",
                        %error,
                        "vkCreateQueryPool created no visibility buffer"
                    );
                    None
                }
            }
        }
        _ => None,
    };

    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().query_pools.insert(
        handle,
        QueryPool {
            query_type,
            count,
            statistics,
            results: vec![0_u64; len],
            available: vec![false; usize::try_from(count).unwrap_or(0)],
            #[cfg(target_os = "macos")]
            buffer,
        },
    );
    super::write_u64(ctx.engine, pool_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyQueryPool`.
pub(crate) fn handle_vk_destroy_query_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().query_pools.remove(&pool);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdResetQueryPool`.
pub(crate) fn handle_vk_cmd_reset_query_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    let first = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let count = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let Some(record) = ctx.state.vulkan().query_pools.get(&pool) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if first.saturating_add(count) > record.count {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if let Some(buffer) = super::command::recording(ctx, command_buffer) {
        buffer
            .commands
            .push(Recorded::ResetQueryPool { pool, first, count });
    } else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdBeginQuery`.
pub(crate) fn handle_vk_cmd_begin_query(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    record_query_scope(ctx, true)
}

/// Handles `vulkan-1.dll!vkCmdEndQuery`.
pub(crate) fn handle_vk_cmd_end_query(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    record_query_scope(ctx, false)
}

/// The body `vkCmdBeginQuery` and `vkCmdEndQuery` share.
///
/// Both take `(commandBuffer, queryPool, query, flags)`; `vkCmdEndQuery` is
/// documented as taking no `flags`, and a guest passes a fourth argument
/// anyway, so reading it costs nothing and the signature stays one function.
fn record_query_scope(ctx: &mut HandlerContext<'_>, begin: bool) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    let query = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let Some(record) = ctx.state.vulkan().query_pools.get(&pool) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if query >= record.count {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let command = if begin {
        Recorded::BeginQuery { pool, query }
    } else {
        Recorded::EndQuery { pool, query }
    };
    let Some(buffer) = super::command::recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    buffer.commands.push(command);
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCmdWriteTimestamp`.
pub(crate) fn handle_vk_cmd_write_timestamp(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let command_buffer = arg(ctx.engine, 0)?;
    let stage = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let pool = arg(ctx.engine, 2)?;
    let query = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let Some(record) = ctx.state.vulkan().query_pools.get(&pool) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if record.query_type != TYPE_TIMESTAMP || query >= record.count {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(buffer) = super::command::recording(ctx, command_buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    buffer
        .commands
        .push(Recorded::WriteTimestamp { pool, query, stage });
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetQueryPoolResults`.
pub(crate) fn handle_vk_get_query_pool_results(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let pool = arg(ctx.engine, 1)?;
    let first = u32::try_from(arg(ctx.engine, 2)?).unwrap_or(0);
    let count = u32::try_from(arg(ctx.engine, 3)?).unwrap_or(0);
    let data_size = arg(ctx.engine, 4)?;
    let data_va = arg(ctx.engine, 5)?;
    let stride = arg(ctx.engine, 6)?;
    let flags = u32::try_from(arg(ctx.engine, 7)?).unwrap_or(0);
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().query_pools.get(&pool) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    if first.saturating_add(count) > record.count {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count == 0 {
        return finish_success(ctx);
    }
    let all_available = record.all_available(first, count);
    let writes_availability = flags & RESULT_WITH_AVAILABILITY != 0;
    // A wait is a no-op because submission is synchronous: everything the guest
    // recorded has already executed by the time it can ask.
    if !all_available && flags & RESULT_WAIT == 0 && !writes_availability {
        return finish_result(ctx, VK_NOT_READY);
    }

    let word = if flags & RESULT_64_BIT != 0 { 8_u64 } else { 4 };
    let availability = if writes_availability { 4 } else { 0 };
    let natural = word.saturating_add(availability).saturating_mul(
        if record.query_type == TYPE_PIPELINE_STATISTICS {
            u64::try_from(STATISTIC_COUNT).unwrap_or(1)
        } else {
            1
        },
    );
    let stride = if stride == 0 { natural } else { stride };

    let mut complete = true;
    for offset in 0..count {
        let query = first.saturating_add(offset);
        let available = record
            .available
            .get(usize::try_from(query).unwrap_or(usize::MAX))
            .copied()
            .unwrap_or(false);
        if !available {
            complete = false;
        }
        let mut written = u64::from(offset).saturating_mul(stride);
        let width = record.stride();
        for value in (0..width).map(|slot| {
            record
                .offset_of(query)
                .and_then(|start| record.results.get(start.saturating_add(slot)))
                .copied()
                .unwrap_or(0)
        }) {
            if written.saturating_add(word) > data_size {
                return finish_result(ctx, if complete { VK_SUCCESS } else { VK_NOT_READY });
            }
            let at = offset_of(data_va, written);
            if word == 8 {
                super::write_u64(ctx.engine, at, value)?;
            } else {
                super::write_u32(ctx.engine, at, u32::try_from(value).unwrap_or(u32::MAX))?;
            }
            written = written.saturating_add(word);
            if writes_availability {
                if written.saturating_add(4) > data_size {
                    return finish_result(ctx, if complete { VK_SUCCESS } else { VK_NOT_READY });
                }
                super::write_u32(
                    ctx.engine,
                    offset_of(data_va, written),
                    u32::from(available),
                )?;
                written = written.saturating_add(4);
            }
        }
    }
    finish_result(ctx, if complete { VK_SUCCESS } else { VK_NOT_READY })
}

// ── Resolution at submission ───────────────────────────────────────────────

/// Produce the results the commands in one submission asked for.
///
/// Runs after the Metal command buffer has completed, which is what makes an
/// occlusion pool's visibility buffer readable and a timestamp's host clock the
/// moment the work started.
pub(crate) fn resolve_submission(
    state: &mut super::VulkanState,
    commands: &[Recorded],
) -> Result<()> {
    let mut ends: Vec<(u64, u32)> = Vec::new();
    for command in commands {
        match command {
            Recorded::ResetQueryPool { pool, first, count } => {
                if let Some(record) = state.query_pools.get_mut(pool) {
                    record.reset(*first, *count);
                }
            }
            Recorded::WriteTimestamp { pool, query, .. } => {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX))
                    .unwrap_or(0);
                if let Some(record) = state.query_pools.get_mut(pool) {
                    record.set(*query, nanos);
                }
            }
            Recorded::EndQuery { pool, query } => ends.push((*pool, *query)),
            _ => {}
        }
    }

    for (pool, query) in ends {
        let Some(record) = state.query_pools.get_mut(&pool) else {
            continue;
        };
        match record.query_type {
            TYPE_OCCLUSION => {
                // The visibility buffer holds one `u64` per query, written by
                // the GPU; reading it here is a shared-memory read because the
                // pool's buffer is `StorageMode::Shared`.
                #[cfg(target_os = "macos")]
                let value = record.buffer.as_ref().and_then(|buffer| {
                    let mut bytes = [0_u8; 8];
                    buffer
                        .read_bytes(
                            u64::from(query).saturating_mul(OCCLUSION_SLOT_LEN),
                            &mut bytes,
                        )
                        .ok()
                        .map(|()| u64::from_le_bytes(bytes))
                });
                #[cfg(not(target_os = "macos"))]
                let value: Option<u64> = None;
                // Without a GPU there is no sample count to report; zero is
                // the documented answer for a host that rasterised nothing.
                record.set(query, value.unwrap_or(0));
            }
            TYPE_PIPELINE_STATISTICS => {
                // Counted by the scope, which stored them on the pool already.
                if let Some(entry) = record
                    .available
                    .get_mut(usize::try_from(query).unwrap_or(usize::MAX))
                    && !*entry
                {
                    *entry = true;
                }
            }
            // A timestamp is set by its own command, not by an end.
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// A pool hands out one slot per query, and only the queries a submission
    /// produced are available.
    #[test]
    fn a_pool_tracks_which_queries_a_submission_produced() {
        let mut pool = QueryPool {
            query_type: TYPE_TIMESTAMP,
            count: 3,
            statistics: 0,
            results: vec![0; 3],
            available: vec![false; 3],
            #[cfg(target_os = "macos")]
            buffer: None,
        };
        assert!(!pool.all_available(0, 3));
        pool.set(1, 42);
        assert_eq!(pool.results[1], 42);
        assert!(pool.available[1]);
        assert!(!pool.all_available(0, 3));
        pool.set(0, 7);
        pool.set(2, 9);
        assert!(pool.all_available(0, 3));

        // A reset forgets the values and the availability again.
        pool.reset(1, 2);
        assert_eq!(pool.results[1], 0);
        assert_eq!(pool.results[2], 0);
        assert_eq!(pool.results[0], 7, "a reset only touches its own range");
        assert!(!pool.available[1]);
        assert!(pool.available[0]);
    }

    /// A statistics query writes eleven counters, and they are the ones the
    /// scope counted.
    #[test]
    fn a_statistics_query_reports_the_counters_it_was_given() {
        let mut pool = QueryPool {
            query_type: TYPE_PIPELINE_STATISTICS,
            count: 2,
            statistics: 0x3,
            results: vec![0; STATISTIC_COUNT * 2],
            available: vec![false; 2],
            #[cfg(target_os = "macos")]
            buffer: None,
        };
        let mut counts = [0_u64; STATISTIC_COUNT];
        counts[0] = 3;
        counts[1] = 1;
        counts[2] = 3;
        pool.set_statistics(1, &counts);
        assert!(pool.available[1]);
        assert_eq!(pool.results[STATISTIC_COUNT], 3);
        assert_eq!(pool.results[STATISTIC_COUNT + 1], 1);
        assert_eq!(pool.results[0], 0, "the first query is untouched");
    }

    /// A query past the end of the pool is refused rather than written.
    #[test]
    fn an_out_of_range_query_has_no_slot() {
        let pool = QueryPool {
            query_type: TYPE_OCCLUSION,
            count: 2,
            statistics: 0,
            results: vec![0; 2],
            available: vec![false; 2],
            #[cfg(target_os = "macos")]
            buffer: None,
        };
        assert!(pool.offset_of(1).is_some());
        assert!(pool.offset_of(2).is_none());
        assert!(pool.offset_of(u32::MAX).is_none());
    }
}
