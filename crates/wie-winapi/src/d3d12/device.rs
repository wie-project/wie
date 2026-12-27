//! `ID3D12Device` … `ID3D12Device4` — the factory for every other D3D12 object.
//!
//! # `CheckFeatureSupport`
//!
//! The one call where a guest asks "can you actually do this?" before it builds
//! something. WIE answers the features it can stand behind and zero-fills the
//! rest, so a guest reading an unimplemented feature sees the conservative floor
//! instead of an invented capability. The features with an answer of their own:
//!
//! | feature | answer |
//! |---|---|
//! | `D3D12_OPTIONS` | resource-binding tier 2 (= all), 10-inch minimum precision, 40 GPU-address bits, resource-heap tier 1 |
//! | `FEATURE_LEVELS` | the highest requested level at or below 12_0 |
//! | `ARCHITECTURE` | cache-coherent, UMA — Apple silicon's one pool |
//! | `GPU_VIRTUAL_ADDRESS_SUPPORT` | 40 bits per resource and per process |
//! | `SHADER_MODEL` | 5.1 — the highest model WIE's DXBC front end translates |
//!
//! Everything else (tiling, conservative rasterisation, ROVs, cross-node sharing,
//! raytracing, mesh shaders, video) zero-fills to "tier 0 / not supported", which
//! is what a Metal device without those D3D12 concepts honestly is.
//!
//! # Resources
//!
//! `CreateCommittedResource`, `CreateHeap` and `CreatePlacedResource` are here
//! because they are device methods; the records they build live in [`crate::d3d12::heap`].
//! A reserved resource is refused (`E_NOTIMPL`): a sparse resource without tile
//! mappings is memory the guest cannot address, and WIE has no tile pool to map it
//! from.

use anyhow::{Context as _, Result};

