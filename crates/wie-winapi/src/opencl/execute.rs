//! Running a kernel: argument binding, the pipeline cache, and the dispatch.
//!
//! `clEnqueueNDRangeKernel` splits in two here. [`bind_arguments`] is
//! target-independent and turns a kernel's recorded `clSetKernelArg` payloads
//! into the slots Metal wants, which is also where a dispatch with a missing
//! argument becomes `CL_INVALID_KERNEL_ARGS` on every host — an OpenCL rule, not
//! a GPU fact. [`dispatch`] is the macOS half: it looks up the compute pipeline,
//! binds, records one compute pass, and waits for it, so the buffers the kernel
//! wrote are the bytes `clEnqueueReadBuffer` hands back.
//!
//! # Why the buffers are the kernel's memory
//!
//! A `cl_mem` is a [`super::BufferStorage::Gpu`] buffer in `StorageMode::Shared`
//! whenever the host has a Metal device (see `clCreateBuffer`), so binding it to
//! a kernel is giving Metal the same allocation the CPU reads through. That is
//! the whole execution contract: no copy in, no copy out, and the read back is
//! `Buffer::read` on memory the GPU has already written.

use super::msl::ParamKind;
use super::{CL_INVALID_KERNEL, CL_INVALID_KERNEL_ARGS, OpenClState};

/// Threadgroup memory allocation granularity: Metal requires threadgroup
/// bindings to be a non-zero multiple of 16 bytes, while OpenCL lets a guest ask
/// for any size.
pub(super) const THREADGROUP_ALIGNMENT: usize = 16;

/// One kernel argument, bound the way Metal wants it.
#[derive(Debug, Clone)]
pub(super) enum Bound {
    /// A `__global`/`__constant` pointer: the `cl_mem` bound at `slot`.
    Buffer { slot: u32, handle: u64 },
    /// A scalar, vector or struct: `bytes` copied in at `slot`.
    Value { slot: u32, bytes: Vec<u8> },
    /// A `__local` pointer: `bytes` of threadgroup memory at `index`.
    Local { index: u32, bytes: usize },
}

/// What a dispatch did.
#[derive(Debug, Clone, Copy)]
pub(super) enum Dispatched {
    /// The kernel ran; the value is the measured time in nanoseconds.
    Ran(u64),
    /// Nothing ran: no Metal device, or the program never produced a library, or
    /// a buffer that is not GPU-backed. The same fallback `clCreateBuffer` takes
    /// when it cannot allocate GPU memory.
    Skipped,
    /// Metal refused the work: a pipeline that would not compile, a threadgroup
    /// the pipeline cannot run, or a command buffer that reported an error.
    Failed,
}

/// Turn `kernel`'s recorded arguments into Metal bindings.
///
/// # Errors
///
/// `CL_INVALID_KERNEL_ARGS` when the signature needs an argument the guest never
/// set (or set with an unusable size), and `CL_INVALID_KERNEL` when the handle is
/// not a kernel — both are what a real driver reports before it would fault.
pub(super) fn bind_arguments(
    state: &OpenClState,
    kernel: u64,
    signature: &[ParamKind],
) -> Result<Vec<Bound>, i32> {
    let Some(record) = state.kernels.get(&kernel) else {
        return Err(CL_INVALID_KERNEL);
    };
    let mut bound = Vec::new();
    let mut threadgroup = 0u32;
    for (index, kind) in signature.iter().enumerate() {
        let Ok(slot) = u32::try_from(index) else {
            return Err(CL_INVALID_KERNEL_ARGS);
        };
        let argument = record.args.get(index).and_then(|value| value.as_deref());
        match kind {
            ParamKind::Buffer => {
                // A pointer argument can only be a `cl_mem`: guessing at raw
                // bytes would feed the kernel a guest address.
                let Some(bytes) = argument else {
                    return Err(CL_INVALID_KERNEL_ARGS);
                };
                let Some(handle) = as_handle(bytes) else {
                    return Err(CL_INVALID_KERNEL_ARGS);
                };
                if !state.buffers.contains_key(&handle) {
                    return Err(CL_INVALID_KERNEL_ARGS);
                }
                bound.push(Bound::Buffer { slot, handle });
            }
            ParamKind::Value { bytes } => {
                let data = match argument {
                    Some(bytes) if !bytes.is_empty() => bytes.to_vec(),
                    // An unset scalar reads as zero, which is what a driver's
                    // zeroed argument buffer would give the kernel.
                    _ => {
                        let Some(size) = bytes.and_then(|size| usize::try_from(size).ok()) else {
                            return Err(CL_INVALID_KERNEL_ARGS);
                        };
                        vec![0_u8; size]
                    }
                };
                if data.is_empty() {
                    return Err(CL_INVALID_KERNEL_ARGS);
                }
                bound.push(Bound::Value { slot, bytes: data });
            }
            ParamKind::Local => {
                // `clSetKernelArg` supplies the size and a null pointer for a
                // `__local` argument; its position in the threadgroup space is
                // its position among the local parameters, not its argument
                // index.
                let Some(size) = argument.map(<[u8]>::len).filter(|size| *size > 0) else {
                    return Err(CL_INVALID_KERNEL_ARGS);
                };
                bound.push(Bound::Local {
                    index: threadgroup,
                    bytes: size,
                });
                threadgroup = threadgroup.saturating_add(1);
            }
            ParamKind::Unbound => {}
        }
    }
    Ok(bound)
}

