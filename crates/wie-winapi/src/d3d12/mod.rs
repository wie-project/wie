//! Handles `d3d12.dll` and `d3d12core.dll` — Direct3D 12 (Tier 5).
//!
//! Pure Rust, on top of `safe-metal` (Metal 3/4) and the DXBC/DXIL front ends in
//! [`crate::gpu::shader`]. No MoltenVK, no vkd3d, no C/C++ shim: a guest's
//! recorded command lists are lowered onto `MTLCommandBuffer`s directly.
//!
//! # Surface
//!
//! Thirteen exports across the two libraries (the eleven `d3d12.dll` names and
//! the two `d3d12core.dll` ones — see [`EXPORTS`] and [`CORE_EXPORTS`]), and one
//! host COM object per D3D12 interface a guest creates. Every object is an
//! extended-COM block from [`crate::host_com::alloc_ext_com_object`] in the
//! [`EXT_COM_D3D12_BASE`] window, so a vtable slot is named
//! `ID3D12_{iface:04X}::Slot{slot:03}` and dispatched back here.
//!
//! # What is real
//!
//! * **Root signatures** are serialized and deserialized in pure Rust (see
//!   [`root_sig`]), in the `RTS0` container a guest gets from
//!   `D3D12SerializeRootSignature`.
//! * **Shaders** go DXBC/DXIL → Naga → MSL → `MTLComputePipelineState` /
//!   `MTLRenderPipelineState` (see [`pso`]).
//! * **Resources** are `MTLBuffer`s and `MTLTexture`s; `UPLOAD`/`READBACK`
//!   resources keep a guest-heap mirror that `Map`/`Unmap` synchronises (see
//!   [`heap`]).
//! * **Command lists** record a pure-Rust stream that `ID3D12CommandQueue::
//!   ExecuteCommandLists` replays into a `safe_metal` command buffer (see
//!   [`command`]).
//! * **Fences** sit on `safe_metal::sync::SharedEvent`, with a host mirror of
//!   the value for the no-GPU case (see [`fence`]).
//!
//! # What is deliberately absent, and answers the way a guest can act on
//!
//! One adapter, no WARP, no D3D11on12 interop: `D3D12CreateDevice` ignores the
//! adapter pointer (WIE has exactly one Metal device) and refuses a minimum
//! feature level above 12_1 with `DXGI_ERROR_UNSUPPORTED`. Raytracing, mesh and
//! amplification shaders, video and protected resources answer `E_NOTIMPL` rather
//! than pretending. `ID3D12Device::CheckFeatureSupport` answers the features WIE
//! can stand behind and zero-fills the rest, so a guest reading an unimplemented
//! feature sees the conservative floor instead of an invented capability.
//!
//! # What else is real
//!
//! * **Shared handles** ([`share`]) are in-process tokens for resources, heaps and
//!   fences: `CreateSharedHandle` mints one, `OpenSharedHandle` returns the object
//!   with a reference, and `OpenSharedHandleByName` mints a second token for a
//!   named object. Cross-process sharing does not exist, because there is one
//!   process.
//! * **Pipeline libraries** ([`pipeline_library`]) store a pipeline state's
//!   bytecode and description, serialize them into a `PPL1` container, and
//!   recompile from that container — so a guest's own PSO cache really is a cache.
//! * **Bundles** record like any other list and are replayed by
//!   `ExecuteBundle` into the list that calls it; `ExecuteCommandLists` drops one
//!   rather than running it out of order.
//! * **Query heaps** answer measured results: Metal's visibility counter for
//!   occlusion, the GPU clock for timestamps, and the recorded stream's own counts
//!   for pipeline statistics.
//!
//! # Device objects
//!
//! Everything a guest creates is tracked in [`D3D12State`], keyed by the guest
//! VA of the COM object, and dropped when its reference count reaches zero. The
//! state lives in the `dll_states` slot [`crate::DllId::D3D12`], so a guest that
//! never touches D3D12 pays one null pointer for it.

use anyhow::Result;
use foldhash::HashMap;

use crate::fake_va::EXT_COM_D3D12_BASE;
use crate::guest_memory::{read_bytes, write_u64};
use crate::host_com::{ComRefCounter, IID_IUNKNOWN, alloc_ext_com_object};
use crate::soft_dispatch::SoftHandler;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

pub(crate) mod command;
pub(crate) mod descriptor;
pub(crate) mod device;
pub(crate) mod fence;
pub(crate) mod heap;
mod iids;
pub(crate) mod list;
pub(crate) mod pipeline_library;
pub(crate) mod pso;
pub(crate) mod replay;
pub(crate) mod root_sig;
pub(crate) mod share;

#[cfg(test)]
mod tests;

use command::{CommandListRecord, QueueRecord};
use descriptor::DescriptorHeapRecord;
use fence::FenceRecord;
use heap::{HeapRecord, ResourceRecord};
use pipeline_library::PipelineLibraryRecord;
use pso::{CommandSignatureRecord, PipelineStateRecord, QueryHeapRecord, RootSignatureRecord};
use share::SharedHandleRecord;

// ── HRESULTs ───────────────────────────────────────────────────────────────

