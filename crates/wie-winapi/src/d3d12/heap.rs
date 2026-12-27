//! `ID3D12Heap` and `ID3D12Resource` — D3D12 memory, backed by `safe-metal`.
//!
//! # Committed and placed resources
//!
//! A *committed* resource owns its allocation; a *placed* resource lives inside
//! an `ID3D12Heap` at a guest-chosen offset. WIE backs both with the same Metal
//! object: a `MTLBuffer` for `D3D12_RESOURCE_DIMENSION_BUFFER`, a `MTLTexture`
//! for the texture dimensions. A placed resource whose offset and size fit its
//! heap is sub-allocated from that heap's `MTLHeap`; the fit is checked here,
//! because it is the one part of placement a guest can observe, and Metal picks
//! the sub-allocation offset itself.
//!
//! # The guest mirror
//!
//! `UPLOAD` and `READBACK` heaps are the guest's CPU-visible side of a resource.
//! `Map` returns a guest-heap block and `Unmap` synchronises it with the Metal
//! buffer:
//!
//! | heap property | `Map`               | `Unmap`                   |
//! |---------------|---------------------|---------------------------|
//! | `UPLOAD`      | hand out the mirror | mirror → `MTLBuffer`      |
//! | `READBACK`    | `MTLBuffer` → mirror| nothing (the guest reads) |
//! | `DEFAULT`     | `E_INVALIDARG`      | —                         |
//!
//! A shared-storage `MTLBuffer` on Apple silicon is the memory the GPU reads, so
//! the copy lands in that same buffer — there is no cross-device transfer. The
//! copy exists at all because `safe-metal` allocates its own buffers and offers
//! no `bytesNoCopy` constructor.
//!
//! # GPU virtual addresses
//!
//! `GetGPUVirtualAddress` hands out a synthetic address: [`GPU_VA_BASE`] plus one
//! [`GPU_VA_STRIDE`] slice per buffer resource. Guests only ever pass these values
//! back to WIE (a root CBV, a vertex-buffer view), so the space is a token space;
//! [`resolve_gpu_va`] is the inverse and the slice size is what makes
//! resource-plus-offset unambiguous. A texture reports 0, which is what D3D12
//! documents for anything that is not a buffer.

use anyhow::{Context as _, Result};
use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::heap::{Heap, HeapDescriptor, HeapType};
use safe_metal::texture::{
    PixelFormat, StorageMode as TextureStorage, Texture, TextureDescriptor, TextureType,
    TextureUsage,
};
use wie_cpu::CpuEngine;

use crate::d3d12::{
    D3D12State, E_INVALIDARG, E_NOTIMPL, E_POINTER, IFACE_RESOURCE, ObjectPayload, RESOURCE_SLOTS,
    S_OK, alloc_guest, alloc_object, hand_out,
};
use crate::guest_memory::{
    read_bytes, read_u16, read_u32, read_u64, write_bytes, write_u32, write_u64,
};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// ── Constants ──────────────────────────────────────────────────────────────

/// `D3D12_RESOURCE_DIMENSION_BUFFER`.
pub(crate) const DIMENSION_BUFFER: u32 = 1;
/// `D3D12_RESOURCE_DIMENSION_TEXTURE1D`.
pub(crate) const DIMENSION_TEXTURE1D: u32 = 2;
/// `D3D12_RESOURCE_DIMENSION_TEXTURE2D`.
pub(crate) const DIMENSION_TEXTURE2D: u32 = 3;
/// `D3D12_RESOURCE_DIMENSION_TEXTURE3D`.
pub(crate) const DIMENSION_TEXTURE3D: u32 = 4;

/// `D3D12_HEAP_TYPE_DEFAULT`.
pub(crate) const HEAP_TYPE_DEFAULT: u32 = 0;
/// `D3D12_HEAP_TYPE_UPLOAD`.
pub(crate) const HEAP_TYPE_UPLOAD: u32 = 1;
/// `D3D12_HEAP_TYPE_READBACK`.
pub(crate) const HEAP_TYPE_READBACK: u32 = 2;

/// Guest bytes of `D3D12_RESOURCE_DESC`, echoed verbatim by `GetDesc`.
///
/// The struct's exact padding is the C ABI's business, so WIE keeps the guest's
/// own bytes and never re-derives them: a field offset WIE guessed wrong would
/// corrupt a `GetDesc` a guest compares against what it created.
pub(crate) const RESOURCE_DESC_BYTES: usize = 56;
/// Guest bytes of `D3D12_HEAP_DESC`, echoed verbatim by `ID3D12Heap::GetDesc`.
pub(crate) const HEAP_DESC_BYTES: usize = 48;