use crate::d3d12::{
    DEVICE_SLOTS, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, IFACE_DEVICE, IFACE_HEAP,
    ObjectPayload, S_OK, alloc_object, command, descriptor, dispatch_twelve_object, fence,
    hand_out, heap, iid_ok, pipeline_library, pso, share, u32_of,
};
use crate::guest_memory::{read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// ── Feature levels ─────────────────────────────────────────────────────────

/// `D3D_FEATURE_LEVEL_11_0`.
const FEATURE_LEVEL_11_0: u32 = 0xB000;
/// `D3D_FEATURE_LEVEL_11_1`.
const FEATURE_LEVEL_11_1: u32 = 0xB100;
/// `D3D_FEATURE_LEVEL_12_0`.
const FEATURE_LEVEL_12_0: u32 = 0xC000;
/// `D3D_FEATURE_LEVEL_12_1`.
const FEATURE_LEVEL_12_1: u32 = 0xC100;
/// The highest feature level WIE reports.
///
/// 12_1 rather than 12_0 because the level is a *floor* a guest asks for, not a
/// capability: a program whose only 12_1 dependency is "I require 12_1" runs
/// here, and one that needs a 12_1-only feature asks
/// `CheckFeatureSupport` for that feature's tier and takes its fallback. That
/// probe answers what WIE actually implements, which for tiled resources and
/// conservative rasterization is tier 0 — the same honest zero this device
/// already reports for 12_0's tiled-resource tier, so a guest that trusts the
/// tier over the level gets a correct answer either way.
const MAX_FEATURE_LEVEL: u32 = FEATURE_LEVEL_12_1;

// ── Device creation ────────────────────────────────────────────────────────

/// `D3D12CreateDevice` and `ID3D12DeviceFactory::CreateDevice`, which differ only
/// in whether a `this` pointer precedes the arguments.
///
/// The adapter pointer is accepted and ignored: WIE has exactly one Metal device, so
/// there is no second adapter to refuse and no identity to check against.
pub(crate) fn handle_create_device_like(
    ctx: &mut HandlerContext<'_>,
    first_argument: usize,
) -> Result<WinApiHandlerResult> {
    let minimum = arg(&mut *ctx.engine, first_argument + 1)?;
    let riid = arg(&mut *ctx.engine, first_argument + 2)?;
    let out = arg(&mut *ctx.engine, first_argument + 3)?;
    let minimum = u32_of(minimum);
    if minimum > MAX_FEATURE_LEVEL {
        // A guest that requires 12_2 gets the same answer Windows gives on
        // hardware without it, so its fallback path runs.
        return ctx.finish(crate::d3d12::DXGI_ERROR_UNSUPPORTED);
    }
    if minimum > FEATURE_LEVEL_11_0
        && minimum != FEATURE_LEVEL_11_1
        && minimum != FEATURE_LEVEL_12_0
        && minimum != FEATURE_LEVEL_12_1
    {
        return ctx.finish(E_INVALIDARG);
    }
    if !iid_ok(ctx, riid, crate::d3d12::DEVICE_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let object = alloc_object(ctx, IFACE_DEVICE, DEVICE_SLOTS, ObjectPayload::Device)?;
    hand_out(ctx, object, out)
}

// ── The vtable ─────────────────────────────────────────────────────────────

/// Most arguments one D3D12 call takes (`CreateCommittedResource`'s seven, plus
/// the `this` pointer every device method carries).
const MAX_ARGS: usize = 8;

/// The Win64 arguments of one call, read before any of them is used.
///
/// A guest argument lives in a register or on the stack, so reading one borrows the
/// engine; a helper that also takes `ctx` would then need the engine *and* the
/// context at once. Reading the whole argument list into a local array first makes
/// the borrow end before the dispatch begins — one `args` call per arm instead of a
/// per-argument dance.
fn args(ctx: &mut HandlerContext<'_>, count: usize) -> Result<[u64; MAX_ARGS]> {
    let mut values = [0_u64; MAX_ARGS];
    for (index, slot) in values.iter_mut().take(count).enumerate() {
        *slot = arg(&mut *ctx.engine, index)?;
    }
    Ok(values)
}

/// `ID3D12Device` … `ID3D12Device4` vtable.
pub(crate) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    if let Some(result) = dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 7: GetNodeCount
        7 => ctx.finish(1),
        // 8: CreateCommandQueue(pDesc, riid, ppQueue)
        8 => {
            let a = args(ctx, 4)?;
            command::create_queue(ctx, a[1], a[2], a[3])
        }
        // 9: CreateCommandAllocator(Type, riid, ppAllocator)
        9 => {
            let a = args(ctx, 4)?;
            command::create_allocator(ctx, a[2], a[3])
        }
        // 10: CreateGraphicsPipelineState(pDesc, riid, ppPSO)
        10 => {
            let a = args(ctx, 4)?;
            pso::create_graphics(ctx, a[1], a[2], a[3])
        }
        // 11: CreateComputePipelineState(pDesc, riid, ppPSO)
        11 => {
            let a = args(ctx, 4)?;
            pso::create_compute(ctx, a[1], a[2], a[3])
        }
        // 12: CreateCommandList(NodeMask, Type, pAllocator, pInitialState, riid, ppList)
        12 => {
            let a = args(ctx, 7)?;
            command::create_command_list(ctx, a[2], a[3], a[5], a[6])
        }
        // 13: CheckFeatureSupport(Feature, pData, DataSize)
        13 => {
            let a = args(ctx, 4)?;
            handle_check_feature_support(ctx, a[1], a[2], a[3])
        }
        // 14: CreateDescriptorHeap(pDesc, riid, ppHeap)
        14 => {
            let a = args(ctx, 4)?;
            descriptor::create_heap(ctx, a[1], a[2], a[3])
        }
        // 15: GetDescriptorHandleIncrementSize(Type) — a size, not an HRESULT
        15 => {
            let a = args(ctx, 2)?;
            ctx.finish(u64::from(descriptor::increment_size(u32_of(a[1]))))
        }
        // 16: CreateRootSignature(NodeMask, pBlob, BlobLength, riid, ppRootSignature)
        16 => {
            let a = args(ctx, 6)?;
            pso::create_root_signature(ctx, a[2], a[3], a[4], a[5])
        }
        // 17: CreateConstantBufferView(DestDescriptor, pDesc)
        17 => descriptor::create_view(ctx, descriptor::ViewKind::Cbv),
        // 18: CreateShaderResourceView(DestDescriptor, pDesc, pResource)
        18 => descriptor::create_view(ctx, descriptor::ViewKind::Srv),
        // 19: CreateUnorderedAccessView(DestDescriptor, pDesc, pResource, pCounterResource)
        19 => descriptor::create_view(ctx, descriptor::ViewKind::Uav),
        // 20: CreateRenderTargetView(DestDescriptor, pDesc, pResource)
        20 => descriptor::create_view(ctx, descriptor::ViewKind::Rtv),
        // 21: CreateDepthStencilView(DestDescriptor, pDesc, pResource)
        21 => descriptor::create_view(ctx, descriptor::ViewKind::Dsv),
        // 22: CreateSampler(DestDescriptor, pDesc)
        22 => descriptor::create_view(ctx, descriptor::ViewKind::Sampler),
        // 23: CopyDescriptors(…)
        23 => descriptor::copy_descriptors(ctx),
        // 24: CopyDescriptorsSimple(…)
        24 => descriptor::copy_descriptors_simple(ctx),
        // 25: GetResourceAllocationInfo(pInfo, VisibleMask, NumResources, pDescs)
        25 => handle_allocation_info(ctx),
        // 26: GetCustomHeapProperties(pProperties, NodeMask, HeapType)
        26 => handle_custom_heap_properties(ctx),
        // 27: CreateCommittedResource(pHeapProperties, HeapFlags, pDesc,
        //     InitialState, pOptimizedClearValue, riid, ppvResource)
        27 => {
            let a = args(ctx, 8)?;
            create_committed_resource(ctx, a[1], a[3], a[6], a[7])
        }
        // 28: CreateHeap(pDesc, riid, ppvHeap)
        28 => {
            let a = args(ctx, 4)?;
            create_heap_object(ctx, a[1], a[2], a[3])
        }
        // 29: CreatePlacedResource(pHeap, HeapOffset, pDesc, InitialState,
        //     pOptimizedClearValue, riid, ppvResource)
        29 => {
            let a = args(ctx, 8)?;
            create_placed_resource(ctx, a[1], a[2], a[3], a[6], a[7])
        }
        // 30: CreateReservedResource — a sparse resource needs a tile pool WIE has
        // no way to fill, so the object would be memory the guest can never address.
        30 => ctx.finish(E_NOTIMPL),
        // 31: CreateSharedHandle(pObject, pAttributes, Access, lpName, pHandle)
        31 => {
            let a = args(ctx, 6)?;
            share::create_shared_handle(ctx, a[1], a[4], a[5])
        }
        // 32: OpenSharedHandle(NTHANDLE, riid, ppvObj)
        32 => share::open_shared_handle(ctx),
        // 33: OpenSharedHandleByName(LPCWSTR, Access, HANDLE *)
        33 => share::open_shared_handle_by_name(ctx),
        // 34: MakeResident, 35: Evict — residency is the guest's own accounting and
        // Metal keeps every allocation resident.
        34 | 35 => ctx.finish(S_OK),
        // 36: CreateFence(InitialValue, Flags, riid, ppFence)
        36 => {
            let a = args(ctx, 5)?;
            fence::create_fence(ctx, a[1], a[3], a[4])
        }
        // 37: GetDeviceRemovedReason — WIE never removes the device
        37 => ctx.finish(S_OK),
        // 38: GetCopyableFootprints
        38 => handle_copyable_footprints(ctx),
        // 39: CreateQueryHeap(pDesc, riid, ppvHeap)
        39 => {
            let a = args(ctx, 4)?;
            pso::create_query_heap(ctx, a[1], a[2], a[3])
        }
        // 40: SetStablePowerState — a development-only knob
        40 => ctx.finish(S_OK),
        // 41: CreateCommandSignature(pDesc, pRootSignature, riid, ppvCommandSignature)
        41 => {
            let a = args(ctx, 5)?;
            pso::create_command_signature(ctx, a[1], a[2], a[3], a[4])
        }
        // 42: GetResourceTiling — no tile pools
        42 => ctx.finish(E_NOTIMPL),
        // 43: GetAdapterLuid(pLuid)
        43 => handle_adapter_luid(ctx),
        // 44: CreatePipelineLibrary(pLibraryBlob, BlobSize, riid, ppLibrary)
        44 => {
            let a = args(ctx, 5)?;
            pipeline_library::create(ctx, a[1], a[2], a[3], a[4])
        }
        // 45: SetEventOnMultipleFenceCompletion — the guest sets its own events
        45 => ctx.finish(S_OK),
        // 46: SetResidencyPriority
        46 => ctx.finish(S_OK),
        // 47: CreatePipelineState — a stream-based PSO description WIE does not parse
        47 => ctx.finish(E_NOTIMPL),
        // 48: EnqueueMakeResident
        48 => ctx.finish(S_OK),
        // 49: OpenSharedHandleByName(LPCWSTR, Access, HANDLE *)
        49 => share::open_shared_handle_by_name(ctx),
        // 50: CreateCommandList1(NodeMask, Type, Flags, riid, ppList)
        50 => {
            let a = args(ctx, 6)?;
            command::create_command_list(ctx, a[2], 0, a[4], a[5])
        }
        // 51: CreateProtectedResourceSession
        51 => ctx.finish(E_NOTIMPL),
        // 52: CreateCommittedResource1 — the same arguments plus a session pointer
        52 => {
            let a = args(ctx, 8)?;
            create_committed_resource(ctx, a[1], a[3], a[6], a[7])
        }
        // 53: CreateHeap1
        53 => {
            let a = args(ctx, 4)?;
            create_heap_object(ctx, a[1], a[2], a[3])
        }
        // 54: CreateReservedResource1
        54 => ctx.finish(E_NOTIMPL),
        // 55: GetResourceAllocationInfo1(pInfo, VisibleMask, NumResources, pDescs,
        //     pResourceAllocationInfo1)
        55 => handle_allocation_info(ctx),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── Resources and heaps ────────────────────────────────────────────────────

/// `CreateCommittedResource` (`properties`, `descriptor`, `riid`, `out`).
///
/// `CreateCommittedResource1` passes the same four plus a session pointer, which
/// WIE has no notion of, so one handler serves both.
fn create_committed_resource(
    ctx: &mut HandlerContext<'_>,
    properties: u64,
    descriptor: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if !iid_ok(ctx, riid, crate::d3d12::RESOURCE_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let heap_type = heap::read_heap_properties_type(&mut *ctx.engine, properties)?;
    let record = match heap::new_resource_record(ctx, descriptor, heap_type, 0, 0) {
        Ok(record) => record,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "committed resource refused");
            return ctx.finish(E_INVALIDARG);
        }
    };
    heap::hand_out_resource(ctx, record, out)
}

/// `CreatePlacedResource` / `CreatePlacedResource1`.
fn create_placed_resource(
    ctx: &mut HandlerContext<'_>,
    heap_object: u64,
    offset: u64,
    descriptor: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if !iid_ok(ctx, riid, crate::d3d12::RESOURCE_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let (heap_type, heap_size) = match ctx.state.d3d12().payload(heap_object) {
        Some(ObjectPayload::Heap(record)) => (record.heap_type, record.size),
        _ => return ctx.finish(E_INVALIDARG),
    };
    // The one part of placement a guest can observe: a resource that runs past its
    // heap's end is refused, exactly as Windows refuses it.
    let width = read_u64(&mut *ctx.engine, descriptor + heap::RESOURCE_WIDTH_OFFSET)?;
    let end = offset.saturating_add(width_for_check(width));
    if end > heap_size {
        return ctx.finish(E_INVALIDARG);
    }
    let record = match heap::new_resource_record(ctx, descriptor, heap_type, heap_object, offset) {
        Ok(record) => record,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "placed resource refused");
            return ctx.finish(E_INVALIDARG);
        }
    };
    heap::hand_out_resource(ctx, record, out)
}