/// `S_OK`.
pub(crate) const S_OK: u64 = 0;
/// `E_NOTIMPL` — this method (or this method's real behaviour) is absent.
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE` — the object does not answer the `IID`.
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER` — a required out-pointer was null.
pub(crate) const E_POINTER: u64 = 0x8000_4003;
/// `E_OUTOFMEMORY` — the guest heap or the host refused an allocation.
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// `E_INVALIDARG` — the request cannot be served as asked.
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_FAIL` — the request was understood and the host refused it.
pub(crate) const E_FAIL: u64 = 0x8000_4005;
/// `DXGI_ERROR_UNSUPPORTED` — no device for the feature level asked for.
pub(crate) const DXGI_ERROR_UNSUPPORTED: u64 = 0x887A_0004;
/// `DXGI_ERROR_NOT_FOUND` — private data / a name nobody set.
pub(crate) const DXGI_ERROR_NOT_FOUND: u64 = 0x887A_0002;

// ── Interface ids ──────────────────────────────────────────────────────────

/// `ID3D12Device` … `ID3D12Device4`.
///
/// One interface id covers the whole version ladder: WIE hands out one object
/// per family and its vtable is as long as `ID3D12Device4`, so a guest that
/// `QueryInterface`d `ID3D12Device4` calls real slots rather than past the end.
pub(crate) const IFACE_DEVICE: u16 = EXT_COM_D3D12_BASE;
/// `ID3D12CommandQueue`.
pub(crate) const IFACE_COMMAND_QUEUE: u16 = EXT_COM_D3D12_BASE + 1;
/// `ID3D12CommandAllocator`.
pub(crate) const IFACE_COMMAND_ALLOCATOR: u16 = EXT_COM_D3D12_BASE + 2;
/// `ID3D12GraphicsCommandList`.
pub(crate) const IFACE_GRAPHICS_COMMAND_LIST: u16 = EXT_COM_D3D12_BASE + 3;
/// `ID3D12DescriptorHeap`.
pub(crate) const IFACE_DESCRIPTOR_HEAP: u16 = EXT_COM_D3D12_BASE + 4;
/// `ID3D12Heap`.
pub(crate) const IFACE_HEAP: u16 = EXT_COM_D3D12_BASE + 5;
/// `ID3D12Resource`.
pub(crate) const IFACE_RESOURCE: u16 = EXT_COM_D3D12_BASE + 6;
/// `ID3D12PipelineState`.
pub(crate) const IFACE_PIPELINE_STATE: u16 = EXT_COM_D3D12_BASE + 7;
/// `ID3D12RootSignature`.
pub(crate) const IFACE_ROOT_SIGNATURE: u16 = EXT_COM_D3D12_BASE + 8;
/// `ID3D12CommandSignature`.
pub(crate) const IFACE_COMMAND_SIGNATURE: u16 = EXT_COM_D3D12_BASE + 9;
/// `ID3D12QueryHeap`.
pub(crate) const IFACE_QUERY_HEAP: u16 = EXT_COM_D3D12_BASE + 10;
/// `ID3D12Fence`.
pub(crate) const IFACE_FENCE: u16 = EXT_COM_D3D12_BASE + 11;
/// `ID3D12RootSignatureDeserializer` (a plain `IUnknown` object).
pub(crate) const IFACE_ROOT_SIGNATURE_DESERIALIZER: u16 = EXT_COM_D3D12_BASE + 12;
/// `ID3D12VersionedRootSignatureDeserializer` (a plain `IUnknown` object).
pub(crate) const IFACE_VERSIONED_ROOT_SIGNATURE_DESERIALIZER: u16 = EXT_COM_D3D12_BASE + 13;
/// `ID3D12Debug` … `ID3D12Debug1` (`D3D12GetDebugInterface`).
pub(crate) const IFACE_DEBUG: u16 = EXT_COM_D3D12_BASE + 14;
/// `ID3D12DeviceFactory` (`D3D12GetInterface`, `D3D12CreateDeviceFactory`).
pub(crate) const IFACE_DEVICE_FACTORY: u16 = EXT_COM_D3D12_BASE + 15;
/// `ID3DBlob` — the blob a `D3D12SerializeRootSignature` hands back.
///
/// A D3D12-window interface rather than a `d3dcompiler` one: that module's blob
/// table is private to it, and the five slots are the whole contract, so a guest
/// cannot tell the two apart.
pub(crate) const IFACE_D3D_BLOB: u16 = EXT_COM_D3D12_BASE + 16;
/// `ID3D12PipelineLibrary` (with `ID3D12PipelineLibrary1` answering the same
/// object).
pub(crate) const IFACE_PIPELINE_LIBRARY: u16 = EXT_COM_D3D12_BASE + 17;

// ── Vtable sizes ───────────────────────────────────────────────────────────
//
// `IUnknown` is slots 0..=2 on every object; `ID3D12Object` adds 3..=6;
// `ID3D12DeviceChild` adds `GetDevice` at 7; `ID3D12Pageable` adds nothing.

/// `IUnknown` (3) + `ID3D12Object` (4) + `ID3D12Device` … `ID3D12Device4`.
pub(crate) const DEVICE_SLOTS: u8 = 56;
/// `IUnknown` (3) + `ID3D12Object` (4) + `ID3D12CommandQueue`'s 11 methods.
pub(crate) const COMMAND_QUEUE_SLOTS: u8 = 18;
/// `IUnknown` (3) + `ID3D12Object` (4) + `Reset`.
pub(crate) const COMMAND_ALLOCATOR_SLOTS: u8 = 8;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + `GetType` +
/// `ID3D12GraphicsCommandList`'s 48 methods.
pub(crate) const GRAPHICS_COMMAND_LIST_SLOTS: u8 = 57;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + `GetDesc` + the two
/// handle getters.
pub(crate) const DESCRIPTOR_HEAP_SLOTS: u8 = 11;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + `GetDesc`.
pub(crate) const HEAP_SLOTS: u8 = 9;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + the seven resource
/// methods.
pub(crate) const RESOURCE_SLOTS: u8 = 15;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + `GetCachedBlob`.
pub(crate) const PIPELINE_STATE_SLOTS: u8 = 9;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice`.
pub(crate) const ROOT_SIGNATURE_SLOTS: u8 = 8;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + `GetDesc`.
pub(crate) const COMMAND_SIGNATURE_SLOTS: u8 = 9;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice`.
pub(crate) const QUERY_HEAP_SLOTS: u8 = 8;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + the three fence methods.
pub(crate) const FENCE_SLOTS: u8 = 11;
/// `IUnknown` (3) + `GetRootSignatureDesc`.
pub(crate) const DESERIALIZER_SLOTS: u8 = 4;
/// `IUnknown` (3) + `GetRootSignatureDescAtVersion` +
/// `GetUnconvertedRootSignatureDesc`.
pub(crate) const VERSIONED_DESERIALIZER_SLOTS: u8 = 5;
/// `IUnknown` (3) + `EnableDebugLayer`.
pub(crate) const DEBUG_SLOTS: u8 = 4;
/// `IUnknown` (3) + `GetConfigFlags` + `CreateDevice` +
/// `GetConfigurationInterface` + `EnableExperimentalFeatures` +
/// `GetEnabledExperimentalFeatures`.
pub(crate) const DEVICE_FACTORY_SLOTS: u8 = 9;
/// `IUnknown` (3) + `GetBufferPointer` + `GetBufferSize`.
pub(crate) const BLOB_SLOTS: u8 = 5;
/// `IUnknown` (3) + `ID3D12Object` (4) + `GetDevice` + the library's five
/// methods (`GetSerializedSize`, `Serialize`, `StorePipeline`,
/// `LoadGraphicsPipeline`, `LoadComputePipeline`), plus `LoadPipeline` from
/// `ID3D12PipelineLibrary1`.
pub(crate) const PIPELINE_LIBRARY_SLOTS: u8 = 14;

pub(crate) use iids::*;

// ── Object model ───────────────────────────────────────────────────────────

/// One live D3D12 guest object: its COM reference count and what it is.
pub(crate) struct ObjectRecord {
    refs: ComRefCounter,
    payload: ObjectPayload,
}

/// What a D3D12 COM object actually is.
///
/// A single flat enum rather than a map per kind: every cross-object reference a
/// handler needs (a resource's heap, a command list's allocator) is a guest VA,
/// so one table answers all of them with one lookup.
pub(crate) enum ObjectPayload {
    /// `ID3D12Device` … `ID3D12Device4`: the object is a token, the state is here.
    Device,
    /// `ID3D12CommandQueue`.
    Queue(QueueRecord),
    /// `ID3D12CommandAllocator` — nothing but its list type, which the lists it
    /// serves already carry.
    Allocator,
    /// `ID3D12GraphicsCommandList`.
    CommandList(Box<CommandListRecord>),
    /// `ID3D12DescriptorHeap`.
    DescriptorHeap(Box<DescriptorHeapRecord>),
    /// `ID3D12Heap`.
    Heap(HeapRecord),
    /// `ID3D12Resource`.
    Resource(Box<ResourceRecord>),
    /// `ID3D12PipelineState`.
    PipelineState(Box<PipelineStateRecord>),
    /// `ID3D12RootSignature`.
    RootSignature(Box<RootSignatureRecord>),
    /// `ID3D12CommandSignature`.
    CommandSignature(CommandSignatureRecord),
    /// `ID3D12QueryHeap` — its slots, and the Metal buffer an occlusion query is
    /// counted into.
    QueryHeap(Box<QueryHeapRecord>),
    /// `ID3D12PipelineLibrary` (and `…1`).
    PipelineLibrary(Box<PipelineLibraryRecord>),
    /// `ID3D12Fence`.
    Fence(FenceRecord),
    /// `ID3D12RootSignatureDeserializer`.
    ///
    /// The description is *parsed* at creation — a malformed blob never produces
    /// an object — and then dropped: `GetRootSignatureDesc` answers `E_NOTIMPL`,
    /// because handing back a `D3D12_ROOT_SIGNATURE_DESC` would mean publishing a
    /// tree of guest pointers WIE has no way to keep alive.
    Deserializer,
    /// `ID3D12VersionedRootSignatureDeserializer`, under the same rule.
    VersionedDeserializer,
    /// `ID3D12Debug` / `ID3D12Debug1`.
    Debug,
    /// `ID3D12DeviceFactory`.
    DeviceFactory,
    /// `ID3DBlob` — the `RTS0` bytes `D3D12SerializeRootSignature` produced.
    Blob(BlobRecord),
}

/// One `ID3DBlob` payload: the guest block the bytes live in, plus its length.
///
/// Kept here rather than borrowed from `crate::d3dcompiler`: that module's blob
/// table is private to it and its `ID3DBlob` vtable is these same five slots, so
/// the object a guest receives is interchangeable. The block is freed by
/// [`dispatch_iunknown`]'s `Release` arm, which is why the address travels with
/// the record instead of in a side table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlobRecord {
    data_va: u64,
    size: usize,
}

impl BlobRecord {
    /// A blob over `size` bytes at `data_va` (0 for an empty blob).
    pub(crate) const fn new(data_va: u64, size: usize) -> Self {
        Self { data_va, size }
    }

    /// Guest VA of the payload, or 0 for an empty blob.
    pub(crate) const fn data_va(self) -> u64 {
        self.data_va
    }

    /// Payload length in bytes.
    pub(crate) const fn size(self) -> usize {
        self.size
    }
}

/// Everything `d3d12.dll` / `d3d12core.dll` keep between calls.
#[derive(Default)]
pub struct D3D12State {
    objects: HashMap<u64, ObjectRecord>,
    /// Next descriptor-heap ordinal, which fixes the heap's CPU and GPU handle
    /// windows (see [`descriptor`]).
    next_heap_ordinal: u32,
    /// Next buffer ordinal, which fixes the resource's own slice of the GPU
    /// virtual-address space (see [`heap`]).
    next_gpu_ordinal: u32,
    /// The in-process NT handles `CreateSharedHandle` has handed out, keyed by
    /// the handle value a guest holds (see [`share`]).
    shared_handles: HashMap<u64, SharedHandleRecord>,
    /// Next shared-handle token.
    next_shared_handle: u32,
}

impl std::fmt::Debug for D3D12State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D3D12State")
            .field("objects", &self.objects.len())
            .field("descriptor_heaps", &self.next_heap_ordinal)
            .field("gpu_addresses", &self.next_gpu_ordinal)
            .finish()
    }
}

impl D3D12State {
    /// Take ownership of a newly allocated guest object at one reference.
    pub(crate) fn insert(&mut self, object: u64, payload: ObjectPayload) {
        self.objects.insert(
            object,
            ObjectRecord {
                refs: ComRefCounter::new(),
                payload,
            },
        );
    }

    /// The payload behind `object`, if WIE handed that pointer out.
    pub(crate) fn payload(&self, object: u64) -> Option<&ObjectPayload> {
        self.objects.get(&object).map(|record| &record.payload)
    }

    /// The payload behind `object`, for mutation.
    pub(crate) fn payload_mut(&mut self, object: u64) -> Option<&mut ObjectPayload> {
        self.objects
            .get_mut(&object)
            .map(|record| &mut record.payload)
    }

    /// Every object VA currently alive — the test fixture's leak check.
    #[cfg(test)]
    pub(crate) fn live_objects(&self) -> usize {
        self.objects.len()
    }

    /// One `AddRef`; an untracked pointer reports itself live instead of
    /// resurrecting a record that was already freed.
    pub(crate) fn add_ref(&mut self, object: u64) -> u32 {
        match self.objects.get_mut(&object) {
            Some(record) => record.refs.add_ref(),
            None => 1,
        }
    }

    /// One `Release`: the new count, or 0 once the object is gone.
    pub(crate) fn release(&mut self, object: u64) -> u32 {
        let Some(record) = self.objects.get_mut(&object) else {
            return 0;
        };
        if record.refs.release() {
            self.objects.remove(&object);
            return 0;
        }
        record.refs.count()
    }

    /// The `IID`s the object at `object` answers besides `IUnknown`.
    ///
    /// Read from the record WIE allocated, never from the caller: a pointer WIE
    /// never handed out claims nothing, so a stale `QueryInterface` cannot
    /// resurrect an interface.
    pub(crate) fn answered_iids(&self, object: u64) -> &'static [[u8; 16]] {
        match self.payload(object) {
            Some(ObjectPayload::Device) => DEVICE_IIDS,
            Some(ObjectPayload::Queue(_)) => QUEUE_IIDS,
            Some(ObjectPayload::Allocator) => ALLOCATOR_IIDS,
            Some(ObjectPayload::CommandList(_)) => COMMAND_LIST_IIDS,
            Some(ObjectPayload::DescriptorHeap(_)) => DESCRIPTOR_HEAP_IIDS,
            Some(ObjectPayload::Heap(_)) => HEAP_IIDS,
            Some(ObjectPayload::Resource(_)) => RESOURCE_IIDS,
            Some(ObjectPayload::PipelineState(_)) => PIPELINE_STATE_IIDS,
            Some(ObjectPayload::RootSignature(_)) => ROOT_SIGNATURE_IIDS,
            Some(ObjectPayload::CommandSignature(_)) => COMMAND_SIGNATURE_IIDS,
            Some(ObjectPayload::QueryHeap(_)) => QUERY_HEAP_IIDS,
            Some(ObjectPayload::PipelineLibrary(_)) => PIPELINE_LIBRARY_IIDS,
            Some(ObjectPayload::Fence(_)) => FENCE_IIDS,
            Some(ObjectPayload::Deserializer) => DESERIALIZER_IIDS,
            Some(ObjectPayload::VersionedDeserializer) => VERSIONED_DESERIALIZER_IIDS,
            Some(ObjectPayload::Debug) => DEBUG_IIDS,
            Some(ObjectPayload::DeviceFactory) => DEVICE_FACTORY_IIDS,
            Some(ObjectPayload::Blob(_)) => root_sig::BLOB_IIDS,
            None => &[],
        }
    }

    /// Every object in the table, with its payload.
    ///
    /// The lookup the "find the one object of a kind" helpers build on (a resource
    /// by GPU address, a descriptor heap by ordinal). A linear scan is the honest
    /// shape for a table of tens of entries, and it keeps one table rather than one
    /// per kind.
    pub(crate) fn objects(&self) -> impl Iterator<Item = (u64, &ObjectPayload)> {
        self.objects
            .iter()
            .map(|(object, record)| (*object, &record.payload))
    }

    /// The next buffer slice of the GPU virtual-address space, or 0 once it is
    /// exhausted.
    pub(crate) fn take_gpu_va(&mut self) -> u64 {
        let ordinal = self.next_gpu_ordinal;
        if usize::try_from(ordinal).is_ok_and(|o| o >= heap::MAX_RESOURCES as usize)
            || usize::try_from(ordinal).is_err()
        {
            return 0;
        }
        self.next_gpu_ordinal = ordinal.saturating_add(1);
        heap::gpu_va_for(ordinal)
    }

    /// The next descriptor-heap ordinal, or `None` once the handle windows are
    /// exhausted.
    ///
    /// Ordinals are bounded because the ordinal picks the heap's 16 MiB slice of
    /// the synthetic GPU/CPU descriptor windows; an unbounded ordinal would
    /// eventually alias a heap a guest already holds handles into.
    pub(crate) fn take_heap_ordinal(&mut self) -> Option<u32> {
        let ordinal = self.next_heap_ordinal;
        if usize::try_from(ordinal).ok()? >= descriptor::MAX_DESCRIPTOR_HEAPS {
            return None;
        }
        self.next_heap_ordinal = ordinal.saturating_add(1);
        Some(ordinal)
    }
}

// ── Dispatch ───────────────────────────────────────────────────────────────

/// Dispatch a `d3d12.dll` / `d3d12core.dll` export or an extended-COM vtable
/// slot.
pub fn dispatch_d3d12(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let Some((iface, slot)) = parse_ext_slot(name) else {
        return crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name);
    };
    let this = ctx.engine.read_rcx()?;
    if slot <= 2 {
        return Ok(Some(dispatch_iunknown(ctx, this, slot)?));
    }
    match iface {
        IFACE_DEVICE => Ok(Some(device::dispatch(ctx, slot)?)),
        IFACE_COMMAND_QUEUE => Ok(Some(command::dispatch_queue(ctx, slot)?)),
        IFACE_COMMAND_ALLOCATOR => Ok(Some(command::dispatch_allocator(ctx, slot)?)),
        IFACE_GRAPHICS_COMMAND_LIST => Ok(Some(command::dispatch_command_list(ctx, slot)?)),
        IFACE_DESCRIPTOR_HEAP => Ok(Some(descriptor::dispatch_heap(ctx, slot)?)),
        IFACE_HEAP => Ok(Some(heap::dispatch_heap(ctx, slot)?)),
        IFACE_RESOURCE => Ok(Some(heap::dispatch_resource(ctx, slot)?)),
        IFACE_PIPELINE_STATE => Ok(Some(pso::dispatch_pipeline_state(ctx, slot)?)),
        IFACE_ROOT_SIGNATURE => Ok(Some(pso::dispatch_root_signature(ctx, slot)?)),
        IFACE_COMMAND_SIGNATURE => Ok(Some(pso::dispatch_command_signature(ctx, slot)?)),
        IFACE_QUERY_HEAP => Ok(Some(pso::dispatch_query_heap(ctx, slot)?)),
        IFACE_PIPELINE_LIBRARY => Ok(Some(pipeline_library::dispatch(ctx, slot)?)),
        IFACE_FENCE => Ok(Some(fence::dispatch(ctx, slot)?)),
        IFACE_ROOT_SIGNATURE_DESERIALIZER
        | IFACE_VERSIONED_ROOT_SIGNATURE_DESERIALIZER
        | IFACE_DEBUG
        | IFACE_DEVICE_FACTORY => Ok(Some(dispatch_leaf_object(ctx, iface, slot)?)),
        IFACE_D3D_BLOB => Ok(Some(root_sig::blob_slot(ctx, this, slot)?)),
        _ => Ok(Some(ctx.finish(E_NOINTERFACE)?)),
    }
}

/// Split `"ID3D12_0304::Slot011"` into `(0x0304, 11)`.
///
/// The inverse of [`crate::fake_va::ext_com_method_name`], not a second
/// convention: the hex interface id is what tells two `ID3D12*` interfaces
/// apart, since both call slot 3 `GetDevice`.
fn parse_ext_slot(name: &str) -> Option<(u16, u8)> {
    let (prefix, rest) = name.split_once("::Slot")?;
    let hex = prefix.strip_prefix("ID3D12_")?;
    let iface = u16::from_str_radix(hex, 16).ok()?;
    let slot = rest.parse::<u8>().ok()?;
    Some((iface, slot))
}

/// The four object types that carry no payload beyond their identity, so their
/// whole vtable is `IUnknown` plus a handful of methods WIE answers directly.
fn dispatch_leaf_object(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match (iface, slot) {
        // ── ID3D12RootSignatureDeserializer / …Versioned… ─────────────────
        //
        // The description a deserializer holds is a tree of guest pointers
        // (parameter arrays, descriptor ranges, static samplers) that would have
        // to be marshalled into stable guest memory to be handed back. WIE
        // validates the blob at creation — a malformed one never produces an
        // object — and answers `E_NOTIMPL` here rather than publishing a graph
        // it cannot keep alive; the guest already has the bytes it passed in.
        (IFACE_ROOT_SIGNATURE_DESERIALIZER, 3) => ctx.finish(E_NOTIMPL),
        (IFACE_VERSIONED_ROOT_SIGNATURE_DESERIALIZER, 3 | 4) => ctx.finish(E_NOTIMPL),
        // ── ID3D12Debug / ID3D12Debug1 ─────────────────────────────────────
        //
        // The debug layer is a guest-side validation feature with no host
        // counterpart: WIE has no command-queue validator to enable, and turning
        // one on would only report the guest's own misuse back into a session
        // that cannot act on it. `SetEnableGPUBasedValidation` and
        // `SetEnableSynchronizedCommandQueueValidation` are accepted and
        // recorded nowhere.
        (IFACE_DEBUG, 3..=5) => ctx.finish(S_OK),
        // ── ID3D12DeviceFactory ────────────────────────────────────────────
        //
        // `GetConfigFlags` reports no flags (WIE enables no debug layer),
        // `CreateDevice` behaves like `D3D12CreateDevice`, and the experimental
        // feature knobs accept and ignore, matching `D3D12EnableExperimentalFeatures`.
        (IFACE_DEVICE_FACTORY, 7) => {
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        (IFACE_DEVICE_FACTORY, 8) => device::handle_create_device_like(ctx, 1),
        (IFACE_DEVICE_FACTORY, 9..=11) => ctx.finish(E_NOTIMPL),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── COM plumbing ───────────────────────────────────────────────────────────

/// Slots 0..=2 for every D3D12 object: `QueryInterface`, `AddRef`, `Release`.
fn dispatch_iunknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 0: QueryInterface(this, riid, ppvObject)
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            if riid_ptr == 0 {
                write_u64(&mut *ctx.engine, ppv, 0)?;
                return ctx.finish(E_NOINTERFACE);
            }
            let mut iid = [0_u8; 16];
            read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
            let answered =
                iid == IID_IUNKNOWN || ctx.state.d3d12().answered_iids(this).contains(&iid);
            if answered {
                ctx.state.d3d12().add_ref(this);
                write_u64(&mut *ctx.engine, ppv, this)?;
                return ctx.finish(S_OK);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(E_NOINTERFACE)
        }
        // 1: AddRef
        1 => {
            let refs = ctx.state.d3d12().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        // 2: Release
        _ => {
            // A released resource or blob owns guest-heap bytes WIE allocated on
            // its behalf; the record goes with the object, so read the address
            // out before the release drops it.
            let mapped = match ctx.state.d3d12().payload(this) {
                Some(ObjectPayload::Resource(resource)) => resource.mapped_va(),
                Some(ObjectPayload::Blob(blob)) => blob.data_va(),
                _ => 0,
            };
            let refs = ctx.state.d3d12().release(this);
            if refs == 0 && mapped != 0 {
                free_guest(ctx, mapped);
            }
            ctx.finish(u64::from(refs))
        }
    }
}

/// The four `ID3D12Object` slots every D3D12 object shares (3..=6).
///
/// Private data is accepted and dropped — nothing in WIE reads it back, and
/// `GetPrivateData` says so with `DXGI_ERROR_NOT_FOUND` rather than inventing a
/// blob. `SetName` is the same shape: a debugging label with no reader here.
pub(crate) fn dispatch_twelve_object(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let result = match slot {
        // 3: GetPrivateData
        3 => ctx.finish(DXGI_ERROR_NOT_FOUND)?,
        // 4: SetPrivateData, 5: SetPrivateDataInterface, 6: SetName
        4..=6 => ctx.finish(S_OK)?,
        _ => return Ok(None),
    };
    Ok(Some(result))
}

/// The one `ID3D12DeviceChild` slot every child object shares: `GetDevice`.
///
/// WIE hands out one device per process, so `GetDevice` answers the device the
/// guest created. A guest that never created one gets the null pointer the
/// out-parameter started as, which is what the contract allows: the device is
/// owned by the caller, not referenced here.
pub(crate) fn dispatch_get_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 1)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let device = ctx.state.d3d12().first_device();
    write_u64(&mut *ctx.engine, out, device)?;
    ctx.finish(S_OK)
}

impl D3D12State {
    /// The first live device object, or 0 when the guest has not created one.
    pub(crate) fn first_device(&self) -> u64 {
        self.objects
            .iter()
            .find(|(_, record)| matches!(record.payload, ObjectPayload::Device))
            .map(|(object, _)| *object)
            .unwrap_or(0)
    }
}

/// Allocate a D3D12 COM object with `slots` vtable entries and record it.
///
/// Returns `Ok(0)` when the guest heap is exhausted; the caller turns that into
/// `E_OUTOFMEMORY` through [`hand_out`].
pub(crate) fn alloc_object(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slots: u8,
    payload: ObjectPayload,
) -> Result<u64> {
    let object = alloc_ext_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    if object != 0 {
        ctx.state.d3d12().insert(object, payload);
    }
    Ok(object)
}

/// Store a freshly created object through a guest out-pointer.
///
/// `E_POINTER` for a null out-pointer, `E_OUTOFMEMORY` when the heap refused the
/// object, `S_OK` otherwise.
pub(crate) fn hand_out(
    ctx: &mut HandlerContext<'_>,
    object: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// A guest argument truncated to the `u32` the API declares.
///
/// Every D3D12 enum, count and flag is 32 bits wide even though the Win64 ABI
/// passes it in a 64-bit register, so a handler that compared the full value would
/// reject a guest whose upper bits happen to be dirty.
pub(crate) fn u32_of(value: u64) -> u32 {
    value as u32
}

/// Read a guest `REFIID` and report whether the object may answer it.
pub(crate) fn iid_ok(ctx: &mut HandlerContext<'_>, riid: u64, family: &[[u8; 16]]) -> Result<bool> {
    if riid == 0 {
        return Ok(false);
    }
    let mut iid = [0_u8; 16];
    read_bytes(&mut *ctx.engine, riid, &mut iid)?;
    Ok(iid == IID_IUNKNOWN || family.contains(&iid))
}

/// Allocate `size` bytes of guest heap; 0 means the heap is exhausted.
pub(crate) fn alloc_guest(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(&mut *ctx.engine, size)
}

/// Release a guest-heap block. Reports whether it was live.
pub(crate) fn free_guest(ctx: &mut HandlerContext<'_>, address: u64) -> bool {
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .free_coherent(&mut *ctx.engine, address)
}

// ── Exports ────────────────────────────────────────────────────────────────

/// The `d3d12.dll` export census (11 names).
pub(crate) const EXPORTS: &[&str] = &[
    "d3d12createdevice",
    "d3d12getdebuginterface",
    "d3d12serializerootsignature",
    "d3d12createrootsignaturedeserializer",
    "d3d12serializeversionedrootsignature",
    "d3d12createversionedrootsignaturedeserializer",
    "d3d12enableexperimentalfeatures",
    "d3d12createdevicefactory",
    "d3d12getinterface",
    "d3d12createversionedrootsignaturedeserializerfromsubobjectinlibrary",
    "d3d12corecreatelayereddevice",
];

/// The `d3d12core.dll` export census (2 names).
///
/// A separate list rather than one flat table because the two libraries are two
/// real modules on Windows and `is_winapi_implemented` reports per library;
/// both route to the same handlers, since `d3d12core` exists only to hand
/// `d3d12` its layered device and neither has state of its own.
pub(crate) const CORE_EXPORTS: &[&str] =
    &["d3d12coregetlayereddevicesize", "d3d12coreregisterlayers"];

/// The export dispatch table: both libraries' names, one handler each.
///
/// Hand-kept rather than a `soft_exports!` row list because the census is split
/// across two libraries ([`EXPORTS`] / [`CORE_EXPORTS`]) while the dispatch is
/// one table — the macro expands a single list into both halves, which is the
/// wrong shape here. `d3d12::tests` pins the split.
const DISPATCH: &[(&str, SoftHandler)] = &[
    ("d3d12createdevice", handle_create_device),
    ("d3d12getdebuginterface", handle_get_debug_interface),
    (
        "d3d12serializerootsignature",
        handle_serialize_root_signature,
    ),
    (
        "d3d12createrootsignaturedeserializer",
        handle_create_root_signature_deserializer,
    ),
    (
        "d3d12serializeversionedrootsignature",
        handle_serialize_versioned_root_signature,
    ),
    (
        "d3d12createversionedrootsignaturedeserializer",
        handle_create_versioned_root_signature_deserializer,
    ),
    (
        "d3d12enableexperimentalfeatures",
        handle_enable_experimental_features,
    ),
    ("d3d12createdevicefactory", handle_create_device_factory),
    ("d3d12getinterface", handle_get_interface),
    (
        "d3d12createversionedrootsignaturedeserializerfromsubobjectinlibrary",
        handle_create_versioned_deserializer_from_library,
    ),
    (
        "d3d12corecreatelayereddevice",
        handle_core_create_layered_device,
    ),
    (
        "d3d12coregetlayereddevicesize",
        handle_core_get_layered_device_size,
    ),
    ("d3d12coreregisterlayers", handle_core_register_layers),
];

// ── Export handlers ────────────────────────────────────────────────────────

/// `HRESULT D3D12CreateDevice(IUnknown *pAdapter, D3D_FEATURE_LEVEL
/// MinimumFeatureLevel, REFIID riid, void **ppDevice)`
fn handle_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // `D3D12CreateDevice(pAdapter, MinimumFeatureLevel, riid, ppDevice)` — no `this`,
    // unlike the device factory's method of the same shape.
    device::handle_create_device_like(ctx, 0)
}

