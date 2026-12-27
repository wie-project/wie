//! `ID3D12CommandQueue`, `ID3D12CommandAllocator` and
//! `ID3D12GraphicsCommandList` — the recorded stream and its lowering to Metal.
//!
//! # Two halves
//!
//! A command list *records*: [`RecordedCommand`] is a plain Rust description of
//! what the guest asked for, validated against the objects it names at record
//! time (a null pipeline, an out-of-range root parameter) so the failure surfaces
//! at the call that caused it. `ExecuteCommandLists` *replays*: each recorded list
//! becomes one `MTLCommandBuffer`, and its commands are walked into render,
//! compute and blit encoders as the stream switches between them.
//!
//! The recorder lives in [`super::list`] and the replay in [`super::replay`]; this
//! module owns the vocabulary they share — [`RecordedCommand`] and the records
//! around it — plus the queue and the allocator, which submit and reset.
//!
//! ```text
//! DrawInstanced ──▶ RenderEncoder (opened on demand, closed when the stream changes kind)
//! Dispatch      ──▶ ComputeEncoder
//! CopyBufferRegion ─▶ BlitEncoder
//! ```
//!
//! An encoder is a guard on the command buffer: `safe_metal` allows one open at a
//! time, so the replay closes the current encoder whenever the next command
//! belongs to a different kind. That is also why the whole list becomes one
//! command buffer rather than one per command — the encoders are what split the
//! work, and Metal keeps them in submission order.
//!
//! # What is lowered, and what is recorded but skipped
//!
//! Lowered: clears, `SetPipelineState`, render targets, viewports and scissors,
//! `DrawInstanced`, `Dispatch`, buffer and texture copies, `ExecuteBundle`, and the
//! queue's `Signal`/`Wait` on a `SharedEvent`.
//!
//! Recorded but skipped at replay, each with a one-line debug log: an indexed draw
//! (its vertex range would have to be read back from a GPU-side index buffer to be
//! bounds-checked, and `safe_metal` checks it by design), `ExecuteIndirect` (the
//! argument buffer is GPU-side for the same reason), and an indexed root
//! descriptor table's contents beyond the constant buffers this module binds. A
//! skipped command draws nothing; none of them draws something wrong.
//!
//! # Queues
//!
//! Every `ID3D12CommandQueue` executes on the process's one `MTLCommandQueue`.
//! Metal submits in order, which is *stricter* than D3D12's per-queue ordering, so
//! a guest's work can never be reordered — only serialised across queues.

use anyhow::Result;

use crate::d3d12::fence;
use crate::d3d12::{
    COMMAND_ALLOCATOR_SLOTS, COMMAND_QUEUE_SLOTS, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER,
    GRAPHICS_COMMAND_LIST_SLOTS, IFACE_COMMAND_ALLOCATOR, IFACE_GRAPHICS_COMMAND_LIST,
    ObjectPayload, S_OK, alloc_object, hand_out,
};
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

pub(crate) use super::list::dispatch_command_list;
use super::replay::{Replay, snapshot};

// ── Constants ──────────────────────────────────────────────────────────────

/// `D3D12_COMMAND_LIST_TYPE_DIRECT`.
pub(crate) const LIST_TYPE_DIRECT: u32 = 0;
/// `D3D12_COMMAND_LIST_TYPE_BUNDLE`.
///
/// A bundle records like any other list and is executed by
/// `ID3D12GraphicsCommandList::ExecuteBundle` from a direct list (or from another
/// bundle) rather than by the queue: `ExecuteCommandLists` refuses one, because a
/// bundle carries no render-pass boundary of its own.
pub(crate) const LIST_TYPE_BUNDLE: u32 = 3;

/// Guest bytes of `D3D12_COMMAND_QUEUE_DESC`: `Type`, `Priority`, `Flags`,
/// `NodeMask`.
pub(crate) const COMMAND_QUEUE_DESC_BYTES: usize = 16;
/// Guest bytes of `D3D12_VERTEX_BUFFER_VIEW`.
pub(crate) const VERTEX_BUFFER_VIEW_BYTES: u64 = 16;
/// Guest bytes of `D3D12_VIEWPORT`.
pub(crate) const VIEWPORT_BYTES: u64 = 24;
/// Guest bytes of `D3D12_RECT`.
pub(crate) const RECT_BYTES: u64 = 16;