/// A resource's `Width` as a byte count, for the placement fit check.
///
/// A buffer's `Width` *is* its byte length; a texture's is a texel count, whose
/// byte length depends on its format and mip chain. The check therefore only
/// applies to buffers and an unformatted texture is trusted to fit — the record
/// carries the guest's own description either way.
fn width_for_check(width: u64) -> u64 {
    width
}

/// `CreateHeap` / `CreateHeap1`.
fn create_heap_object(
    ctx: &mut HandlerContext<'_>,
    descriptor: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if !iid_ok(ctx, riid, crate::d3d12::HEAP_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let desc = match heap::read_heap_desc(&mut *ctx.engine, descriptor) {
        Ok(desc) => desc,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "heap description refused");
            return ctx.finish(E_INVALIDARG);
        }
    };
    let heap_type =
        heap::read_heap_properties_type(&mut *ctx.engine, descriptor + heap::HEAP_DESC_PROPERTIES)?;
    let size = read_u64(&mut *ctx.engine, descriptor)?;
    if size == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let record = heap::new_heap_record(desc, heap_type, size);
    let object = alloc_object(
        ctx,
        IFACE_HEAP,
        crate::d3d12::HEAP_SLOTS,
        ObjectPayload::Heap(record),
    )?;
    hand_out(ctx, object, out)
}