/// `HRESULT D3D12GetDebugInterface(REFIID riid, void **ppvDebug)`
fn handle_get_debug_interface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let riid = arg(&mut *ctx.engine, 0)?;
    let out = arg(&mut *ctx.engine, 1)?;
    if !iid_ok(ctx, riid, DEBUG_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let object = alloc_object(ctx, IFACE_DEBUG, DEBUG_SLOTS, ObjectPayload::Debug)?;
    hand_out(ctx, object, out)
}

/// `HRESULT D3D12SerializeRootSignature(const D3D12_ROOT_SIGNATURE_DESC *,
/// D3D_ROOT_SIGNATURE_VERSION, ID3DBlob **, ID3DBlob **)`
fn handle_serialize_root_signature(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    root_sig::handle_serialize(ctx, false)
}

/// `HRESULT D3D12SerializeVersionedRootSignature(const
/// D3D12_VERSIONED_ROOT_SIGNATURE_DESC *, ID3DBlob **, ID3DBlob **)`
fn handle_serialize_versioned_root_signature(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    root_sig::handle_serialize(ctx, true)
}

/// `HRESULT D3D12CreateRootSignatureDeserializer(LPCVOID pSrcData, SIZE_T
/// SrcDataSizeInBytes, REFIID, void **ppRootSignatureDeserializer)`
fn handle_create_root_signature_deserializer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    root_sig::handle_create_deserializer(
        ctx,
        root_sig::DeserializerKind {
            interface: IFACE_ROOT_SIGNATURE_DESERIALIZER,
            slots: DESERIALIZER_SLOTS,
            family: DESERIALIZER_IIDS,
            versioned: false,
        },
    )
}

