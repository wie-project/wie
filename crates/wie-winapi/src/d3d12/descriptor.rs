//! `ID3D12DescriptorHeap` and the descriptor writes a device performs into one.
//!
//! # Handles
//!
//! D3D12 addresses descriptors by a bare `SIZE_T`: a CPU handle points at a
//! descriptor the CPU fills, a GPU handle at one a shader reads. Neither is memory
//! in WIE — nothing on the host dereferences them — so both are deterministic
//! tokens:
//!
//! ```text
//! CPU: CPU_HANDLE_BASE + ordinal × HEAP_STRIDE + index × increment
//! GPU: GPU_HANDLE_BASE + ordinal × HEAP_STRIDE + index × increment
//! ```
//!
//! Each heap owns its own [`HEAP_STRIDE`] slice, taken from the heap's ordinal at
//! creation (bounded by [`MAX_DESCRIPTOR_HEAPS`]). That makes the handle↔index
//! mapping exact in both directions, which is what `CopyDescriptors` and a root
//! descriptor table need: the guest hands back a handle and WIE has to know which
//! descriptor it means.
//!
//! The increment is per heap *type* and reported by
//! `ID3D12Device::GetDescriptorHandleIncrementSize`. WIE's values are its own — a
//! guest always asks for the increment before it strides a handle — and they are
//! wider than Metal's descriptor sizes on purpose, so a guest that mixes heap
//! types by mistake lands on a slice boundary instead of on top of a neighbour.
//!
//! # What a descriptor holds
//!
//! One [`DescriptorEntry`] per slot: the parsed view the guest asked for. That is
//! what a root descriptor table resolves to when a command list binds one, so the
//! parse happens once, here, rather than at draw time.

use anyhow::{Context as _, Result};

use crate::d3d12::{
    D3D12State, DESCRIPTOR_HEAP_IIDS, DESCRIPTOR_HEAP_SLOTS, E_INVALIDARG, E_NOINTERFACE,
    E_NOTIMPL, E_POINTER, IFACE_DESCRIPTOR_HEAP, ObjectPayload, S_OK, alloc_object, hand_out,
    iid_ok,
};
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// ── Constants ──────────────────────────────────────────────────────────────

/// `D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV`.
pub(crate) const HEAP_TYPE_CBV_SRV_UAV: u32 = 0;
/// `D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER`.
pub(crate) const HEAP_TYPE_SAMPLER: u32 = 1;
/// `D3D12_DESCRIPTOR_HEAP_TYPE_RTV`.
pub(crate) const HEAP_TYPE_RTV: u32 = 2;
/// `D3D12_DESCRIPTOR_HEAP_TYPE_DSV`.
pub(crate) const HEAP_TYPE_DSV: u32 = 3;

/// Most descriptor heaps one session may create.
///
/// The bound exists because the ordinal picks the heap's slice of the handle
/// windows: past this, two live heaps would share handles.
pub(crate) const MAX_DESCRIPTOR_HEAPS: usize = 4096;
/// Bytes between two heaps' slices of the handle windows.
pub(crate) const HEAP_STRIDE: u64 = 1 << 24;
/// Base of the synthetic CPU descriptor handle window.
pub(crate) const CPU_HANDLE_BASE: u64 = 0x0000_6D00_0000_0000;
/// Base of the synthetic GPU descriptor handle window.
pub(crate) const GPU_HANDLE_BASE: u64 = 0x0000_6C00_0000_0000;
/// Most descriptors one heap may hold.
pub(crate) const MAX_DESCRIPTORS: u32 = 65_536;

/// Guest bytes of `D3D12_DESCRIPTOR_HEAP_DESC`.
pub(crate) const DESCRIPTOR_HEAP_DESC_BYTES: usize = 16;
/// Offset of `D3D12_DESCRIPTOR_HEAP_DESC::Type`.
const DESC_TYPE: u64 = 0;
/// Offset of `D3D12_DESCRIPTOR_HEAP_DESC::NumDescriptors`.
const DESC_NUM_DESCRIPTORS: u64 = 4;
/// Offset of `D3D12_DESCRIPTOR_HEAP_DESC::Flags`.
const DESC_FLAGS: u64 = 8;