/// Most commands one list may record before WIE refuses more.
///
/// A bound rather than a leak: a guest that never calls `Reset` would otherwise
/// grow the stream for the life of the session, and the failure to allocate is one
/// the guest can see (the recording call reports it).
pub(crate) const MAX_RECORDED_COMMANDS: usize = 1 << 20;

// ── Records ────────────────────────────────────────────────────────────────

/// One live `ID3D12CommandQueue`.
pub(crate) struct QueueRecord {
    /// The guest's `D3D12_COMMAND_QUEUE_DESC` bytes, echoed by `GetDesc`.
    pub(crate) desc: [u8; COMMAND_QUEUE_DESC_BYTES],
    /// `D3D12_COMMAND_LIST_TYPE`.
    pub(crate) kind: u32,
}

impl std::fmt::Debug for QueueRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueueRecord")
            .field("kind", &self.kind)
            .finish()
    }
}

/// One viewport, in D3D12's terms.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Viewport {
    /// `TopLeftX`.
    pub x: f32,
    /// `TopLeftY`.
    pub y: f32,
    /// `Width`.
    pub width: f32,
    /// `Height`.
    pub height: f32,
    /// `MinDepth`.
    pub min_depth: f32,
    /// `MaxDepth`.
    pub max_depth: f32,
}

/// One scissor rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Scissor {
    /// `left`.
    pub left: i32,
    /// `top`.
    pub top: i32,
    /// `right`.
    pub right: i32,
    /// `bottom`.
    pub bottom: i32,
}

/// One recorded command.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RecordedCommand {
    /// `ClearRenderTargetView`.
    ClearRenderTargetView {
        /// The CPU descriptor handle of the `RTV`.
        handle: u64,
        /// The clear colour.
        color: [f32; 4],
    },
    /// `ClearDepthStencilView`.
    ClearDepthStencilView {
        /// The CPU descriptor handle of the `DSV`.
        handle: u64,
        /// `D3D12_CLEAR_FLAGS`.
        flags: u32,
        /// The depth value.
        depth: f32,
        /// The stencil value.
        stencil: u8,
    },
    /// `SetPipelineState`.
    SetPipelineState {
        /// The `ID3D12PipelineState`.
        pipeline: u64,
    },
    /// `SetGraphicsRootSignature` / `SetComputeRootSignature`.
    SetRootSignature {
        /// The `ID3D12RootSignature`.
        root_signature: u64,
    },
    /// `SetDescriptorHeaps`.
    SetDescriptorHeaps {
        /// The heaps the guest bound.
        heaps: Vec<u64>,
    },
    /// A root argument: a constant-buffer view, a descriptor table or constants.
    SetRootArgument(RootArgument),
    /// `OMSetRenderTargets`.
    SetRenderTargets {
        /// The `RTV` CPU handles, in slot order.
        targets: Vec<u64>,
        /// The `DSV` CPU handle, or 0.
        depth: u64,
    },
    /// `RSSetViewports`.
    SetViewport(Viewport),
    /// `RSSetScissorRects`.
    SetScissor(Scissor),
    /// `IASetVertexBuffers`.
    SetVertexBuffer {
        /// The vertex-buffer slot.
        slot: u32,
        /// The GPU virtual address of the buffer.
        gpu_va: u64,
        /// `SizeInBytes`.
        size: u32,
        /// `StrideInBytes`.
        stride: u32,
    },
    /// `DrawInstanced`.
    DrawInstanced {
        /// Vertices per instance.
        vertex_count: u32,
        /// Instances.
        instance_count: u32,
        /// First vertex.
        vertex_start: u32,
        /// First instance.
        instance_start: u32,
    },
    /// `Dispatch`.
    Dispatch {
        /// Thread groups in X.
        x: u32,
        /// Thread groups in Y.
        y: u32,
        /// Thread groups in Z.
        z: u32,
    },
    /// `CopyBufferRegion`.
    CopyBuffer {
        /// Destination GPU virtual address.
        dest: u64,
        /// Source GPU virtual address.
        source: u64,
        /// Byte count.
        bytes: u64,
    },
    /// `CopyResource`.
    CopyResource {
        /// Destination resource object.
        dest: u64,
        /// Source resource object.
        source: u64,
    },
    /// `BeginQuery` / `EndQuery` / `ResolveQueryData`.
    Query {
        /// Which verb it was.
        verb: QueryVerb,
        /// The query heap object.
        heap: u64,
        /// `D3D12_QUERY_TYPE`.
        kind: u32,
        /// The first index inside the heap.
        index: u32,
        /// `ResolveQueryData`'s query count (0 for a begin or an end).
        count: u32,
        /// `ResolveQueryData`'s destination buffer object, or 0.
        dest: u64,
        /// `ResolveQueryData`'s byte offset inside the destination.
        dest_offset: u64,
    },
    /// `ExecuteBundle`.
    ExecuteBundle {
        /// The bundle's command list object.
        bundle: u64,
    },
    /// A command recorded but not lowered, with the reason for the log.
    Skipped {
        /// What was skipped.
        what: &'static str,
    },
}