/// `HRESULT D3D12CreateVersionedRootSignatureDeserializer(LPCVOID pSrcData,
/// SIZE_T SrcDataSizeInBytes, REFIID, void **ppRootSignatureDeserializer)`
fn handle_create_versioned_root_signature_deserializer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    root_sig::handle_create_deserializer(
        ctx,
        root_sig::DeserializerKind {
            interface: IFACE_VERSIONED_ROOT_SIGNATURE_DESERIALIZER,
            slots: VERSIONED_DESERIALIZER_SLOTS,
            family: VERSIONED_DESERIALIZER_IIDS,
            versioned: true,
        },
    )
}

/// `HRESULT D3D12EnableExperimentalFeatures(UINT NumFeatures, const IID
/// *pIIDs, void *pConfigurationStructs, UINT *pConfigurationStructSizes)`
///
/// No feature WIE implements is gated behind the experimental switch, so nothing
/// is enabled and every request is refused: a guest that checks the result learns
/// the feature is unavailable and takes its fallback, where an `S_OK` followed by
/// silent incompatibility would surface much later.
fn handle_enable_experimental_features(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(E_INVALIDARG)
}

/// `HRESULT D3D12CreateDeviceFactory(UINT SDKVersion, REFIID riid, void
/// **ppvFactory)`
fn handle_create_device_factory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let riid = arg(&mut *ctx.engine, 1)?;
    let out = arg(&mut *ctx.engine, 2)?;
    if !iid_ok(ctx, riid, DEVICE_FACTORY_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let object = alloc_object(
        ctx,
        IFACE_DEVICE_FACTORY,
        DEVICE_FACTORY_SLOTS,
        ObjectPayload::DeviceFactory,
    )?;
    hand_out(ctx, object, out)
}