/// `D3D12_SRV_DIMENSION_BUFFER`.
const SRV_DIMENSION_BUFFER: u32 = 1;
/// `D3D12_SRV_DIMENSION_STRUCTURED_BUFFER`.
const SRV_DIMENSION_STRUCTURED_BUFFER: u32 = 11;
/// `D3D12_UAV_DIMENSION_BUFFER`.
const UAV_DIMENSION_BUFFER: u32 = 1;

/// `CopyDescriptors`' "to the next range's start" size.
const APPEND_RANGE: u32 = u32::MAX;

// ── Descriptor entries ─────────────────────────────────────────────────────

/// One descriptor slot: the parsed form of the view the guest created.
///
/// The resource is named by VA rather than held: the guest owns its lifetime and
/// releases it through `IUnknown`, so a descriptor that kept a reference would
/// outlive the object the guest thinks it destroyed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DescriptorEntry {
    /// Nothing was written here.
    Empty,
    /// A `D3D12_CONSTANT_BUFFER_VIEW_DESC`.
    Cbv {
        /// `BufferLocation` — a GPU virtual address.
        gpu_va: u64,
        /// `SizeInBytes`.
        size: u32,
    },
    /// A `D3D12_SHADER_RESOURCE_VIEW_DESC`.
    Srv {
        /// The resource the view was created against.
        resource: u64,
        /// `DXGI_FORMAT`.
        format: u32,
        /// `D3D12_SRV_DIMENSION`.
        dimension: u32,
        /// `StructureByteStride` for a structured-buffer view, else 0.
        stride: u32,
    },
    /// A `D3D12_UNORDERED_ACCESS_VIEW_DESC`.
    Uav {
        /// The resource the view was created against.
        resource: u64,
        /// `DXGI_FORMAT`.
        format: u32,
        /// `D3D12_UAV_DIMENSION`.
        dimension: u32,
        /// `StructureByteStride` for a structured-buffer view, else 0.
        stride: u32,
    },
    /// A `D3D12_RENDER_TARGET_VIEW_DESC`.
    Rtv {
        /// The resource the view was created against.
        resource: u64,
        /// `DXGI_FORMAT`.
        format: u32,
    },
    /// A `D3D12_DEPTH_STENCIL_VIEW_DESC`.
    Dsv {
        /// The resource the view was created against.
        resource: u64,
        /// `DXGI_FORMAT`.
        format: u32,
    },
    /// A `D3D12_SAMPLER_DESC`.
    Sampler(SamplerEntry),
}

/// The subset of `D3D12_SAMPLER_DESC` WIE keeps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SamplerEntry {
    /// `D3D12_FILTER`.
    pub filter: u32,
    /// `D3D12_TEXTURE_ADDRESS_MODE` for U.
    pub address_u: u32,
    /// `D3D12_TEXTURE_ADDRESS_MODE` for V.
    pub address_v: u32,
    /// `D3D12_TEXTURE_ADDRESS_MODE` for W.
    pub address_w: u32,
    /// `MaxAnisotropy`.
    pub max_anisotropy: u32,
    /// `D3D12_COMPARISON_FUNC`.
    pub comparison: u32,
    /// `BorderColor[4]`, as bits.
    pub border_color: [u32; 4],
    /// `MinLOD`, as bits.
    pub min_lod: u32,
    /// `MaxLOD`, as bits.
    pub max_lod: u32,
}

// ── The heap record ────────────────────────────────────────────────────────