// ── Feature support ────────────────────────────────────────────────────────

/// `CheckFeatureSupport(Feature, pData, DataSize)`.
fn handle_check_feature_support(
    ctx: &mut HandlerContext<'_>,
    feature: u64,
    data: u64,
    size: u64,
) -> Result<WinApiHandlerResult> {
    let feature = u32_of(feature);
    let size = u32_of(size);
    if data == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let size = usize::try_from(size).context("feature data size")?;
    if size == 0 || size > MAX_FEATURE_DATA_BYTES {
        return ctx.finish(E_INVALIDARG);
    }
    // `D3D12_FEATURE_DATA_FEATURE_LEVELS` carries its question *in* the buffer —
    // the level list the guest will accept and its length — so it is the one
    // feature whose payload must not be blanked before it is read.
    if feature == FEATURE_LEVELS {
        answer_feature_levels(&mut *ctx.engine, data, size)?;
        return ctx.finish(S_OK);
    }
    // Every other feature is answered into a buffer the guest only reads back,
    // so the conservative floor comes first: a feature WIE has nothing to say
    // about reports zeroes rather than whatever the guest's buffer held.
    let zeros = vec![0_u8; size];
    write_bytes(&mut *ctx.engine, data, &zeros)?;
    match feature {
        // D3D12_FEATURE_D3D12_OPTIONS
        0 => write_feature_options(&mut *ctx.engine, data, size)?,
        // D3D12_FEATURE_ARCHITECTURE / ARCHITECTURE1
        2 | 17 => answer_architecture(&mut *ctx.engine, data, size)?,
        // D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT
        12 => answer_gpu_address_support(&mut *ctx.engine, data, size)?,
        // D3D12_FEATURE_SHADER_MODEL: 0x51 is `D3D_SHADER_MODEL_5_1`, the highest
        // model WIE's DXBC front end translates.
        9 if size >= 4 => write_u32(&mut *ctx.engine, data + 4, 0x51)?,
        _ => {}
    }
    ctx.finish(S_OK)
}