/// `HRESULT D3D12GetInterface(REFCLSID rclsid, REFIID riid, void **ppvDebug)`
///
/// The two class ids WIE answers are `CLSID_D3D12Debug` (the same object
/// `D3D12GetDebugInterface` returns) and `CLSID_D3D12DeviceFactory`. Everything
/// else — including `CLSID_D3D12Tools` and the SDK-configuration object — is
/// `E_NOINTERFACE`, so a guest that feature-detects falls back instead of
/// calling into an object that does not exist.
fn handle_get_interface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `CLSID_D3D12Debug` = `{F23565D1-3AF9-4CC0-9E7B-2BDA1F2C0E29}`.
    const CLSID_D3D12_DEBUG: [u8; 16] = [
        0xD1, 0x65, 0x35, 0xF2, 0xF9, 0x3A, 0xC0, 0x4C, 0x9E, 0x7B, 0x2B, 0xDA, 0x1F, 0x2C, 0x0E,
        0x29,
    ];
    /// `CLSID_D3D12DeviceFactory` = `{114863BF-BD12-483C-9A6E-A1B1A6C4E0F4}`.
    const CLSID_D3D12_DEVICE_FACTORY: [u8; 16] = [
        0xBF, 0x63, 0x48, 0x11, 0x12, 0xBD, 0x3C, 0x48, 0x9A, 0x6E, 0xA1, 0xB1, 0xA6, 0xC4, 0xE0,
        0xF4,
    ];
    let clsid_ptr = arg(&mut *ctx.engine, 0)?;
    let riid = arg(&mut *ctx.engine, 1)?;
    let out = arg(&mut *ctx.engine, 2)?;
    if clsid_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut clsid = [0_u8; 16];
    read_bytes(&mut *ctx.engine, clsid_ptr, &mut clsid)?;
    if clsid == CLSID_D3D12_DEBUG {
        if !iid_ok(ctx, riid, DEBUG_IIDS)? {
            return ctx.finish(E_NOINTERFACE);
        }
        let object = alloc_object(ctx, IFACE_DEBUG, DEBUG_SLOTS, ObjectPayload::Debug)?;
        return hand_out(ctx, object, out);
    }
    if clsid == CLSID_D3D12_DEVICE_FACTORY {
        if !iid_ok(ctx, riid, DEVICE_FACTORY_IIDS)? {
            return ctx.finish(E_NOINTERFACE);
        }
        let object = alloc_object(
            ctx,
            IFACE_DEVICE_FACTORY,
            DEVICE_FACTORY_SLOTS,
            ObjectPayload::DeviceFactory,
        )?;
        return hand_out(ctx, object, out);
    }
    ctx.finish(E_NOINTERFACE)
}