/// Offset of `D3D12_RESOURCE_DESC::Dimension`.
const RESOURCE_DIMENSION: u64 = 0;
/// Offset of `D3D12_RESOURCE_DESC::Width` (8-aligned after the dimension).
pub(crate) const RESOURCE_WIDTH_OFFSET: u64 = 16;
/// Offset of `D3D12_RESOURCE_DESC::Width` inside the struct.
const RESOURCE_WIDTH: u64 = RESOURCE_WIDTH_OFFSET;
/// Offset of `D3D12_RESOURCE_DESC::Height`.
pub(crate) const RESOURCE_HEIGHT_OFFSET: u64 = 24;
/// Offset of `D3D12_RESOURCE_DESC::Height` inside the struct.
const RESOURCE_HEIGHT: u64 = RESOURCE_HEIGHT_OFFSET;
/// Offset of `D3D12_RESOURCE_DESC::DepthOrArraySize`.
const RESOURCE_DEPTH_OR_ARRAY: u64 = 28;
/// Offset of `D3D12_RESOURCE_DESC::MipLevels`.
const RESOURCE_MIP_LEVELS: u64 = 30;
/// Offset of `D3D12_RESOURCE_DESC::Format`.
const RESOURCE_FORMAT: u64 = 32;
/// Offset of `D3D12_RESOURCE_DESC::SampleDesc::Count`.
const RESOURCE_SAMPLE_COUNT: u64 = 36;

/// Offset of `D3D12_HEAP_DESC::Properties`, then of its `Type`.
pub(crate) const HEAP_DESC_PROPERTIES: u64 = 8;
/// Offset of `D3D12_HEAP_DESC::Flags`.
const HEAP_DESC_FLAGS: u64 = 40;
/// Offset of `D3D12_HEAP_PROPERTIES::Type`.
const HEAP_PROPERTIES_TYPE: u64 = 0;

/// Base of the synthetic GPU virtual-address space.
pub(crate) const GPU_VA_BASE: u64 = 0x0000_5EED_0000_0000;
/// Bytes of GPU address space each buffer resource owns.
pub(crate) const GPU_VA_STRIDE: u64 = 1 << 32;
/// Most resources one session may create — also the extent of the GPU VA space.
pub(crate) const MAX_RESOURCES: u32 = 65_536;
/// Largest buffer WIE will ask Metal for (1 GiB).
///
/// Below every Apple GPU's `maxBufferLength` and far above any resource a guest
/// renders with, so a corrupt size is refused here rather than by Metal.
pub(crate) const MAX_BUFFER_BYTES: u64 = 1 << 30;
/// Largest texture edge WIE will create, in texels.
pub(crate) const MAX_TEXTURE_EDGE: u32 = 16_384;

// ── Records ────────────────────────────────────────────────────────────────

/// One live `ID3D12Heap`.
pub(crate) struct HeapRecord {
    /// The guest's `D3D12_HEAP_DESC` bytes, echoed by `GetDesc`.
    pub(crate) desc: [u8; HEAP_DESC_BYTES],
    /// `D3D12_HEAP_PROPERTIES::Type` — `DEFAULT`, `UPLOAD` or `READBACK`.
    pub(crate) heap_type: u32,
    /// `D3D12_HEAP_DESC::SizeInBytes`.
    pub(crate) size: u64,
    /// The Metal heap placed resources sub-allocate from, when one exists.
    pub(crate) metal: Option<Heap>,
}

/// One live `ID3D12Resource`.
pub(crate) struct ResourceRecord {
    /// The guest's `D3D12_RESOURCE_DESC` bytes, echoed by `GetDesc`.
    desc: [u8; RESOURCE_DESC_BYTES],
    /// `D3D12_RESOURCE_DIMENSION`.
    dimension: u32,
    /// `Width` — bytes for a buffer, texels for a texture.
    width: u64,
    /// Byte offset inside `heap` for a placed resource.
    offset: u64,
    /// The `ID3D12Heap` a placed resource lives in; 0 for a committed one.
    heap: u64,
    /// `D3D12_HEAP_PROPERTIES::Type` of the heap the resource was created on.
    heap_type: u32,
    /// The resource's slice of [`GPU_VA_BASE`]; 0 for a texture.
    gpu_va: u64,
    /// The guest mirror `Map` handed out; 0 when never mapped.
    mapped_va: u64,
    /// Whether a `Map` is outstanding.
    mapped: bool,
    /// The Metal buffer, for a buffer resource.
    buffer: Option<Buffer>,
    /// The Metal texture, for a texture resource.
    texture: Option<Texture>,
    /// The CPU-side shadow of a CPU-visible buffer's bytes, allocated on first
    /// use.
    ///
    /// It is what `Map` hands out on a host with no Metal buffer, and where an
    /// operation that writes a buffer without a guest mapping — a query resolve,
    /// for one — leaves its bytes. All three (Metal, shadow, guest mirror) hold
    /// the same values after a synchronisation, so any of them can be read.
    shadow: Option<Vec<u8>>,
}

impl ResourceRecord {
    /// The guest-heap mirror address, or 0 when the resource was never mapped.
    pub(crate) const fn mapped_va(&self) -> u64 {
        self.mapped_va
    }

    /// The GPU virtual address `GetGPUVirtualAddress` reports.
    pub(crate) const fn gpu_va(&self) -> u64 {
        self.gpu_va
    }

