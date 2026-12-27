//! Query pools: occlusion counts and timestamps.
//!
//! A result is written when the submission that made it completes, so it is
//! available exactly when its work is finished. A timestamp is therefore the
//! host clock at the end of its submission.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use safe_metal::buffer::{Buffer, StorageMode};

use super::{
    Fields, HandlerContext, VK_ERROR_FEATURE_NOT_PRESENT, VK_ERROR_OUT_OF_DEVICE_MEMORY,
    VK_NOT_READY, VK_SUCCESS, WinApiHandlerResult, arg, finish_result, finish_with_id, offset_of,
    u32_arg,
};

/// Timestamps count nanoseconds from here.
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// One result.
#[derive(Debug, Default)]
struct Query {
    value: AtomicU64,
    available: AtomicBool,
}

/// The results of one `VkQueryPool`.
#[derive(Debug)]
pub(crate) struct QueryPool {
    queries: Vec<Query>,
    /// What Metal counts into, for an occlusion pool.
    pub(crate) visibility: Option<Buffer>,
}

/// Which results a guest wants, and how they are laid out.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Request {
    pub(crate) pool: u64,
    pub(crate) first: u32,
    pub(crate) count: u32,
    pub(crate) stride: u64,
    pub(crate) flags: u32,
}

const RESULT_64: u32 = 0x1;
const RESULT_WAIT: u32 = 0x2;
const RESULT_WITH_AVAILABILITY: u32 = 0x4;
const RESULT_PARTIAL: u32 = 0x8;

impl QueryPool {
    fn query(&self, index: u32) -> Option<&Query> {
        self.queries.get(usize::try_from(index).ok()?)
    }

    fn finish(&self, index: u32, value: u64) {
        if let Some(query) = self.query(index) {
            query.value.store(value, Ordering::Relaxed);
            query.available.store(true, Ordering::Release);
        }
    }

    /// Record the time as a query's result.
    pub(crate) fn finish_timestamp(&self, index: u32) {
        let now = u64::try_from(START.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.finish(index, now);
    }

    /// Take what Metal counted as a query's result.
    pub(crate) fn finish_occlusion(&self, index: u32) {
        let mut value = [0_u8; 8];
        if let Some(buffer) = &self.visibility
            && let Err(error) = buffer.read_bytes(u64::from(index) * 8, &mut value)
        {
            tracing::warn!(target: "wiegui", %error, "Vulkan: no occlusion result");
        }
        self.finish(index, u64::from_le_bytes(value));
    }

    pub(crate) fn reset(&self, first: u32, count: u32) {
        for index in first..first.saturating_add(count) {
            if let Some(query) = self.query(index) {
                query.available.store(false, Ordering::Release);
            }
        }
    }

    fn all_available(&self, first: u32, count: u32) -> bool {
        (first..first.saturating_add(count))
            .filter_map(|index| self.query(index))
            .all(|query| query.available.load(Ordering::Acquire))
    }

    /// The bytes a request asks for, each with its offset, and whether every
    /// result was there.
    pub(crate) fn results(&self, request: &Request) -> (Vec<(u64, Vec<u8>)>, bool) {
        let word = |value: u64| {
            if request.flags & RESULT_64 != 0 {
                value.to_le_bytes().to_vec()
            } else {
                let value = u32::try_from(value & 0xFFFF_FFFF).unwrap_or(0);
                value.to_le_bytes().to_vec()
            }
        };
        let (mut writes, mut complete) = (Vec::new(), true);
        for index in 0..request.count {
            let Some(query) = self.query(request.first.saturating_add(index)) else {
                continue;
            };
            let available = query.available.load(Ordering::Acquire);
            complete &= available;
            let offset = u64::from(index).saturating_mul(request.stride);
            let value = word(if available {
                query.value.load(Ordering::Relaxed)
            } else {
                0
            });
            let next = offset.saturating_add(u64::try_from(value.len()).unwrap_or(0));
            if available || request.flags & RESULT_PARTIAL != 0 {
                writes.push((offset, value));
            }
            if request.flags & RESULT_WITH_AVAILABILITY != 0 {
                writes.push((next, word(u64::from(available))));
            }
        }
        (writes, complete)
    }
}

/// Handles `vulkan-1.dll!vkCreateQueryPool`.
pub(crate) fn handle_vk_create_query_pool(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const OCCLUSION: u32 = 0;
    const TIMESTAMP: u32 = 2;
    const LARGEST: u32 = 1 << 20;
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<32>::read(ctx.engine, info)?;
    let (kind, count) = (info.u32(20), info.u32(24).min(LARGEST));
    let visibility = match kind {
        TIMESTAMP => None,
        OCCLUSION => {
            let buffer = crate::gpu::shared_gpu().and_then(|gpu| {
                let len = u64::from(count.max(1)) * 8;
                Buffer::new(gpu.device(), len, StorageMode::Shared).ok()
            });
            if buffer.is_none() {
                return finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY);
            }
            buffer
        }
        _ => return finish_result(ctx, VK_ERROR_FEATURE_NOT_PRESENT),
    };
    let state = ctx.state.vulkan();
    let id = state.next_id();
    let pool = QueryPool {
        queries: (0..count).map(|_| Query::default()).collect(),
        visibility,
    };
    state.query_pools.insert(id, Arc::new(pool));
    finish_with_id(ctx, out, id)
}