/// `HRESULT D3D12CreateVersionedRootSignatureDeserializerFromSubobjectInLibrary(
/// LPCVOID pLibraryBlob, SIZE_T BlobSize, LPCWSTR SubobjectName, REFIID, void **)`
///
/// A library subobject is an `RTS0` blob nested inside a `DXBC`-style library
/// container. WIE's deserializer reads a bare `RTS0` blob, so a named subobject
/// cannot be extracted and the call is refused rather than handed a wrong parse.
fn handle_create_versioned_deserializer_from_library(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT D3D12CoreCreateLayeredDevice(const void *pDevice, SIZE_T
/// DeviceSize, REFIID riid, void **ppLayeredDevice)`
///
/// `d3d12core.dll` exists on Windows only so `d3d12.dll` can split its
/// implementation across two modules; WIE has one module, so there is no layered
/// device to hand back.
fn handle_core_create_layered_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

/// `SIZE_T D3D12CoreGetLayeredDeviceSize(const void *pDevice, SIZE_T
/// DeviceSize)`
///
/// Zero for the same reason [`handle_core_create_layered_device`] is
/// `E_NOTIMPL`: there is no layered device, so it has no size.
fn handle_core_get_layered_device_size(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `HRESULT D3D12CoreRegisterLayers()`
///
/// Reports success: the layers a guest is registering are already what WIE
/// *does* (there is exactly one implementation), so failing here would break a
/// guest's startup for a call it cannot act on.
fn handle_core_register_layers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}