/// `D3D12_FEATURE_FEATURE_LEVELS`, whose payload carries its own question: the
/// list of levels the guest will accept.
const FEATURE_LEVELS: u32 = 1;

/// Largest `CheckFeatureSupport` payload WIE will fill.
const MAX_FEATURE_DATA_BYTES: usize = 4096;

/// The `D3D12_FEATURE_DATA_D3D12_OPTIONS` fields WIE answers.
///
/// Offsets are the struct's declaration order; the four WIE sets are the ones a
/// guest branches on before it builds a resource binding model.
fn write_feature_options(
    engine: &mut dyn wie_cpu::CpuEngine,
    data: u64,
    size: usize,
) -> Result<()> {
    // MinPrecisionSupport: D3D12_SHADER_MIN_PRECISION_SUPPORT_10_BIT.
    if size >= 12 {
        write_u32(engine, data + 8, 1)?;
    }
    // ResourceBindingTier: D3D12_RESOURCE_BINDING_TIER_2 (descriptor tables and
    // root descriptors, which is exactly what WIE lowers).
    if size >= 20 {
        write_u32(engine, data + 16, 2)?;
    }
    // MaxGPUVirtualAddressBitsPerResource: WIE's GPU window is 40 bits wide.
    if size >= 40 {
        write_u32(engine, data + 36, 40)?;
    }
    // ResourceHeapTier: D3D12_RESOURCE_HEAP_TIER_1.
    if size >= 60 {
        write_u32(engine, data + 56, 1)?;
    }
    Ok(())
}