/// One live `ID3D12DescriptorHeap`.
pub(crate) struct DescriptorHeapRecord {
    /// The guest's `D3D12_DESCRIPTOR_HEAP_DESC` bytes, echoed by `GetDesc`.
    desc: [u8; DESCRIPTOR_HEAP_DESC_BYTES],
    /// `D3D12_DESCRIPTOR_HEAP_TYPE`.
    heap_type: u32,
    /// `D3D12_DESCRIPTOR_HEAP_FLAGS`.
    flags: u32,
    /// The heap's slice of the handle windows.
    ordinal: u32,
    /// One slot per descriptor.
    entries: Vec<DescriptorEntry>,
}

impl std::fmt::Debug for DescriptorHeapRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DescriptorHeapRecord")
            .field("heap_type", &self.heap_type)
            .field("flags", &self.flags)
            .field("ordinal", &self.ordinal)
            .field("descriptors", &self.entries.len())
            .finish()
    }
}

impl DescriptorHeapRecord {
    /// The guest's `D3D12_DESCRIPTOR_HEAP_DESC` bytes.
    pub(crate) const fn desc_bytes(&self) -> &[u8; DESCRIPTOR_HEAP_DESC_BYTES] {
        &self.desc
    }

    /// `D3D12_DESCRIPTOR_HEAP_TYPE`.
    pub(crate) const fn heap_type(&self) -> u32 {
        self.heap_type
    }

    /// The CPU handle of descriptor 0.
    pub(crate) const fn cpu_base(&self) -> u64 {
        cpu_base_for(self.ordinal)
    }

    /// The GPU handle of descriptor 0.
    pub(crate) const fn gpu_base(&self) -> u64 {
        gpu_base_for(self.ordinal)
    }

    /// The entry at `index`, if the heap has that slot.
    pub(crate) fn entry(&self, index: u32) -> Option<DescriptorEntry> {
        self.entries.get(usize::try_from(index).ok()?).copied()
    }

    /// Write `entry` at `index`; reports whether the slot exists.
    fn set(&mut self, index: u32, entry: DescriptorEntry) -> bool {
        let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|i| self.entries.get_mut(i))
        else {
            return false;
        };
        *slot = entry;
        true
    }
}

/// The CPU handle base of heap `ordinal`.
pub(crate) const fn cpu_base_for(ordinal: u32) -> u64 {
    CPU_HANDLE_BASE.saturating_add((ordinal as u64).saturating_mul(HEAP_STRIDE))
}

/// The GPU handle base of heap `ordinal`.
pub(crate) const fn gpu_base_for(ordinal: u32) -> u64 {
    GPU_HANDLE_BASE.saturating_add((ordinal as u64).saturating_mul(HEAP_STRIDE))
}

/// Bytes between two descriptors of `heap_type`.
///
/// WIE's own numbers, wider than Metal's descriptor sizes on purpose: a guest that
/// strides a handle by the wrong type's increment lands on a slice boundary rather
/// than on top of its neighbour.
pub(crate) const fn increment_size(heap_type: u32) -> u32 {
    match heap_type {
        HEAP_TYPE_CBV_SRV_UAV => 64,
        HEAP_TYPE_SAMPLER => 32,
        HEAP_TYPE_RTV | HEAP_TYPE_DSV => 32,
        _ => 0,
    }
}

// ── Creation ───────────────────────────────────────────────────────────────