/// A root argument's payload.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RootArgument {
    /// Which root parameter index.
    pub index: u32,
    /// Whether the compute or the graphics root signature it belongs to.
    pub compute: bool,
    /// The argument itself.
    pub value: RootValue,
}

/// What a root argument carries.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RootValue {
    /// A constant-buffer view: a GPU virtual address.
    ConstantBufferView(u64),
    /// A descriptor table: the GPU handle of its first descriptor.
    DescriptorTable(u64),
    /// A run of 32-bit constants.
    Constants {
        /// The constants, as the guest passed them.
        words: Vec<u32>,
    },
    /// A shader-resource or unordered-access view: a GPU virtual address.
    BufferView(u64),
}

/// Which query verb a recorded command was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryVerb {
    /// `BeginQuery`.
    Begin,
    /// `EndQuery`.
    End,
    /// `ResolveQueryData`.
    Resolve,
}

impl std::fmt::Debug for CommandListRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandListRecord")
            .field("kind", &self.kind)
            .field("closed", &self.closed)
            .field("commands", &self.commands.len())
            .finish()
    }
}

/// One live `ID3D12GraphicsCommandList`.
pub(crate) struct CommandListRecord {
    /// `D3D12_COMMAND_LIST_TYPE`.
    pub(crate) kind: u32,
    /// The allocator this list was created against, or 0 for a bundle.
    pub(crate) allocator: u64,
    /// Whether `Close` has been called.
    pub(crate) closed: bool,
    /// The recorded stream.
    pub(crate) commands: Vec<RecordedCommand>,
    /// The graphics root signature the guest bound.
    pub(crate) graphics_root_signature: u64,
    /// The compute root signature the guest bound.
    pub(crate) compute_root_signature: u64,
    /// The pipeline the guest bound.
    pub(crate) pipeline: u64,
    /// The `RTV` handles bound by `OMSetRenderTargets`.
    pub(crate) render_targets: Vec<u64>,
    /// The `DSV` handle bound by `OMSetRenderTargets`.
    pub(crate) depth_target: u64,
    /// The last viewport set.
    pub(crate) viewport: Option<Viewport>,
    /// The last scissor set.
    pub(crate) scissor: Option<Scissor>,
}

impl CommandListRecord {
    /// A fresh list for `kind`, bound to `allocator`.
    pub(crate) fn new(kind: u32, allocator: u64) -> Self {
        Self {
            kind,
            allocator,
            closed: false,
            commands: Vec::new(),
            graphics_root_signature: 0,
            compute_root_signature: 0,
            pipeline: 0,
            render_targets: Vec::new(),
            depth_target: 0,
            viewport: None,
            scissor: None,
        }
    }