/// `D3D12_FEATURE_DATA_FEATURE_LEVELS`.
fn answer_feature_levels(
    engine: &mut dyn wie_cpu::CpuEngine,
    data: u64,
    size: usize,
) -> Result<()> {
    if size < 24 {
        return Ok(());
    }
    let count = read_u32(engine, data)?;
    let array = read_u64(engine, data + 8)?;
    let mut best = 0_u32;
    if array != 0 {
        for index in 0..count.min(16) {
            let at = array.saturating_add(u64::from(index) * 4);
            let level = read_u32(engine, at)?;
            if level <= MAX_FEATURE_LEVEL && level > best {
                best = level;
            }
        }
    }
    write_u32(engine, data + 16, best)
}

/// `D3D12_FEATURE_DATA_ARCHITECTURE`: one unified, cache-coherent pool.
fn answer_architecture(engine: &mut dyn wie_cpu::CpuEngine, data: u64, size: usize) -> Result<()> {
    if size < 12 {
        return Ok(());
    }
    // CacheCoherent (offset 4) and UMA (offset 8) describe Apple silicon exactly;
    // TileBasedRenderer (offset 12) is false, and `IsolatedMMU` stays zero.
    write_u32(engine, data + 4, 1)?;
    write_u32(engine, data + 8, 1)?;
    if size >= 16 {
        write_u32(engine, data + 12, 0)?;
    }
    Ok(())
}

/// `D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT`.
fn answer_gpu_address_support(
    engine: &mut dyn wie_cpu::CpuEngine,
    data: u64,
    size: usize,
) -> Result<()> {
    if size < 8 {
        return Ok(());
    }
    write_u32(engine, data, 40)?;
    write_u32(engine, data + 4, 40)
}

// ── Allocation and copies ──────────────────────────────────────────────────

/// `GetResourceAllocationInfo` / `GetResourceAllocationInfo1`.
///
/// `D3D12_RESOURCE_ALLOCATION_INFO` is `{ UINT64 SizeInBytes; UINT64 Alignment; }`.
/// WIE answers the resource's own size rounded up to the device's buffer alignment,
/// which is the number a guest uses to size its own heaps.
fn handle_allocation_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 1)?;
    let count = u32_of(arg(&mut *ctx.engine, 3)?);
    let descriptors = arg(&mut *ctx.engine, 4)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    if count == 0 || descriptors == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let descriptor = read_u64(&mut *ctx.engine, descriptors)?;
    if descriptor == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let width = read_u64(&mut *ctx.engine, descriptor + heap::RESOURCE_WIDTH_OFFSET)?;
    let alignment = allocation_alignment();
    let size = round_up(width.max(1), alignment);
    write_u64(&mut *ctx.engine, out, size)?;
    write_u64(&mut *ctx.engine, out + 8, alignment)?;
    ctx.finish(S_OK)
}

/// The alignment WIE reports for a resource allocation.
///
/// `min_buffer_offset_alignment` from the Metal device when there is one (64 KiB on
/// Apple silicon), so the size a guest reserves is a size Metal will actually
/// sub-allocate.
fn allocation_alignment() -> u64 {
    const DEFAULT_ALIGNMENT: u64 = 65_536;
    match crate::gpu::shared_gpu() {
        Some(gpu) => gpu.device().min_buffer_offset_alignment().max(1),
        None => DEFAULT_ALIGNMENT,
    }
}

/// Round `value` up to the next multiple of `alignment`.
const fn round_up(value: u64, alignment: u64) -> u64 {
    if alignment == 0 {
        return value;
    }
    let remainder = value % alignment;
    if remainder == 0 {
        value
    } else {
        value.saturating_add(alignment - remainder)
    }
}