/// `ID3D12Device::CreateDescriptorHeap(pDesc, riid, ppvHeap)`.
pub(crate) fn create_heap(
    ctx: &mut HandlerContext<'_>,
    descriptor_address: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let mut desc = [0_u8; DESCRIPTOR_HEAP_DESC_BYTES];
    read_bytes(&mut *ctx.engine, descriptor_address, &mut desc)?;
    let heap_type = read_u32(&mut *ctx.engine, descriptor_address + DESC_TYPE)?;
    let num_descriptors = read_u32(&mut *ctx.engine, descriptor_address + DESC_NUM_DESCRIPTORS)?;
    let flags = read_u32(&mut *ctx.engine, descriptor_address + DESC_FLAGS)?;
    if num_descriptors == 0 || num_descriptors > MAX_DESCRIPTORS {
        return ctx.finish(E_INVALIDARG);
    }
    if increment_size(heap_type) == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if !iid_ok(ctx, riid, DESCRIPTOR_HEAP_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let Some(ordinal) = ctx.state.d3d12().take_heap_ordinal() else {
        return ctx.finish(E_INVALIDARG);
    };
    let count = usize::try_from(num_descriptors).context("descriptor count")?;
    tracing::trace!(
        target: "wied3d12",
        heap_type,
        num_descriptors,
        flags,
        "descriptor heap created"
    );
    let record = DescriptorHeapRecord {
        desc,
        heap_type,
        flags,
        ordinal,
        entries: vec![DescriptorEntry::Empty; count],
    };
    let object = alloc_object(
        ctx,
        IFACE_DESCRIPTOR_HEAP,
        DESCRIPTOR_HEAP_SLOTS,
        ObjectPayload::DescriptorHeap(Box::new(record)),
    )?;
    hand_out(ctx, object, out)
}

// ── Handle decoding ────────────────────────────────────────────────────────

/// A decoded descriptor handle: which heap, which slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HandleLocation {
    /// The heap object the handle belongs to.
    pub heap: u64,
    /// The descriptor index inside it.
    pub index: u32,
}

/// Decode a CPU descriptor handle.
pub(crate) fn locate_cpu(state: &D3D12State, handle: u64) -> Option<HandleLocation> {
    locate(state, handle, CPU_HANDLE_BASE)
}

/// Decode `handle` against the window that starts at `base`.
fn locate(state: &D3D12State, handle: u64, base: u64) -> Option<HandleLocation> {
    let offset = handle.checked_sub(base)?;
    let ordinal = u32::try_from(offset / HEAP_STRIDE).ok()?;
    let within = offset % HEAP_STRIDE;
    let heap = state.descriptor_heap_at_ordinal(ordinal)?;
    let increment = u64::from(state.descriptor_heap_increment(heap)?);
    if increment == 0 || !within.is_multiple_of(increment) {
        return None;
    }
    let index = u32::try_from(within / increment).ok()?;
    Some(HandleLocation { heap, index })
}

/// The descriptor heap record behind `heap`.
pub(crate) fn descriptor_heap(state: &D3D12State, heap: u64) -> Option<&DescriptorHeapRecord> {
    match state.payload(heap) {
        Some(ObjectPayload::DescriptorHeap(record)) => Some(record),
        _ => None,
    }
}

/// The entry at `index` of the heap at `heap`.
pub(crate) fn entry_at(state: &D3D12State, heap: u64, index: u32) -> Option<DescriptorEntry> {
    descriptor_heap(state, heap)?.entry(index)
}

// ── ID3D12DescriptorHeap ───────────────────────────────────────────────────