    /// Append a command, reporting whether the stream has room.
    pub(crate) fn record(&mut self, command: RecordedCommand) -> bool {
        if self.commands.len() >= MAX_RECORDED_COMMANDS {
            return false;
        }
        self.commands.push(command);
        true
    }

    /// Clear the stream for a new recording.
    pub(crate) fn reset_recording(&mut self) {
        self.commands.clear();
        self.closed = false;
        self.graphics_root_signature = 0;
        self.compute_root_signature = 0;
        self.pipeline = 0;
        self.render_targets.clear();
        self.depth_target = 0;
        self.viewport = None;
        self.scissor = None;
    }
}

// ── Creation ───────────────────────────────────────────────────────────────

/// `ID3D12Device::CreateCommandQueue`.
pub(crate) fn create_queue(
    ctx: &mut HandlerContext<'_>,
    descriptor: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if descriptor == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::QUEUE_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let mut desc = [0_u8; COMMAND_QUEUE_DESC_BYTES];
    read_bytes(&mut *ctx.engine, descriptor, &mut desc)?;
    let kind = read_u32(&mut *ctx.engine, descriptor)?;
    let object = alloc_object(
        ctx,
        crate::d3d12::IFACE_COMMAND_QUEUE,
        COMMAND_QUEUE_SLOTS,
        ObjectPayload::Queue(QueueRecord { desc, kind }),
    )?;
    hand_out(ctx, object, out)
}

/// `ID3D12Device::CreateCommandAllocator`.
pub(crate) fn create_allocator(
    ctx: &mut HandlerContext<'_>,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::ALLOCATOR_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let object = alloc_object(
        ctx,
        IFACE_COMMAND_ALLOCATOR,
        COMMAND_ALLOCATOR_SLOTS,
        ObjectPayload::Allocator,
    )?;
    hand_out(ctx, object, out)
}

/// `ID3D12Device::CreateCommandList`.
pub(crate) fn create_command_list(
    ctx: &mut HandlerContext<'_>,
    kind: u64,
    allocator: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::COMMAND_LIST_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let record = CommandListRecord::new(u32::try_from(kind).unwrap_or(LIST_TYPE_DIRECT), allocator);
    let object = alloc_object(
        ctx,
        IFACE_GRAPHICS_COMMAND_LIST,
        GRAPHICS_COMMAND_LIST_SLOTS,
        ObjectPayload::CommandList(Box::new(record)),
    )?;
    hand_out(ctx, object, out)
}

// ── `ID3D12CommandAllocator` ───────────────────────────────────────────────