/// The `cl_mem` handle an eight-byte argument payload holds.
fn as_handle(bytes: &[u8]) -> Option<u64> {
    let array: [u8; 8] = bytes.try_into().ok()?;
    Some(u64::from_le_bytes(array))
}

/// A compute pipeline, cached on the program it was compiled from.
///
/// `safe_metal::compute::ComputePipeline` has no `Debug`, and the record holding
/// it derives one, so the wrapper states the shape a trace needs.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub(super) struct Pipeline(pub(super) std::sync::Arc<safe_metal::compute::ComputePipeline>);

#[cfg(target_os = "macos")]
impl std::fmt::Debug for Pipeline {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Pipeline(..)")
    }
}

#[cfg(target_os = "macos")]
impl OpenClState {
    /// The compute pipeline for `kernel`, compiled on first use and then cached
    /// on the program it came from.
    ///
    /// `None` means the program has no Metal library (the translation was
    /// refused, or this host has no device), so there is nothing to run.
    fn pipeline_for(
        &mut self,
        kernel: u64,
    ) -> Option<std::sync::Arc<safe_metal::compute::ComputePipeline>> {
        let record = self.kernels.get(&kernel)?;
        let program = record.program;
        let name = record.name.clone();
        if let Some(cached) = self
            .programs
            .get(&program)
            .and_then(|entry| entry.built.pipelines.get(&name))
        {
            return Some(std::sync::Arc::clone(&cached.0));
        }
        let library = std::sync::Arc::clone(
            self.programs
                .get(&program)
                .and_then(|entry| entry.built.library.msl.as_ref())?,
        );
        let function = library.function(&name).ok()?;
        let gpu = crate::gpu::shared_gpu()?;
        let pipeline = std::sync::Arc::new(
            safe_metal::compute::ComputePipeline::new(gpu.device(), &function).ok()?,
        );
        let entry = self.programs.get_mut(&program)?;
        entry
            .built
            .pipelines
            .insert(name, Pipeline(std::sync::Arc::clone(&pipeline)));
        Some(pipeline)
    }
}

/// Run `kernel` over `global` (in work-items) with `local` (in work-items per
/// group, chosen by the host when the guest did not).
#[cfg(target_os = "macos")]
pub(super) fn dispatch(
    state: &mut OpenClState,
    kernel: u64,
    bindings: &[Bound],
    global: [u32; 3],
    local: Option<[u32; 3]>,
) -> Dispatched {
    use super::BufferStorage;

    let Some(pipeline) = state.pipeline_for(kernel) else {
        return Dispatched::Skipped;
    };
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return Dispatched::Skipped;
    };
    let Ok(command) = gpu.queue().command_buffer() else {
        return Dispatched::Failed;
    };
    let Ok(mut encoder) = command.compute_encoder() else {
        return Dispatched::Failed;
    };
    encoder.set_pipeline(&pipeline);
    for bound in bindings {
        let bound = match bound {
            Bound::Buffer { slot, handle } => {
                let Some(record) = state.buffers.get(handle) else {
                    return Dispatched::Failed;
                };
                // A sub-buffer owns its own allocation holding a copy of the
                // region, so the binding offset is zero rather than the parent's
                // origin (`CL_MEM_OFFSET` is metadata only).
                let BufferStorage::Gpu(buffer) = &record.data else {
                    return Dispatched::Skipped;
                };
                encoder.set_buffer(*slot, buffer.as_ref(), 0)
            }
            Bound::Value { slot, bytes } => encoder.set_bytes(*slot, bytes),
            Bound::Local { index, bytes } => {
                let size = bytes
                    .next_multiple_of(THREADGROUP_ALIGNMENT)
                    .max(THREADGROUP_ALIGNMENT);
                encoder.set_threadgroup_memory_length(*index, size)
            }
        };
        if bound.is_err() {
            return Dispatched::Failed;
        }
    }
    let threads =
        local.unwrap_or_else(|| auto_group(global, pipeline.max_total_threads_per_threadgroup()));
    let groups = [
        group_count(global[0], threads[0]),
        group_count(global[1], threads[1]),
        group_count(global[2], threads[2]),
    ];
    let started = std::time::Instant::now();
    if encoder
        .dispatch_threadgroups(
            (groups[0], groups[1], groups[2]),
            (threads[0], threads[1], threads[2]),
        )
        .is_err()
    {
        return Dispatched::Failed;
    }
    encoder.end();
    let committed = command.commit();
    committed.wait_until_completed();
    if committed.error().is_some() {
        return Dispatched::Failed;
    }
    Dispatched::Ran(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX))
}