    /// The guest's `D3D12_RESOURCE_DESC` bytes.
    pub(crate) const fn desc_bytes(&self) -> &[u8; RESOURCE_DESC_BYTES] {
        &self.desc
    }

    /// The Metal buffer, when this is a buffer resource that got one.
    pub(crate) const fn buffer(&self) -> Option<&Buffer> {
        self.buffer.as_ref()
    }

    /// The Metal texture, when this is a texture resource that got one.
    pub(crate) const fn texture(&self) -> Option<&Texture> {
        self.texture.as_ref()
    }

    /// `D3D12_HEAP_PROPERTIES::Type` of the heap this resource was created on.
    pub(crate) const fn heap_type(&self) -> u32 {
        self.heap_type
    }

    /// `D3D12_RESOURCE_DIMENSION`.
    pub(crate) const fn dimension(&self) -> u32 {
        self.dimension
    }

    /// `Width` — bytes for a buffer, texels for a texture.
    pub(crate) const fn width(&self) -> u64 {
        self.width
    }

    /// The CPU shadow, allocated at the resource's own length on first use.
    ///
    /// `None` for a texture (its texels live in the Metal texture) and for a
    /// `DEFAULT` buffer (which is not CPU-visible at all), so the caller never
    /// has to ask twice whether a shadow exists.
    pub(crate) fn shadow_mut(&mut self) -> Option<&mut Vec<u8>> {
        if self.dimension != DIMENSION_BUFFER || self.heap_type == HEAP_TYPE_DEFAULT {
            return None;
        }
        if self.shadow.is_none() {
            let len = usize::try_from(self.width).ok()?;
            self.shadow = Some(vec![0_u8; len]);
        }
        self.shadow.as_mut()
    }

    /// The CPU shadow's current bytes, when one has been allocated.
    pub(crate) fn shadow(&self) -> Option<&[u8]> {
        self.shadow.as_deref()
    }

    /// The bytes a GPU-VA range check covers: a buffer's whole length, or 1 for
    /// a texture (which has no GPU virtual address at all).
    const fn span(&self) -> u64 {
        if self.dimension == DIMENSION_BUFFER {
            self.width
        } else {
            1
        }
    }
}

impl std::fmt::Debug for ResourceRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceRecord")
            .field("dimension", &self.dimension)
            .field("width", &self.width)
            .field("heap_type", &self.heap_type)
            .field("gpu_va", &self.gpu_va)
            .field("mapped", &self.mapped)
            .field("offset", &self.offset)
            .finish()
    }
}

impl std::fmt::Debug for HeapRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeapRecord")
            .field("heap_type", &self.heap_type)
            .field("size", &self.size)
            .field("metal", &self.metal.is_some())
            .finish()
    }
}

// ── GPU address space ──────────────────────────────────────────────────────

/// The slice of the GPU address space buffer number `ordinal` owns.
pub(crate) const fn gpu_va_for(ordinal: u32) -> u64 {
    GPU_VA_BASE.saturating_add((ordinal as u64).saturating_mul(GPU_VA_STRIDE))
}

/// The resource a guest GPU virtual address names, and the byte offset into it.
///
/// A linear scan over the object table: a session holds tens of resources, and an
/// interval map would need the same bookkeeping on every creation to save a
/// comparison count nothing measures.
pub(crate) fn resolve_gpu_va(state: &D3D12State, address: u64) -> Option<(u64, u64)> {
    if address < GPU_VA_BASE {
        return None;
    }
    let ordinal = (address - GPU_VA_BASE) / GPU_VA_STRIDE;
    let offset = (address - GPU_VA_BASE) % GPU_VA_STRIDE;
    if ordinal >= u64::from(MAX_RESOURCES) {
        return None;
    }
    let base = gpu_va_for(u32::try_from(ordinal).ok()?);
    let object = state.resource_at_gpu_va(base)?;
    let record = match state.payload(object) {
        Some(ObjectPayload::Resource(record)) => record,
        _ => return None,
    };
    if offset >= record.span() {
        return None;
    }
    Some((object, offset))
}

// ── Record construction ────────────────────────────────────────────────────

/// The `D3D12_HEAP_PROPERTIES::Type` at `address`, or `DEFAULT` for null.
pub(crate) fn read_heap_properties_type(engine: &mut dyn CpuEngine, address: u64) -> Result<u32> {
    if address == 0 {
        return Ok(HEAP_TYPE_DEFAULT);
    }
    read_u32(engine, address + HEAP_PROPERTIES_TYPE)
}

/// The `D3D12_HEAP_DESC` bytes at `address`.
pub(crate) fn read_heap_desc(
    engine: &mut dyn CpuEngine,
    address: u64,
) -> Result<[u8; HEAP_DESC_BYTES]> {
    if address == 0 {
        anyhow::bail!("null D3D12_HEAP_DESC");
    }
    let mut desc = [0_u8; HEAP_DESC_BYTES];
    read_bytes(engine, address, &mut desc)?;
    Ok(desc)
}