/// `ID3D12CommandAllocator` vtable.
pub(crate) fn dispatch_allocator(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 7: Reset — nothing is allocated from the host per recording, so a
        // reset has nothing to reclaim.
        7 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── `ID3D12CommandQueue` ───────────────────────────────────────────────────

/// `ID3D12CommandQueue` vtable.
pub(crate) fn dispatch_queue(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: UpdateTileMappings, 8: CopyTileMappings — no tile pools in WIE.
        7 | 8 => ctx.finish(E_NOTIMPL),
        // 9: ExecuteCommandLists(NumCommandLists, ID3D12CommandList *const *)
        9 => execute_command_lists(ctx),
        // 10: SetMarker, 11: BeginEvent, 12: EndEvent — host-side debugging only.
        10..=12 => ctx.finish(S_OK),
        // 13: Signal(this, ID3D12Fence *pFence, UINT64 Value)
        13 => {
            let fence_object = arg(&mut *ctx.engine, 1)?;
            let value = arg(&mut *ctx.engine, 2)?;
            fence::signal_from_queue(ctx, fence_object, value)
        }
        // 14: Wait(this, ID3D12Fence *pFence, UINT64 Value)
        14 => {
            let fence_object = arg(&mut *ctx.engine, 1)?;
            let value = arg(&mut *ctx.engine, 2)?;
            fence::wait_on_queue(ctx, fence_object, value)
        }
        // 15: GetTimestampFrequency(this, UINT64 *pFrequency)
        15 => {
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, TIMESTAMP_FREQUENCY)?;
            ctx.finish(S_OK)
        }
        // 16: GetClockCalibration(this, UINT64 *pGpuTimestamp, UINT64 *pCpuTimestamp)
        16 => {
            let gpu_out = arg(&mut *ctx.engine, 1)?;
            let cpu_out = arg(&mut *ctx.engine, 2)?;
            if gpu_out == 0 || cpu_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let now = host_ticks();
            write_u64(&mut *ctx.engine, gpu_out, now)?;
            write_u64(&mut *ctx.engine, cpu_out, now)?;
            ctx.finish(S_OK)
        }
        // 17: GetDesc(this, D3D12_COMMAND_QUEUE_DESC *pDesc)
        17 => {
            let out = arg(&mut *ctx.engine, 1)?;
            let desc = match ctx.state.d3d12().payload(this) {
                Some(ObjectPayload::Queue(queue)) => queue.desc,
                _ => return ctx.finish(E_INVALIDARG),
            };
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_bytes_command(&mut *ctx.engine, out, &desc)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The timestamp frequency WIE reports: nanoseconds, matching the host clock
/// `GetClockCalibration` reads.
const TIMESTAMP_FREQUENCY: u64 = 1_000_000_000;

/// The host's monotonic tick count in nanoseconds.
fn host_ticks() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

/// Write guest bytes from the queue handlers.
fn write_bytes_command(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
    bytes: &[u8],
) -> Result<()> {
    crate::guest_memory::write_bytes(engine, address, bytes)
}

/// One `ResolveQueryData` a submission carries.
///
/// Applied after the submission completes rather than while it records: an
/// occlusion query's answer only exists once the GPU has counted it, and the
/// destination is a readback buffer a guest maps *after* `ExecuteCommandLists`
/// returns.
pub(crate) struct ResolveRequest {
    /// The query heap the results come from.
    pub(crate) heap: u64,
    /// `D3D12_QUERY_TYPE` of the results.
    pub(crate) kind: u32,
    /// The first index resolved.
    pub(crate) index: u32,
    /// How many results to copy.
    pub(crate) count: u32,
    /// The destination buffer object.
    pub(crate) dest: u64,
    /// The byte offset inside the destination.
    pub(crate) dest_offset: u64,
}

/// `ExecuteCommandLists`: lower every recorded list into one Metal submission.
///
/// A bundle in the array is dropped with a log rather than executed: D3D12 only
/// runs a bundle through `ExecuteBundle`, and running one here would replay a
/// stream that was recorded against another list's state.
fn execute_command_lists(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let count = arg(&mut *ctx.engine, 1)?;
    let lists = arg(&mut *ctx.engine, 2)?;
    if count == 0 {
        return ctx.finish(S_OK);
    }
    if lists == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut objects = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(64));
    for index in 0..count {
        let at = lists.saturating_add(index.saturating_mul(8));
        let object = read_u64(&mut *ctx.engine, at)?;
        if object != 0 {
            objects.push(object);
        }
    }
    let mut recorded = Vec::with_capacity(objects.len());
    let mut resolves = Vec::new();
    let mut occlusion_heaps: Vec<u64> = Vec::new();
    for object in objects {
        let kind = match ctx.state.d3d12().payload(object) {
            Some(ObjectPayload::CommandList(list)) => list.kind,
            _ => continue,
        };
        if kind == LIST_TYPE_BUNDLE {
            tracing::debug!(
                target: "wied3d12",
                "a bundle in ExecuteCommandLists is dropped: only ExecuteBundle runs one"
            );
            continue;
        }
        let Some((commands, list)) = snapshot(ctx.state.d3d12(), object) else {
            continue;
        };
        for command in &commands {
            match command {
                RecordedCommand::Query {
                    verb: QueryVerb::Resolve,
                    heap,
                    kind,
                    index,
                    count,
                    dest,
                    dest_offset,
                } => resolves.push(ResolveRequest {
                    heap: *heap,
                    kind: *kind,
                    index: *index,
                    count: *count,
                    dest: *dest,
                    dest_offset: *dest_offset,
                }),
                RecordedCommand::Query {
                    verb: QueryVerb::End,
                    heap,
                    kind,
                    ..
                } if is_occlusion_type(*kind) && !occlusion_heaps.contains(heap) => {
                    occlusion_heaps.push(*heap);
                }
                _ => {}
            }
        }
        recorded.push((commands, list));
    }
    if let Some(gpu) = crate::gpu::shared_gpu() {
        let command_buffer = match gpu.queue().command_buffer() {
            Ok(buffer) => buffer,
            Err(error) => {
                tracing::debug!(target: "wied3d12", %error, "command buffer creation failed");
                return ctx.finish(E_FAIL);
            }
        };
        for (commands, list) in &recorded {
            let mut replay = Replay::new(ctx.state.d3d12(), &command_buffer, list.clone());
            for command in commands {
                replay.step(command);
            }
            replay.close();
        }
        let committed = command_buffer.commit();
        // Metal publishes a visibility counter when the pass that counted it
        // finishes, so the readback below needs the submission to complete. That
        // is a bound the GPU does reach; the alternative is a guest reading a
        // counter nobody has written yet.
        if !occlusion_heaps.is_empty() {
            let _status = committed.wait_until_completed();
        }
        if let Some(error) = committed.error() {
            tracing::debug!(target: "wied3d12", %error, "command buffer finished with an error");
            return ctx.finish(E_FAIL);
        }
        read_visibility_counters(ctx, &occlusion_heaps);
    }
    apply_resolves(ctx, &resolves)?;
    ctx.finish(S_OK)
}

/// Whether `kind` is one of the two query types an occlusion heap counts.
pub(crate) const fn is_occlusion_type(kind: u32) -> bool {
    matches!(
        kind,
        crate::d3d12::pso::QUERY_TYPE_OCCLUSION | crate::d3d12::pso::QUERY_TYPE_BINARY_OCCLUSION
    )
}

/// Take the samples Metal counted into the slots of every heap named.
fn read_visibility_counters(ctx: &mut HandlerContext<'_>, heaps: &[u64]) {
    for heap in heaps {
        let values = match ctx.state.d3d12().query_heap(*heap) {
            Some(record) => match record.visibility() {
                Some(buffer) => {
                    let mut bytes =
                        vec![
                            0_u8;
                            usize::try_from(record.count()).unwrap_or(0).saturating_mul(
                                usize::try_from(safe_metal::query::VISIBILITY_SLOT_LEN)
                                    .unwrap_or(8)
                            )
                        ];
                    match buffer.read_bytes(0, &mut bytes) {
                        Ok(()) => bytes
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(|word| u64::from_le_bytes(*word))
                            .collect::<Vec<u64>>(),
                        Err(error) => {
                            tracing::debug!(target: "wied3d12", %error, "visibility readback failed");
                            continue;
                        }
                    }
                }
                None => continue,
            },
            None => continue,
        };
        if let Some(record) = ctx.state.d3d12().query_heap_mut(*heap) {
            record.absorb_visibility(&values);
        }
    }
}

/// Copy every recorded `ResolveQueryData` into its destination buffer.
fn apply_resolves(ctx: &mut HandlerContext<'_>, resolves: &[ResolveRequest]) -> Result<()> {
    for request in resolves {
        let Some(heap) = ctx.state.d3d12().query_heap(request.heap) else {
            continue;
        };
        let mut bytes = Vec::new();
        for offset in 0..request.count {
            let index = request.index.saturating_add(offset);
            match heap.resolved_bytes(index, request.kind) {
                Some(result) => bytes.extend_from_slice(&result),
                None => break,
            }
        }
        if bytes.is_empty() {
            continue;
        }
        let written = match ctx.state.d3d12().payload_mut(request.dest) {
            Some(ObjectPayload::Resource(record)) => {
                crate::d3d12::heap::write_buffer_bytes(record, request.dest_offset, &bytes)
            }
            _ => false,
        };
        if !written {
            tracing::debug!(
                target: "wied3d12",
                heap = request.heap,
                dest = request.dest,
                offset = request.dest_offset,
                bytes = bytes.len(),
                "query resolve destination cannot hold the results"
            );
        }
    }
    Ok(())
}