/// Off macOS there is no Metal to dispatch to, so the enqueue is accepted and
/// computes nothing — the same fallback a `cl_mem` takes when it cannot live in
/// GPU memory. The arguments are still validated by [`bind_arguments`], so a
/// guest's missing `clSetKernelArg` fails here exactly as it does with a GPU.
#[cfg(not(target_os = "macos"))]
pub(super) fn dispatch(
    _state: &mut OpenClState,
    _kernel: u64,
    _bindings: &[Bound],
    _global: [u32; 3],
    _local: Option<[u32; 3]>,
) -> Dispatched {
    Dispatched::Skipped
}

/// Work-items per group when the guest did not ask for a size.
///
/// Metal has no "let the driver choose": a dispatch needs a group size that
/// divides the grid, because a group of 1 thread would still be *correct* but a
/// partial last group would report a `threads_per_threadgroup` no kernel asked
/// for. This grows every dimension by doubling while it divides the global size
/// and the group stays within the pipeline's limit.
fn auto_group(global: [u32; 3], cap: u32) -> [u32; 3] {
    let cap = cap.max(1);
    let mut group = [1u32; 3];
    let mut total = 1u32;
    for (dim, slot) in group.iter_mut().enumerate() {
        let limit = global.get(dim).copied().unwrap_or(1).max(1);
        loop {
            let doubled = slot.saturating_mul(2);
            let grown = total.saturating_mul(2);
            if doubled > limit || grown > cap || !limit.is_multiple_of(doubled) {
                break;
            }
            *slot = doubled;
            total = grown;
        }
    }
    group
}

/// Threadgroups along one dimension, rounding up so a tail is never dropped.
fn group_count(total: u32, per_group: u32) -> u32 {
    total.div_ceil(per_group.max(1)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_groups_divide_the_grid_and_respect_the_cap() {
        assert_eq!(auto_group([64, 1, 1], 1024), [64, 1, 1]);
        assert_eq!(auto_group([4096, 1, 1], 256), [256, 1, 1]);
        // A prime size cannot be grouped without a tail, so it runs one thread
        // per group rather than reporting a `get_local_size` nobody asked for.
        assert_eq!(auto_group([17, 1, 1], 1024), [1, 1, 1]);
        // The first dimension is grown first because it is the contiguous one, so
        // a square grid fills that dimension up to the cap before touching the
        // next, and every dimension still divides its global size.
        assert_eq!(auto_group([8, 8, 1], 16), [8, 2, 1]);
        assert_eq!(auto_group([8, 8, 1], 64), [8, 8, 1]);
        // Odd dimensions cannot be doubled, so a prime-ish grid runs one thread
        // per group: correct, and never a `get_local_size` nobody asked for.
        assert_eq!(auto_group([3, 5, 7], 105), [1, 1, 1]);
        assert_eq!(auto_group([6, 10, 14], 105), [2, 2, 2]);
    }

    #[test]
    fn group_counts_round_up() {
        assert_eq!(group_count(64, 16), 4);
        assert_eq!(group_count(65, 16), 5);
        assert_eq!(group_count(0, 16), 1);
    }

    #[test]
    fn a_handle_is_exactly_one_pointer() {
        assert_eq!(as_handle(&7_u64.to_le_bytes()), Some(7));
        assert_eq!(as_handle(&[0_u8; 4]), None);
        assert_eq!(as_handle(&[0_u8; 16]), None);
    }
}