/// `ID3D12DescriptorHeap` vtable.
pub(crate) fn dispatch_heap(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: GetDesc(this, D3D12_DESCRIPTOR_HEAP_DESC *pDesc)
        8 => {
            let out = arg(&mut *ctx.engine, 1)?;
            let desc = match descriptor_heap(ctx.state.d3d12(), this) {
                Some(record) => *record.desc_bytes(),
                None => return ctx.finish(E_INVALIDARG),
            };
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_bytes(&mut *ctx.engine, out, &desc)?;
            ctx.finish(S_OK)
        }
        // 9: GetCPUDescriptorHandleForHeapStart — a handle, not an HRESULT
        9 => {
            let handle =
                descriptor_heap(ctx.state.d3d12(), this).map_or(0, DescriptorHeapRecord::cpu_base);
            ctx.finish(handle)
        }
        // 10: GetGPUDescriptorHandleForHeapStart
        10 => {
            let handle =
                descriptor_heap(ctx.state.d3d12(), this).map_or(0, DescriptorHeapRecord::gpu_base);
            ctx.finish(handle)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── View creation ──────────────────────────────────────────────────────────

/// Which `Create*View` a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewKind {
    /// `CreateConstantBufferView(this, DestDescriptor, pDesc)`.
    Cbv,
    /// `CreateShaderResourceView(this, DestDescriptor, pDesc, pResource)`.
    Srv,
    /// `CreateUnorderedAccessView(this, DestDescriptor, pDesc, pResource,
    /// pCounterResource)`.
    Uav,
    /// `CreateRenderTargetView(this, DestDescriptor, pDesc, pResource)`.
    Rtv,
    /// `CreateDepthStencilView(this, DestDescriptor, pDesc, pResource)`.
    Dsv,
    /// `CreateSampler(this, DestDescriptor, pDesc)`.
    Sampler,
}

/// Write one descriptor into the heap the destination handle names.
pub(crate) fn create_view(
    ctx: &mut HandlerContext<'_>,
    kind: ViewKind,
) -> Result<WinApiHandlerResult> {
    let dest = arg(&mut *ctx.engine, 1)?;
    let Some(location) = locate_cpu(ctx.state.d3d12(), dest) else {
        return ctx.finish(E_INVALIDARG);
    };
    let entry = match kind {
        ViewKind::Cbv => {
            let desc = arg(&mut *ctx.engine, 2)?;
            if desc == 0 {
                DescriptorEntry::Empty
            } else {
                DescriptorEntry::Cbv {
                    gpu_va: read_u64(&mut *ctx.engine, desc)?,
                    size: read_u32(&mut *ctx.engine, desc + 8)?,
                }
            }
        }
        ViewKind::Sampler => {
            let desc = arg(&mut *ctx.engine, 2)?;
            if desc == 0 {
                DescriptorEntry::Empty
            } else {
                DescriptorEntry::Sampler(read_sampler(ctx, desc)?)
            }
        }
        ViewKind::Srv | ViewKind::Uav | ViewKind::Rtv | ViewKind::Dsv => {
            let desc = arg(&mut *ctx.engine, 2)?;
            let resource = arg(&mut *ctx.engine, 3)?;
            read_resource_view(ctx, kind, desc, resource)?
        }
    };
    let written = match ctx.state.d3d12().payload_mut(location.heap) {
        Some(ObjectPayload::DescriptorHeap(record)) => record.set(location.index, entry),
        _ => false,
    };
    if !written {
        return ctx.finish(E_INVALIDARG);
    }
    ctx.finish(S_OK)
}

/// Parse a `D3D12_SAMPLER_DESC`: `Filter`, `AddressU/V/W`, `MipLODBias`,
/// `MaxAnisotropy`, `ComparisonFunc`, `BorderColor[4]`, `MinLOD`, `MaxLOD`.
fn read_sampler(ctx: &mut HandlerContext<'_>, address: u64) -> Result<SamplerEntry> {
    let mut border_color = [0_u32; 4];
    for (index, word) in border_color.iter_mut().enumerate() {
        let offset = u64::try_from(index).unwrap_or(0) * 4;
        *word = read_u32(&mut *ctx.engine, address + 28 + offset)?;
    }
    Ok(SamplerEntry {
        filter: read_u32(&mut *ctx.engine, address)?,
        address_u: read_u32(&mut *ctx.engine, address + 4)?,
        address_v: read_u32(&mut *ctx.engine, address + 8)?,
        address_w: read_u32(&mut *ctx.engine, address + 12)?,
        max_anisotropy: read_u32(&mut *ctx.engine, address + 20)?,
        comparison: read_u32(&mut *ctx.engine, address + 24)?,
        border_color,
        min_lod: read_u32(&mut *ctx.engine, address + 44)?,
        max_lod: read_u32(&mut *ctx.engine, address + 48)?,
    })
}

/// Parse an SRV/UAV/RTV/DSV view description.
///
/// A null description means "the whole resource in its own format", which is what
/// D3D12 documents; WIE records the resource and a zero format rather than
/// guessing the resource's own.
fn read_resource_view(
    ctx: &mut HandlerContext<'_>,
    kind: ViewKind,
    desc: u64,
    resource: u64,
) -> Result<DescriptorEntry> {
    let (format, dimension, stride) = if desc == 0 {
        (0, 0, 0)
    } else {
        let format = read_u32(&mut *ctx.engine, desc)?;
        let dimension = read_u32(&mut *ctx.engine, desc + 4)?;
        // A buffer view keeps `StructureByteStride` at union offset 20
        // (`FirstElement` is a `u64` at 8, `NumElements` at 16).
        let stride = match (kind, dimension) {
            (ViewKind::Srv, SRV_DIMENSION_BUFFER | SRV_DIMENSION_STRUCTURED_BUFFER)
            | (ViewKind::Uav, UAV_DIMENSION_BUFFER) => read_u32(&mut *ctx.engine, desc + 20)?,
            _ => 0,
        };
        (format, dimension, stride)
    };
    Ok(match kind {
        ViewKind::Srv => DescriptorEntry::Srv {
            resource,
            format,
            dimension,
            stride,
        },
        ViewKind::Uav => DescriptorEntry::Uav {
            resource,
            format,
            dimension,
            stride,
        },
        ViewKind::Rtv => DescriptorEntry::Rtv { resource, format },
        ViewKind::Dsv => DescriptorEntry::Dsv { resource, format },
        ViewKind::Cbv | ViewKind::Sampler => DescriptorEntry::Empty,
    })
}

// ── Descriptor copying ─────────────────────────────────────────────────────

/// `ID3D12Device::CopyDescriptors`.
///
/// The parallel arrays are `(NumDestDescriptorRanges, pDestDescriptorRangeStarts,
/// pDestDescriptorRangeSizes)` plus the source equivalent; every range start is a
/// CPU handle, and a size of [`APPEND_RANGE`] means "to the next range's start".
pub(crate) fn copy_descriptors(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let num_dest = arg(&mut *ctx.engine, 1)?;
    let dest_starts = arg(&mut *ctx.engine, 2)?;
    let dest_sizes = arg(&mut *ctx.engine, 3)?;
    let num_src = arg(&mut *ctx.engine, 4)?;
    let src_starts = arg(&mut *ctx.engine, 5)?;
    let src_sizes = arg(&mut *ctx.engine, 6)?;
    let dest_ranges = read_ranges(ctx, num_dest, dest_starts, dest_sizes)?;
    let src_ranges = read_ranges(ctx, num_src, src_starts, src_sizes)?;
    let dest_handles = expand(ctx.state.d3d12(), &dest_ranges);
    let src_handles = expand(ctx.state.d3d12(), &src_ranges);
    for (dest, src) in dest_handles.into_iter().zip(src_handles) {
        copy_one(ctx, src, dest);
    }
    ctx.finish(S_OK)
}

/// `ID3D12Device::CopyDescriptorsSimple`.
pub(crate) fn copy_descriptors_simple(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let num = arg(&mut *ctx.engine, 1)?;
    let dest = arg(&mut *ctx.engine, 2)?;
    let src = arg(&mut *ctx.engine, 3)?;
    let (Some(from), Some(to)) = (
        locate_cpu(ctx.state.d3d12(), src),
        locate_cpu(ctx.state.d3d12(), dest),
    ) else {
        return ctx.finish(E_INVALIDARG);
    };
    let (Some(increment_from), Some(increment_to)) = (
        ctx.state.d3d12().descriptor_heap_increment(from.heap),
        ctx.state.d3d12().descriptor_heap_increment(to.heap),
    ) else {
        return ctx.finish(E_INVALIDARG);
    };
    let count = u32::try_from(num).unwrap_or(u32::MAX);
    for step in 0..count {
        let src_handle =
            src.saturating_add(u64::from(step).saturating_mul(u64::from(increment_from)));
        let dest_handle =
            dest.saturating_add(u64::from(step).saturating_mul(u64::from(increment_to)));
        copy_one(ctx, src_handle, dest_handle);
    }
    ctx.finish(S_OK)
}

/// Copy one descriptor between two CPU handles, ignoring an unreadable pair.
fn copy_one(ctx: &mut HandlerContext<'_>, src: u64, dest: u64) {
    let (Some(from), Some(to)) = (
        locate_cpu(ctx.state.d3d12(), src),
        locate_cpu(ctx.state.d3d12(), dest),
    ) else {
        return;
    };
    let Some(entry) = entry_at(ctx.state.d3d12(), from.heap, from.index) else {
        return;
    };
    if let Some(ObjectPayload::DescriptorHeap(record)) = ctx.state.d3d12().payload_mut(to.heap) {
        record.set(to.index, entry);
    }
}

/// One `(start handle, size)` pair read from a guest parallel array.
struct CopyRange {
    /// The range's first CPU handle.
    start: u64,
    /// Its length, or [`APPEND_RANGE`].
    size: u32,
}

/// Read `count` `(start, size)` pairs out of two guest arrays.
fn read_ranges(
    ctx: &mut HandlerContext<'_>,
    count: u64,
    starts: u64,
    sizes: u64,
) -> Result<Vec<CopyRange>> {
    let count = usize::try_from(count).context("descriptor range count")?;
    if count == 0 {
        return Ok(Vec::new());
    }
    if starts == 0 {
        anyhow::bail!("null descriptor range start array");
    }
    let mut ranges = Vec::with_capacity(count);
    for index in 0..count {
        let at = u64::try_from(index).context("range index")?;
        let start = read_u64(&mut *ctx.engine, starts + at * 8)?;
        let size = if sizes == 0 {
            APPEND_RANGE
        } else {
            read_u32(&mut *ctx.engine, sizes + at * 4)?
        };
        ranges.push(CopyRange { start, size });
    }
    Ok(ranges)
}

/// Flatten `ranges` into one handle per descriptor they name.
///
/// An [`APPEND_RANGE`] size runs to the next range's *start*, which the guest
/// already encoded as a handle distance; dividing by the heap's increment turns
/// that back into a descriptor count. The last range cannot be `APPEND_RANGE` and
/// counts as one descriptor, as D3D12 documents.
fn expand(state: &D3D12State, ranges: &[CopyRange]) -> Vec<u64> {
    let mut handles = Vec::new();
    for (index, range) in ranges.iter().enumerate() {
        let increment = match locate_cpu(state, range.start) {
            Some(location) => state
                .descriptor_heap_increment(location.heap)
                .map(u64::from)
                .unwrap_or(1),
            None => 1,
        };
        let increment = increment.max(1);
        let count = match range.size {
            APPEND_RANGE => match ranges.get(index.saturating_add(1)) {
                Some(next) => u32::try_from(next.start.saturating_sub(range.start) / increment)
                    .unwrap_or(1)
                    .max(1),
                None => 1,
            },
            size => size,
        };
        for step in 0..count {
            handles.push(
                range
                    .start
                    .saturating_add(u64::from(step).saturating_mul(increment)),
            );
        }
    }
    handles
}

// ── State helpers ──────────────────────────────────────────────────────────

impl D3D12State {
    /// The descriptor heap whose handle slice is `ordinal`.
    pub(crate) fn descriptor_heap_at_ordinal(&self, ordinal: u32) -> Option<u64> {
        self.objects()
            .find(|(_, payload)| match payload {
                ObjectPayload::DescriptorHeap(record) => record.ordinal == ordinal,
                _ => false,
            })
            .map(|(object, _)| object)
    }

    /// Bytes between two descriptors of the heap at `heap`.
    pub(crate) fn descriptor_heap_increment(&self, heap: u64) -> Option<u32> {
        match self.payload(heap) {
            Some(ObjectPayload::DescriptorHeap(record)) => Some(increment_size(record.heap_type())),
            _ => None,
        }
    }
}