/// A heap record for `CreateHeap`, with a Metal heap when the GPU is available.
pub(crate) fn new_heap_record(
    desc: [u8; HEAP_DESC_BYTES],
    heap_type: u32,
    size: u64,
) -> HeapRecord {
    let metal = metal_heap(size, heap_type);
    HeapRecord {
        desc,
        heap_type,
        size,
        metal,
    }
}

/// The `D3D12_HEAP_FLAGS` a heap was created with.
pub(crate) fn heap_desc_flags(desc: &[u8; HEAP_DESC_BYTES]) -> u32 {
    let start = usize::try_from(HEAP_DESC_FLAGS).unwrap_or(0);
    let slice = desc.get(start..start.saturating_add(4));
    match slice {
        Some(bytes) => match <[u8; 4]>::try_from(bytes) {
            Ok(word) => u32::from_le_bytes(word),
            Err(_) => 0,
        },
        None => 0,
    }
}

/// Create a placement-capable Metal heap for `size` bytes.
///
/// `None` when there is no GPU, when the size is outside what WIE will ask for,
/// or when Metal refused: a heap is an optimisation here, since a placed resource
/// falls back to its own allocation and the picture is the same.
fn metal_heap(size: u64, heap_type: u32) -> Option<Heap> {
    if size == 0 || size > MAX_BUFFER_BYTES {
        return None;
    }
    let gpu = crate::gpu::shared_gpu()?;
    // `HeapDescriptor::storage` is the *buffer* storage mode: a heap's mode is
    // declared once for every resource it sub-allocates.
    let storage = if heap_type == HEAP_TYPE_DEFAULT {
        BufferStorage::Private
    } else {
        BufferStorage::Shared
    };
    let descriptor = HeapDescriptor {
        size,
        storage,
        heap_type: HeapType::Automatic,
        label: Some("WIE D3D12 heap".to_owned()),
    };
    match Heap::new(gpu.device(), &descriptor) {
        Ok(heap) => Some(heap),
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "Metal heap creation failed");
            None
        }
    }
}

/// Build a resource record from the guest `D3D12_RESOURCE_DESC` at
/// `descriptor_address`.
///
/// `heap_properties_type` is the heap's `D3D12_HEAP_PROPERTIES::Type`; `heap` is
/// the `ID3D12Heap` object a placed resource lives in (0 for a committed one) and
/// `offset` its byte offset there.
///
/// # Errors
///
/// A null descriptor, a dimension WIE does not create, or a size outside WIE's
/// range — every one of them a guest can act on. A *Metal* allocation failure is
/// not an error: the record is built without a Metal object, which is what "the
/// resource exists but cannot be drawn with" means for the API contract.
pub(crate) fn new_resource_record(
    ctx: &mut HandlerContext<'_>,
    descriptor_address: u64,
    heap_properties_type: u32,
    heap: u64,
    offset: u64,
) -> Result<ResourceRecord> {
    if descriptor_address == 0 {
        anyhow::bail!("null D3D12_RESOURCE_DESC");
    }
    let mut desc = [0_u8; RESOURCE_DESC_BYTES];
    read_bytes(&mut *ctx.engine, descriptor_address, &mut desc)?;
    let dimension = read_u32(&mut *ctx.engine, descriptor_address + RESOURCE_DIMENSION)?;
    let width = read_u64(&mut *ctx.engine, descriptor_address + RESOURCE_WIDTH)?;
    let height = read_u32(&mut *ctx.engine, descriptor_address + RESOURCE_HEIGHT)?;
    let depth_or_array = read_u16(
        &mut *ctx.engine,
        descriptor_address + RESOURCE_DEPTH_OR_ARRAY,
    )?;
    let mip_levels = read_u16(&mut *ctx.engine, descriptor_address + RESOURCE_MIP_LEVELS)?;
    let format = read_u32(&mut *ctx.engine, descriptor_address + RESOURCE_FORMAT)?;
    let sample_count = read_u32(&mut *ctx.engine, descriptor_address + RESOURCE_SAMPLE_COUNT)?;

    let storage = if heap_properties_type == HEAP_TYPE_DEFAULT {
        BufferStorage::Private
    } else {
        BufferStorage::Shared
    };
    let texture_storage = if heap_properties_type == HEAP_TYPE_DEFAULT {
        TextureStorage::Private
    } else {
        TextureStorage::Shared
    };
    let mut record = ResourceRecord {
        desc,
        dimension,
        width,
        offset,
        heap,
        heap_type: heap_properties_type,
        gpu_va: 0,
        mapped_va: 0,
        mapped: false,
        buffer: None,
        texture: None,
        shadow: None,
    };

    match dimension {
        DIMENSION_BUFFER => {
            if width == 0 || width > MAX_BUFFER_BYTES {
                anyhow::bail!("buffer resource of {width} bytes is outside WIE's range");
            }
            // A placed resource sub-allocates from its heap; a committed one gets
            // its own allocation. Either way the record carries whatever Metal
            // produced, including nothing.
            record.buffer = if heap != 0 {
                match ctx.state.d3d12().heap_metal(heap) {
                    Some(metal) => match metal.new_buffer(width, storage) {
                        Ok(buffer) => Some(buffer),
                        Err(error) => {
                            tracing::debug!(target: "wied3d12", %error, "placed buffer refused");
                            None
                        }
                    },
                    None => None,
                }
            } else {
                metal_buffer(width, storage)
            };
            record.gpu_va = ctx.state.d3d12().take_gpu_va();
            if record.gpu_va == 0 {
                anyhow::bail!("the GPU virtual address space is exhausted");
            }
        }
        DIMENSION_TEXTURE1D | DIMENSION_TEXTURE2D | DIMENSION_TEXTURE3D => {
            let edge = u32::try_from(width).unwrap_or(u32::MAX);
            if edge == 0 || edge > MAX_TEXTURE_EDGE {
                anyhow::bail!("texture of {edge} texels is outside WIE's range");
            }
            let described = texture_descriptor(
                dimension,
                edge,
                height,
                depth_or_array,
                mip_levels,
                format,
                sample_count,
                texture_storage,
            );
            record.texture = match described {
                Some(described) => {
                    if heap != 0 {
                        match ctx.state.d3d12().heap_metal(heap) {
                            Some(metal) => match metal.new_texture(&described) {
                                Ok(texture) => Some(texture),
                                Err(error) => {
                                    tracing::debug!(target: "wied3d12", %error, "placed texture refused");
                                    None
                                }
                            },
                            None => None,
                        }
                    } else {
                        metal_texture(&described)
                    }
                }
                None => None,
            };
        }
        _ => anyhow::bail!("D3D12_RESOURCE_DIMENSION {dimension} is not a resource"),
    }
    Ok(record)
}