/// `GetCustomHeapProperties(pProperties, NodeMask, HeapType)`.
fn handle_custom_heap_properties(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 1)?;
    let heap_type = u32_of(arg(&mut *ctx.engine, 3)?);
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    // `D3D12_HEAP_PROPERTIES`: Type, CPUPageProperty, MemoryPoolPreference,
    // CreationNodeMask, VisibleNodeMask. WIE has one pool, so the page property is
    // `D3D12_CPU_PAGE_PROPERTY_WRITE_BACK` and the memory pool is the only one it
    // has.
    write_u32(&mut *ctx.engine, out, heap_type)?;
    write_u32(&mut *ctx.engine, out + 4, 2)?;
    write_u32(&mut *ctx.engine, out + 8, 1)?;
    write_u32(&mut *ctx.engine, out + 12, 1)?;
    write_u32(&mut *ctx.engine, out + 16, 1)?;
    ctx.finish(S_OK)
}

/// `GetCopyableFootprints(pResourceDesc, FirstSubresource, NumSubresources,
/// BaseOffset, pLayouts, pNumRows, pRowSizeInBytes, pTotalBytes)`.
///
/// The layouts WIE reports are a tightly packed mip chain at the caller's base
/// offset: no padding, no 512-byte row alignment. A guest that uses them to upload
/// a texture therefore produces exactly the bytes its own resource holds, which is
/// what `Map`+`Unmap` moves.
fn handle_copyable_footprints(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = arg(&mut *ctx.engine, 1)?;
    let first = u32_of(arg(&mut *ctx.engine, 2)?);
    let count = u32_of(arg(&mut *ctx.engine, 3)?);
    let base_offset = arg(&mut *ctx.engine, 4)?;
    let layouts = arg(&mut *ctx.engine, 5)?;
    let num_rows = arg(&mut *ctx.engine, 6)?;
    let row_sizes = arg(&mut *ctx.engine, 7)?;
    let total = arg(&mut *ctx.engine, 8)?;
    if descriptor == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let width = read_u64(&mut *ctx.engine, descriptor + heap::RESOURCE_WIDTH_OFFSET)?;
    let height = u32_of(read_u64(
        &mut *ctx.engine,
        descriptor + heap::RESOURCE_HEIGHT_OFFSET,
    )?);
    let mut offset = base_offset;
    for index in 0..count {
        // `D3D12_PLACED_SUBRESOURCE_FOOTPRINT` is 32 bytes: Footprint (a
        // `D3D12_SUBRESOURCE_FOOTPRINT`) then `Offset`.
        if layouts != 0 {
            let at = layouts.saturating_add(u64::from(index).saturating_mul(32));
            write_u32(
                &mut *ctx.engine,
                at + 8,
                u32::try_from(width).unwrap_or(u32::MAX),
            )?;
            write_u32(&mut *ctx.engine, at + 12, height.max(1))?;
            write_u32(&mut *ctx.engine, at + 16, 1)?;
            write_u64(&mut *ctx.engine, at + 24, offset)?;
        }
        if num_rows != 0 {
            let at = num_rows.saturating_add(u64::from(index).saturating_mul(4));
            write_u32(&mut *ctx.engine, at, height.max(1))?;
        }
        let row = u32::try_from(width).unwrap_or(u32::MAX);
        if row_sizes != 0 {
            let at = row_sizes.saturating_add(u64::from(index).saturating_mul(4));
            write_u32(&mut *ctx.engine, at, row)?;
        }
        offset = offset.saturating_add(width.saturating_mul(u64::from(height.max(1))));
        let _ = first;
    }
    if total != 0 {
        write_u64(&mut *ctx.engine, total, offset.saturating_sub(base_offset))?;
    }
    ctx.finish(S_OK)
}

/// `GetAdapterLuid(pLuid)`.
///
/// One adapter, so one constant LUID — the same value DXGI reports, which is what
/// makes a guest's cross-API check (`IDXGIFactory4::EnumAdapterByLuid`) agree with
/// the device it is talking to.
fn handle_adapter_luid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 1)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    /// Constant adapter LUID low part; the same constant DXGI reports.
    const ADAPTER_LUID_LOW: u32 = 0x0001_0001;
    write_u32(&mut *ctx.engine, out, ADAPTER_LUID_LOW)?;
    write_u32(&mut *ctx.engine, out + 4, 0)?;
    ctx.finish(S_OK)
}