/// Handles `vulkan-1.dll!vkGetQueryPoolResults`.
pub(crate) fn handle_vk_get_query_pool_results(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let request = Request {
        pool: arg(ctx.engine, 1)?,
        first: u32_arg(ctx, 2)?,
        count: u32_arg(ctx, 3)?,
        stride: arg(ctx.engine, 6)?,
        flags: u32_arg(ctx, 7)?,
    };
    let (size, out) = (arg(ctx.engine, 4)?, arg(ctx.engine, 5)?);
    let state = ctx.state.vulkan();
    let Some(pool) = state.query_pools.get(&request.pool).cloned() else {
        return finish_result(ctx, VK_NOT_READY);
    };
    let timeline = Arc::clone(&state.timeline);
    let answer = move |ctx: &mut HandlerContext<'_>| {
        let (writes, complete) = pool.results(&request);
        for (offset, bytes) in writes {
            let end = offset.saturating_add(u64::try_from(bytes.len())?);
            if end <= size {
                crate::guest_memory::write_bytes(ctx.engine, offset_of(out, offset), &bytes)?;
            }
        }
        finish_result(ctx, if complete { VK_SUCCESS } else { VK_NOT_READY })
    };
    if request.flags & RESULT_WAIT == 0 {
        return answer(ctx);
    }
    let state = ctx.state.vulkan();
    let Some(pool) = state.query_pools.get(&request.pool).cloned() else {
        return answer(ctx);
    };
    ctx.unlocked(
        move |_| {
            let ready = |_| pool.all_available(request.first, request.count);
            timeline.wait(Duration::MAX, ready)
        },
        move |ctx, _ready| answer(ctx),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Results that are not there yet are skipped, and said to be missing.
    #[test]
    fn results_say_whether_they_are_there() {
        let pool = QueryPool {
            queries: (0..2).map(|_| Query::default()).collect(),
            visibility: None,
        };
        pool.finish(0, 7);
        let request = |flags| Request {
            pool: 0,
            first: 0,
            count: 2,
            stride: 16,
            flags,
        };
        let (writes, complete) = pool.results(&request(0));
        assert_eq!(writes, [(0, vec![7, 0, 0, 0])]);
        assert!(!complete);
        let (writes, _) = pool.results(&request(RESULT_64 | RESULT_WITH_AVAILABILITY));
        let offsets: Vec<u64> = writes.iter().map(|(offset, _)| *offset).collect();
        assert_eq!(offsets, [0, 8, 24]);
        pool.finish(1, 9);
        assert!(pool.results(&request(0)).1);
        pool.reset(0, 2);
        assert!(!pool.all_available(0, 1));
    }
}