/// A `MTLTextureDescriptor` for a D3D12 texture description, or `None` when the
/// `DXGI_FORMAT` has no Metal counterpart WIE maps.
#[expect(
    clippy::too_many_arguments,
    reason = "one parameter per descriptor field; bundling them into a struct would rename the same seven values"
)]
fn texture_descriptor(
    dimension: u32,
    width: u32,
    height: u32,
    depth_or_array: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    storage: TextureStorage,
) -> Option<TextureDescriptor> {
    let format = pixel_format(format)?;
    let height = if dimension == DIMENSION_TEXTURE1D {
        1
    } else {
        height.max(1)
    };
    let texture_type = match dimension {
        DIMENSION_TEXTURE1D if depth_or_array > 1 => TextureType::D1Array,
        DIMENSION_TEXTURE1D => TextureType::D1,
        DIMENSION_TEXTURE3D => TextureType::D3,
        _ if sample_count > 1 => TextureType::D2Multisample,
        _ if depth_or_array > 1 => TextureType::D2Array,
        _ => TextureType::D2,
    };
    let descriptor = TextureDescriptor::new(width, height, format)
        .with_texture_type(texture_type)
        .with_depth(if dimension == DIMENSION_TEXTURE3D {
            u32::from(depth_or_array.max(1))
        } else {
            1
        })
        .with_mip_levels(u32::from(mip_levels.max(1)))
        .with_storage_mode(storage)
        .with_usage(
            TextureUsage::SHADER_READ
                | TextureUsage::SHADER_WRITE
                | TextureUsage::RENDER_TARGET
                | TextureUsage::PIXEL_FORMAT_VIEW,
        );
    let descriptor = if depth_or_array > 1 && !matches!(texture_type, TextureType::D3) {
        descriptor.with_array_length(u32::from(depth_or_array))
    } else {
        descriptor
    };
    Some(if sample_count > 1 {
        descriptor.with_sample_count(sample_count)
    } else {
        descriptor
    })
}

/// `DXGI_FORMAT` → Metal pixel format, for the formats a D3D12 guest renders
/// with.
///
/// Deliberately narrow: an unmapped format leaves the resource without a Metal
/// texture rather than with a channel-swapped one, so a guest sees an empty draw
/// instead of a wrong image.
pub(crate) fn pixel_format(format: u32) -> Option<PixelFormat> {
    Some(match format {
        // DXGI_FORMAT_R32G32B32A32_FLOAT
        2 => PixelFormat::Rgba32Float,
        // DXGI_FORMAT_R32G32B32_FLOAT has no 3-channel Metal format.
        // DXGI_FORMAT_R16G16B16A16_FLOAT
        10 => PixelFormat::Rgba16Float,
        // DXGI_FORMAT_R32G32_FLOAT
        16 => PixelFormat::Rg32Float,
        // DXGI_FORMAT_R10G10B10A2_UNORM
        24 => PixelFormat::Rgb10a2Unorm,
        // DXGI_FORMAT_R8G8B8A8_UNORM
        28 => PixelFormat::Rgba8Unorm,
        // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        29 => PixelFormat::Rgba8UnormSrgb,
        // DXGI_FORMAT_R8G8B8A8_UINT
        30 => PixelFormat::R8Uint,
        // DXGI_FORMAT_R16G16_FLOAT
        34 => PixelFormat::Rg16Float,
        // DXGI_FORMAT_D32_FLOAT
        40 => PixelFormat::Depth32Float,
        // DXGI_FORMAT_R32_FLOAT
        41 => PixelFormat::R32Float,
        // DXGI_FORMAT_R32_UINT
        42 => PixelFormat::R32Uint,
        // DXGI_FORMAT_R32_SINT
        43 => PixelFormat::R32Sint,
        // DXGI_FORMAT_D24_UNORM_S8_UINT
        45 => PixelFormat::Depth32FloatStencil8,
        // DXGI_FORMAT_R16_FLOAT
        54 => PixelFormat::R16Float,
        // DXGI_FORMAT_D16_UNORM
        55 => PixelFormat::Depth16Unorm,
        // DXGI_FORMAT_R8_UNORM
        61 => PixelFormat::R8Unorm,
        // DXGI_FORMAT_R8_UINT
        62 => PixelFormat::R8Uint,
        // DXGI_FORMAT_B8G8R8A8_UNORM
        87 => PixelFormat::Bgra8Unorm,
        // DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        91 => PixelFormat::Bgra8UnormSrgb,
        _ => return None,
    })
}

/// A standalone Metal buffer, or `None` without a GPU or when Metal refused.
fn metal_buffer(size: u64, storage: BufferStorage) -> Option<Buffer> {
    let gpu = crate::gpu::shared_gpu()?;
    match Buffer::new(gpu.device(), size, storage) {
        Ok(buffer) => Some(buffer),
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "Metal buffer creation failed");
            None
        }
    }
}

/// A standalone Metal texture, or `None` without a GPU or when Metal refused.
fn metal_texture(descriptor: &TextureDescriptor) -> Option<Texture> {
    let gpu = crate::gpu::shared_gpu()?;
    match Texture::new(gpu.device(), descriptor) {
        Ok(texture) => Some(texture),
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "Metal texture creation failed");
            None
        }
    }
}

// ── Mirror synchronisation ─────────────────────────────────────────────────

/// Copy the guest mirror into the Metal buffer — the `UPLOAD` direction.
///
/// Takes the engine rather than the whole context so the caller can hold a
/// borrow of `ctx.state` while this borrows `ctx.engine`: the two are disjoint
/// fields, and threading a `&mut HandlerContext` through here would re-borrow the
/// whole struct.
pub(crate) fn flush_to_metal(
    engine: &mut dyn CpuEngine,
    record: &mut ResourceRecord,
) -> Result<()> {
    let len = usize::try_from(record.width).context("upload size")?;
    let mut bytes = vec![0_u8; len];
    read_bytes(engine, record.mapped_va, &mut bytes)?;
    if let Some(shadow) = record.shadow_mut() {
        copy_prefix(shadow, &bytes);
    }
    let Some(buffer) = record.buffer() else {
        return Ok(());
    };
    let bytes = record.shadow().unwrap_or(&bytes);
    buffer.write_bytes(0, bytes).context("upload to Metal")?;
    Ok(())
}

/// Copy the Metal buffer out to the guest mirror — the `READBACK` direction.
pub(crate) fn fetch_from_metal(
    engine: &mut dyn CpuEngine,
    record: &mut ResourceRecord,
) -> Result<()> {
    let len = usize::try_from(record.width).context("readback size")?;
    let staged = match record.buffer() {
        Some(buffer) => {
            let mut bytes = vec![0_u8; len];
            buffer
                .read_bytes(0, &mut bytes)
                .context("readback from Metal")?;
            bytes
        }
        // No Metal buffer: the shadow is the last thing that wrote this resource,
        // which is where a query resolve or an earlier `Unmap` left it.
        None => match record.shadow() {
            Some(shadow) => shadow.to_vec(),
            None => return Ok(()),
        },
    };
    if let Some(shadow) = record.shadow_mut() {
        copy_prefix(shadow, &staged);
    }
    write_bytes(engine, record.mapped_va, &staged)?;
    Ok(())
}

/// Copy the overlapping prefix of `source` into `target`.
///
/// Every synchronisation here moves between blocks of the same resource, but the
/// lengths can disagree by an entry that was resized around a shadow, and a
/// `break` on the first unconvertible range is what the callers did before.
fn copy_prefix(target: &mut [u8], source: &[u8]) {
    let limit = target.len().min(source.len());
    if let (Some(target), Some(source)) = (target.get_mut(..limit), source.get(..limit)) {
        target.copy_from_slice(source);
    }
}

/// Write `bytes` at `offset` of a buffer resource.
///
/// The write lands in the CPU shadow and in the Metal buffer, so a guest that maps
/// the resource and a GPU that reads it see the same values. Reports `false` for a
/// range outside the buffer, which the caller turns into `E_INVALIDARG` rather than
/// writing into a neighbouring allocation.
pub(crate) fn write_buffer_bytes(record: &mut ResourceRecord, offset: u64, bytes: &[u8]) -> bool {
    if record.dimension != DIMENSION_BUFFER {
        return false;
    }
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let end = offset.saturating_add(len);
    if end > record.width {
        return false;
    }
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    if let Some(shadow) = record.shadow_mut()
        && let Some(slice) = shadow.get_mut(start..start.saturating_add(bytes.len()))
    {
        slice.copy_from_slice(bytes);
    }
    if let Some(buffer) = record.buffer()
        && let Err(error) = buffer.write_bytes(offset, bytes)
    {
        tracing::debug!(target: "wied3d12", %error, "buffer write refused by Metal");
    }
    true
}

// ── ID3D12Heap ─────────────────────────────────────────────────────────────

/// `ID3D12Heap` vtable.
pub(crate) fn dispatch_heap(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: GetDesc(this, D3D12_HEAP_DESC *pDesc)
        8 => {
            let this = ctx.engine.read_rcx()?;
            let out = arg(&mut *ctx.engine, 1)?;
            let desc = match ctx.state.d3d12().payload(this) {
                Some(ObjectPayload::Heap(heap)) => heap.desc,
                _ => return ctx.finish(E_INVALIDARG),
            };
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_bytes(&mut *ctx.engine, out, &desc)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── ID3D12Resource ─────────────────────────────────────────────────────────

/// `ID3D12Resource` vtable.
pub(crate) fn dispatch_resource(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: Map(this, Subresource, pReadRange, ppData)
        8 => handle_map(ctx, this),
        // 9: Unmap(this, Subresource, pWrittenRange)
        9 => handle_unmap(ctx, this),
        // 10: GetDesc(this, D3D12_RESOURCE_DESC *pDesc)
        10 => handle_get_desc(ctx, this),
        // 11: GetGPUVirtualAddress — an address, not an HRESULT
        11 => {
            let address = match ctx.state.d3d12().payload(this) {
                Some(ObjectPayload::Resource(resource)) => resource.gpu_va(),
                _ => 0,
            };
            ctx.finish(address)
        }
        // 12: WriteToSubresource, 13: ReadFromSubresource
        12 | 13 => handle_subresource_copy(ctx, this, slot == 12),
        // 14: GetHeapProperties
        14 => handle_heap_properties(ctx, this),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID3D12Resource::GetDesc`.
fn handle_get_desc(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 1)?;
    let desc = match ctx.state.d3d12().payload(this) {
        Some(ObjectPayload::Resource(resource)) => *resource.desc_bytes(),
        _ => return ctx.finish(E_INVALIDARG),
    };
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_bytes(&mut *ctx.engine, out, &desc)?;
    ctx.finish(S_OK)
}

/// `ID3D12Resource::Map`.
///
/// A `DEFAULT` resource is not CPU-visible and answers `E_INVALIDARG`, exactly as
/// Windows does. A `UPLOAD` map hands out the mirror the guest writes into; a
/// `READBACK` map first pulls the GPU copy back, because a guest maps a readback
/// buffer precisely to see what the GPU wrote.
fn handle_map(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 3)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let (heap_type, width, already_mapped, existing) = match ctx.state.d3d12().payload(this) {
        Some(ObjectPayload::Resource(resource)) => (
            resource.heap_type(),
            resource.width,
            resource.mapped,
            resource.mapped_va,
        ),
        _ => return ctx.finish(E_INVALIDARG),
    };
    if heap_type == HEAP_TYPE_DEFAULT {
        write_u64(&mut *ctx.engine, out, 0)?;
        return ctx.finish(E_INVALIDARG);
    }
    if already_mapped && existing != 0 {
        write_u64(&mut *ctx.engine, out, existing)?;
        return ctx.finish(S_OK);
    }
    let mapped = alloc_guest(ctx, width);
    if mapped == 0 {
        write_u64(&mut *ctx.engine, out, 0)?;
        return ctx.finish(E_INVALIDARG);
    }
    if let Some(ObjectPayload::Resource(resource)) = ctx.state.d3d12().payload_mut(this) {
        resource.mapped_va = mapped;
        resource.mapped = true;
        if heap_type == HEAP_TYPE_READBACK
            && let Err(error) = fetch_from_metal(&mut *ctx.engine, resource)
        {
            tracing::debug!(target: "wied3d12", %error, "readback map could not fetch");
        }
    }
    write_u64(&mut *ctx.engine, out, mapped)?;
    ctx.finish(S_OK)
}

/// `ID3D12Resource::Unmap`.
///
/// `UPLOAD` pushes the mirror to the Metal buffer here, which is when D3D12
/// promises the GPU will see the bytes; `READBACK` has nothing to publish. The
/// mirror stays allocated until the resource is released, so a guest that maps,
/// unmaps and maps again does not pay a second allocation.
fn handle_unmap(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let heap_type = match ctx.state.d3d12().payload(this) {
        Some(ObjectPayload::Resource(resource)) => resource.heap_type(),
        _ => return ctx.finish(E_INVALIDARG),
    };
    if let Some(ObjectPayload::Resource(resource)) = ctx.state.d3d12().payload_mut(this) {
        if heap_type == HEAP_TYPE_UPLOAD
            && let Err(error) = flush_to_metal(&mut *ctx.engine, resource)
        {
            tracing::debug!(target: "wied3d12", %error, "upload unmap could not flush");
        }
        resource.mapped = false;
    }
    ctx.finish(S_OK)
}

/// `ID3D12Resource::WriteToSubresource` / `ReadFromSubresource`.
///
/// Both copy between guest memory and the mirror — the CPU-visible side of an
/// `UPLOAD`/`READBACK` resource. A `DEFAULT` resource has no mirror and is
/// refused, as on Windows. The copy covers the whole resource: a mirror is one
/// row set wide, and honouring a caller's row pitch would read past what WIE
/// allocated.
fn handle_subresource_copy(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    write: bool,
) -> Result<WinApiHandlerResult> {
    let (heap_type, width, mapped) = match ctx.state.d3d12().payload(this) {
        Some(ObjectPayload::Resource(resource)) => {
            (resource.heap_type(), resource.width, resource.mapped_va)
        }
        _ => return ctx.finish(E_INVALIDARG),
    };
    if heap_type == HEAP_TYPE_DEFAULT || mapped == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    // WriteToSubresource(this, DstSubresource, pDstBox, pSrcData, ...);
    // ReadFromSubresource(this, pDstData, DstRowPitch, DstDepthPitch, ...). The
    // byte pointer is argument 3 and 1 respectively.
    let data = if write {
        arg(&mut *ctx.engine, 3)?
    } else {
        arg(&mut *ctx.engine, 1)?
    };
    if data == 0 {
        return ctx.finish(E_POINTER);
    }
    let len = usize::try_from(width).context("subresource size")?;
    let mut bytes = vec![0_u8; len];
    if write {
        read_bytes(&mut *ctx.engine, data, &mut bytes)?;
        write_bytes(&mut *ctx.engine, mapped, &bytes)?;
        if let Some(ObjectPayload::Resource(resource)) = ctx.state.d3d12().payload_mut(this) {
            flush_to_metal(&mut *ctx.engine, resource)?;
        }
    } else {
        read_bytes(&mut *ctx.engine, mapped, &mut bytes)?;
        write_bytes(&mut *ctx.engine, data, &bytes)?;
    }
    ctx.finish(S_OK)
}

/// `ID3D12Resource::GetHeapProperties`.
fn handle_heap_properties(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let (heap_type, heap) = match ctx.state.d3d12().payload(this) {
        Some(ObjectPayload::Resource(resource)) => (resource.heap_type(), resource.heap),
        _ => return ctx.finish(E_INVALIDARG),
    };
    // A placed resource reports the flags of the heap it lives in; a committed one
    // reports none, which is D3D12's answer for a resource created without a heap.
    let heap_flags = match ctx.state.d3d12().payload(heap) {
        Some(ObjectPayload::Heap(record)) => heap_desc_flags(&record.desc),
        _ => 0,
    };
    let properties = arg(&mut *ctx.engine, 1)?;
    let flags_out = arg(&mut *ctx.engine, 2)?;
    if properties == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u32(
        &mut *ctx.engine,
        properties + HEAP_PROPERTIES_TYPE,
        heap_type,
    )?;
    // `CPUPageProperty` and `MemoryPoolPreference` stay as the guest left them:
    // WIE has one memory pool and does not distinguish them.
    if flags_out != 0 {
        write_u32(&mut *ctx.engine, flags_out, heap_flags)?;
    }
    ctx.finish(S_OK)
}

// ── State helpers ──────────────────────────────────────────────────────────

impl D3D12State {
    /// The Metal heap behind `heap`, when it exists.
    pub(crate) fn heap_metal(&self, heap: u64) -> Option<&Heap> {
        match self.payload(heap) {
            Some(ObjectPayload::Heap(record)) => record.metal.as_ref(),
            _ => None,
        }
    }

    /// The resource object whose GPU virtual address is exactly `address`.
    pub(crate) fn resource_at_gpu_va(&self, address: u64) -> Option<u64> {
        self.objects()
            .find(|(_, payload)| match payload {
                ObjectPayload::Resource(record) => record.gpu_va() == address,
                _ => false,
            })
            .map(|(object, _)| object)
    }
}

/// Create the `ID3D12Resource` object for `record` and store it through `out`.
pub(crate) fn hand_out_resource(
    ctx: &mut HandlerContext<'_>,
    record: ResourceRecord,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let object = alloc_object(
        ctx,
        IFACE_RESOURCE,
        RESOURCE_SLOTS,
        ObjectPayload::Resource(Box::new(record)),
    )?;
    hand_out(ctx, object, out)
}
