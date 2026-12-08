//! The `RTS0` root-signature container: serializer and deserializer.
//!
//! A D3D12 root signature reaches the driver as a *blob*, not as a struct tree:
//! the guest serializes `D3D12_ROOT_SIGNATURE_DESC` with
//! `D3D12SerializeRootSignature` and hands the bytes to
//! `ID3D12Device::CreateRootSignature`. Metal's argument layout has no root
//! signature at all, so what WIE needs out of the blob is the *shape* the guest
//! declared — which root parameters exist, how a descriptor table's ranges map
//! onto registers, which static samplers to bind — and the blob is the only place
//! that shape is written down.
//!
//! # The container
//!
//! ```text
//! "RTS0"           4 bytes
//! version          u32   (1 = D3D_ROOT_SIGNATURE_VERSION_1_0, 2 = …_1_1)
//! num_parameters   u32
//! num_samplers     u32
//! flags            u32   (D3D12_ROOT_SIGNATURE_FLAGS)
//! parameters       num_parameters × parameter
//! samplers         num_samplers   × sampler
//! ```
//!
//! One parameter is `parameter_type`, `shader_visibility`, then the union the
//! type selects: a descriptor table is `num_ranges` + `num_ranges × range`; a
//! 32-bit-constants block is `shader_register`, `register_space`,
//! `num_32bit_values`; a root descriptor is `shader_register`,
//! `register_space`. A range is `range_type`, `num_descriptors`,
//! `base_shader_register`, `register_space`, `offset_in_table`, and — for
//! version 1.1 and later — a trailing `flags`. One sampler is the thirteen
//! `D3D12_STATIC_SAMPLER_DESC` fields.
//!
//! Version 1.1 differs from 1.0 in exactly one place in this container: a
//! descriptor range carries `D3D12_DESCRIPTOR_RANGE_FLAGS`. Version 1.2 is
//! accepted and written as 1.1, because 1.2 changed no serialized field — it only
//! relaxed what a *table* may mix — so a guest that asks for 1.2 gets a blob a
//! 1.1 reader understands, which is what the runtime's own `RTS0` does.
//!
//! # Why the reader is strict
//!
//! A root signature is consumed by every pipeline created after it, so a
//! half-understood one is worse than a refused one: the reader validates the
//! magic, the version, the declared counts against D3D12's own limits, and the
//! length of the buffer, and answers `E_INVALIDARG` for anything it cannot read
//! exactly. It never guesses at a missing field.

use anyhow::{Context as _, Result};

use crate::d3d12::{
    BLOB_SLOTS, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_D3D_BLOB,
    ObjectPayload, alloc_guest, alloc_object, hand_out, iid_ok, u32_of,
};
use crate::guest_memory::{read_bytes, read_u32, write_bytes, write_u64};

use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The container magic, in bytes.
pub(crate) const MAGIC: &[u8; 4] = b"RTS0";

/// `D3D12_MAX_ROOT_COST / a root parameter's own cost` — D3D12 allows 64 root
/// parameters, which is also the hard limit a serializer must enforce.
pub(crate) const MAX_PARAMETERS: u32 = 64;
/// D3D12's per-table descriptor-range limit.
pub(crate) const MAX_RANGES_PER_TABLE: u32 = 16;
/// D3D12's static-sampler limit.
pub(crate) const MAX_STATIC_SAMPLERS: u32 = 64;

/// `D3D_ROOT_SIGNATURE_VERSION_1_0` and `…_1_1` as the container records them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootSignatureVersion {
    /// `D3D_ROOT_SIGNATURE_VERSION_1` — no per-range flags.
    V1_0,
    /// `D3D_ROOT_SIGNATURE_VERSION_1_1` — each range carries flags.
    V1_1,
}

impl RootSignatureVersion {
    /// The word the container's header carries.
    pub(crate) const fn word(self) -> u32 {
        match self {
            Self::V1_0 => 1,
            Self::V1_1 => 2,
        }
    }

    /// Parse a header word; `None` for a version this reader does not know.
    fn from_word(word: u32) -> Option<Self> {
        match word {
            1 => Some(Self::V1_0),
            2 | 3 => Some(Self::V1_1),
            _ => None,
        }
    }
}

/// One descriptor range of a descriptor table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct DescriptorRange {
    /// `D3D12_DESCRIPTOR_RANGE_TYPE` — CBV, SRV, UAV or sampler.
    pub range_type: u32,
    /// `NumDescriptors`; `u32::MAX` is D3D12's "unbounded".
    pub num_descriptors: u32,
    /// `BaseShaderRegister`.
    pub base_shader_register: u32,
    /// `RegisterSpace`.
    pub register_space: u32,
    /// `OffsetInDescriptorsFromTableStart`; `u32::MAX` means "append".
    pub offset_in_table: u32,
    /// `D3D12_DESCRIPTOR_RANGE_FLAGS` — 1.1 and later only.
    pub flags: u32,
}

/// One root parameter.
///
/// Flat rather than an enum: the wire format is a tagged union, so a flat struct
/// whose unused fields stay zero is both the natural serializer shape and an
/// exact round trip — a `D3D12_ROOT_PARAMETER` for a root descriptor really does
/// carry a zeroed range pointer and a zero `Num32BitValues`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RootParameter {
    /// `D3D12_ROOT_PARAMETER_TYPE`.
    pub parameter_type: u32,
    /// `D3D12_SHADER_VISIBILITY`.
    pub visibility: u32,
    /// Descriptor ranges, when `parameter_type` is a table.
    pub ranges: Vec<DescriptorRange>,
    /// `ShaderRegister` of a root descriptor or a constants block.
    pub shader_register: u32,
    /// `RegisterSpace` of a root descriptor or a constants block.
    pub register_space: u32,
    /// `Num32BitValues` of a 32-bit-constants block.
    pub num_32bit_values: u32,
}

/// One static sampler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StaticSampler {
    /// `D3D12_FILTER`.
    pub filter: u32,
    /// `D3D12_TEXTURE_ADDRESS_MODE` for U.
    pub address_u: u32,
    /// `D3D12_TEXTURE_ADDRESS_MODE` for V.
    pub address_v: u32,
    /// `D3D12_TEXTURE_ADDRESS_MODE` for W.
    pub address_w: u32,
    /// `MipLODBias` as the IEEE-754 bit pattern the guest wrote.
    pub mip_lod_bias: u32,
    /// `MaxAnisotropy`.
    pub max_anisotropy: u32,
    /// `D3D12_COMPARISON_FUNC`.
    pub comparison_func: u32,
    /// `D3D12_STATIC_BORDER_COLOR`.
    pub border_color: u32,
    /// `MinLOD` as bits.
    pub min_lod: u32,
    /// `MaxLOD` as bits.
    pub max_lod: u32,
    /// `ShaderRegister`.
    pub shader_register: u32,
    /// `RegisterSpace`.
    pub register_space: u32,
    /// `D3D12_SHADER_VISIBILITY`.
    pub visibility: u32,
}

/// A whole root signature description.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RootSignatureDesc {
    /// The container version the description was written at.
    pub version: u32,
    /// `D3D12_ROOT_SIGNATURE_FLAGS`.
    pub flags: u32,
    /// Root parameters, in binding order.
    pub parameters: Vec<RootParameter>,
    /// Static samplers, in declaration order.
    pub static_samplers: Vec<StaticSampler>,
}

impl RootSignatureDesc {
    /// The version, decoded; `None` when the blob named one WIE cannot read.
    pub(crate) fn signature_version(&self) -> Option<RootSignatureVersion> {
        RootSignatureVersion::from_word(self.version)
    }

    /// Bytes the container needs for this description.
    fn encoded_len(&self, version: RootSignatureVersion) -> u64 {
        let ranges: u64 = self
            .parameters
            .iter()
            .map(|parameter| u64::try_from(parameter.ranges.len()).unwrap_or(u64::MAX))
            .sum();
        let per_range = match version {
            RootSignatureVersion::V1_0 => RANGE_BYTES_V1_0,
            RootSignatureVersion::V1_1 => RANGE_BYTES_V1_1,
        };
        let parameters = u64::try_from(self.parameters.len()).unwrap_or(u64::MAX);
        let samplers = u64::try_from(self.static_samplers.len()).unwrap_or(u64::MAX);
        (HEADER_BYTES as u64)
            .saturating_add(parameters.saturating_mul(PARAMETER_BYTES as u64))
            .saturating_add(ranges.saturating_mul(per_range))
            .saturating_add(samplers.saturating_mul(SAMPLER_BYTES as u64))
    }

    /// Serialize to the `RTS0` container.
    ///
    /// # Errors
    ///
    /// The description declares more parameters, ranges or samplers than D3D12
    /// allows: a blob that no reader could accept is not worth writing.
    pub(crate) fn serialize(&self) -> Result<Vec<u8>> {
        let version = self
            .signature_version()
            .context("root signature version is outside 1.0–1.2")?;
        if u32::try_from(self.parameters.len()).unwrap_or(u32::MAX) > MAX_PARAMETERS {
            anyhow::bail!("more than {MAX_PARAMETERS} root parameters");
        }
        if u32::try_from(self.static_samplers.len()).unwrap_or(u32::MAX) > MAX_STATIC_SAMPLERS {
            anyhow::bail!("more than {MAX_STATIC_SAMPLERS} static samplers");
        }
        let mut out = Vec::with_capacity(usize::try_from(self.encoded_len(version)).unwrap_or(0));
        out.extend_from_slice(MAGIC);
        for word in [
            version.word(),
            u32::try_from(self.parameters.len()).context("parameter count")?,
            u32::try_from(self.static_samplers.len()).context("sampler count")?,
            self.flags,
        ] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        for parameter in &self.parameters {
            if u32::try_from(parameter.ranges.len()).unwrap_or(u32::MAX) > MAX_RANGES_PER_TABLE {
                anyhow::bail!("more than {MAX_RANGES_PER_TABLE} ranges in one table");
            }
            out.extend_from_slice(&parameter.parameter_type.to_le_bytes());
            out.extend_from_slice(&parameter.visibility.to_le_bytes());
            if parameter.parameter_type == PARAMETER_TYPE_DESCRIPTOR_TABLE {
                out.extend_from_slice(
                    &u32::try_from(parameter.ranges.len())
                        .context("range count")?
                        .to_le_bytes(),
                );
                for range in &parameter.ranges {
                    out.extend_from_slice(&range.range_type.to_le_bytes());
                    out.extend_from_slice(&range.num_descriptors.to_le_bytes());
                    out.extend_from_slice(&range.base_shader_register.to_le_bytes());
                    out.extend_from_slice(&range.register_space.to_le_bytes());
                    if version == RootSignatureVersion::V1_1 {
                        out.extend_from_slice(&range.flags.to_le_bytes());
                    }
                    out.extend_from_slice(&range.offset_in_table.to_le_bytes());
                }
                // The union's other members are zero in a table parameter; the
                // reader relies on the discriminator, not on these words, but
                // writing them keeps the record a fixed 24-byte stride so a
                // reader that wants to seek can.
                out.extend_from_slice(&0_u32.to_le_bytes());
                out.extend_from_slice(&0_u32.to_le_bytes());
                out.extend_from_slice(&0_u32.to_le_bytes());
            } else {
                out.extend_from_slice(&parameter.shader_register.to_le_bytes());
                out.extend_from_slice(&parameter.register_space.to_le_bytes());
                out.extend_from_slice(&parameter.num_32bit_values.to_le_bytes());
                out.extend_from_slice(&0_u32.to_le_bytes());
            }
        }
        for sampler in &self.static_samplers {
            for word in [
                sampler.filter,
                sampler.address_u,
                sampler.address_v,
                sampler.address_w,
                sampler.mip_lod_bias,
                sampler.max_anisotropy,
                sampler.comparison_func,
                sampler.border_color,
                sampler.min_lod,
                sampler.max_lod,
                sampler.shader_register,
                sampler.register_space,
                sampler.visibility,
            ] {
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
        Ok(out)
    }

    /// Read a `RTS0` container.
    ///
    /// # Errors
    ///
    /// Not an `RTS0` container, a version this reader does not know, a count
    /// outside D3D12's limits, or a buffer shorter than the counts claim.
    pub(crate) fn deserialize(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(bytes);
        let magic = reader
            .take(4)
            .context("the blob is shorter than its magic")?;
        if magic != MAGIC {
            anyhow::bail!("not an RTS0 root signature container");
        }
        let version_word = reader.u32()?;
        let version = RootSignatureVersion::from_word(version_word)
            .context("root signature container version")?;
        let num_parameters = reader.u32()?;
        let num_samplers = reader.u32()?;
        let flags = reader.u32()?;
        if num_parameters > MAX_PARAMETERS {
            anyhow::bail!("{num_parameters} root parameters exceeds {MAX_PARAMETERS}");
        }
        if num_samplers > MAX_STATIC_SAMPLERS {
            anyhow::bail!("{num_samplers} static samplers exceeds {MAX_STATIC_SAMPLERS}");
        }
        let mut parameters = Vec::with_capacity(usize::try_from(num_parameters).unwrap_or(0));
        for _ in 0..num_parameters {
            let parameter_type = reader.u32()?;
            let visibility = reader.u32()?;
            let mut parameter = RootParameter {
                parameter_type,
                visibility,
                ..RootParameter::default()
            };
            if parameter_type == PARAMETER_TYPE_DESCRIPTOR_TABLE {
                let num_ranges = reader.u32()?;
                if num_ranges > MAX_RANGES_PER_TABLE {
                    anyhow::bail!(
                        "{num_ranges} ranges in one table exceeds {MAX_RANGES_PER_TABLE}"
                    );
                }
                for _ in 0..num_ranges {
                    let range_type = reader.u32()?;
                    let num_descriptors = reader.u32()?;
                    let base_shader_register = reader.u32()?;
                    let register_space = reader.u32()?;
                    let flags = if version == RootSignatureVersion::V1_1 {
                        reader.u32()?
                    } else {
                        0
                    };
                    let offset_in_table = reader.u32()?;
                    parameter.ranges.push(DescriptorRange {
                        range_type,
                        num_descriptors,
                        base_shader_register,
                        register_space,
                        offset_in_table,
                        flags,
                    });
                }
                // The unused union words of a table parameter.
                reader.u32()?;
                reader.u32()?;
                reader.u32()?;
            } else {
                parameter.shader_register = reader.u32()?;
                parameter.register_space = reader.u32()?;
                parameter.num_32bit_values = reader.u32()?;
                reader.u32()?;
            }
            parameters.push(parameter);
        }
        let mut static_samplers = Vec::with_capacity(usize::try_from(num_samplers).unwrap_or(0));
        for _ in 0..num_samplers {
            static_samplers.push(StaticSampler {
                filter: reader.u32()?,
                address_u: reader.u32()?,
                address_v: reader.u32()?,
                address_w: reader.u32()?,
                mip_lod_bias: reader.u32()?,
                max_anisotropy: reader.u32()?,
                comparison_func: reader.u32()?,
                border_color: reader.u32()?,
                min_lod: reader.u32()?,
                max_lod: reader.u32()?,
                shader_register: reader.u32()?,
                register_space: reader.u32()?,
                visibility: reader.u32()?,
            });
        }
        Ok(Self {
            version: version.word(),
            flags,
            parameters,
            static_samplers,
        })
    }
}

/// `D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE`.
pub(crate) const PARAMETER_TYPE_DESCRIPTOR_TABLE: u32 = 0;

/// Header bytes: magic plus four words.
const HEADER_BYTES: usize = 20;
/// One parameter's fixed stride: type + visibility + three union words.
const PARAMETER_BYTES: usize = 20;
/// One 1.0 descriptor range: five words.
const RANGE_BYTES_V1_0: u64 = 20;
/// One 1.1 descriptor range: six words.
const RANGE_BYTES_V1_1: u64 = 24;
/// One static sampler: thirteen words.
const SAMPLER_BYTES: usize = 52;

/// Little-endian cursor over a guest blob.
///
/// A hand-rolled reader rather than `zerocopy` because the stream is
/// variable-length: every field's presence depends on a discriminator read
/// earlier, and the length check has to happen per field, not per struct.
struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.offset.saturating_add(len);
        let slice = self
            .bytes
            .get(self.offset..end)
            .context("the root signature blob ended mid-field")?;
        self.offset = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32> {
        let raw = self.take(4)?;
        let mut word = [0_u8; 4];
        word.copy_from_slice(raw);
        Ok(u32::from_le_bytes(word))
    }
}

// ── Guest struct decoding ──────────────────────────────────────────────────

/// `D3D12_ROOT_SIGNATURE_DESC`: `NumParameters`, `pParameters`,
/// `NumStaticSamplers`, `pStaticSamplers`, `Flags`.
const DESC_NUM_PARAMETERS: u64 = 0;
/// Offset of `pParameters` (8-byte aligned after the count).
const DESC_PARAMETERS: u64 = 8;
/// Offset of `NumStaticSamplers`.
const DESC_NUM_SAMPLERS: u64 = 16;
/// Offset of `pStaticSamplers`.
const DESC_SAMPLERS: u64 = 24;
/// Offset of `Flags`.
const DESC_FLAGS: u64 = 32;

/// `D3D12_ROOT_PARAMETER`: type, visibility, then the union.
const PARAMETER_TYPE: u64 = 0;
/// `ShaderVisibility`.
const PARAMETER_VISIBILITY: u64 = 4;
/// `NumDescriptorRanges` of a table, or `ShaderRegister` of a descriptor.
const PARAMETER_UNION_A: u64 = 8;
/// `pDescriptorRanges` of a table, or `RegisterSpace` of a descriptor.
const PARAMETER_UNION_B: u64 = 16;
/// `Num32BitValues` of a constants block.
const PARAMETER_NUM_32BIT: u64 = 16;

/// Size of `D3D12_ROOT_PARAMETER` / `D3D12_ROOT_PARAMETER1`.
const PARAMETER_STRIDE: u64 = 24;
/// Size of `D3D12_DESCRIPTOR_RANGE`.
const RANGE_STRIDE_V1_0: u64 = 20;
/// Size of `D3D12_DESCRIPTOR_RANGE1`.
const RANGE_STRIDE_V1_1: u64 = 24;
/// Size of `D3D12_STATIC_SAMPLER_DESC`.
const SAMPLER_STRIDE: u64 = 52;

/// Read `D3D12_ROOT_SIGNATURE_DESC` (1.0) or `D3D12_ROOT_SIGNATURE_DESC1` (1.1)
/// at `address`.
///
/// The two differ in nothing this reader keeps — the 1.1 forms only widen the
/// pointer types the guest already resolved — so one reader serves both and the
/// version word decides only how a *range* is written.
fn read_desc(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    version: RootSignatureVersion,
) -> Result<RootSignatureDesc> {
    if address == 0 {
        anyhow::bail!("null D3D12_ROOT_SIGNATURE_DESC");
    }
    let num_parameters = read_u32(&mut *ctx.engine, address + DESC_NUM_PARAMETERS)?;
    let parameters_ptr =
        crate::guest_memory::read_u64(&mut *ctx.engine, address + DESC_PARAMETERS)?;
    let num_samplers = read_u32(&mut *ctx.engine, address + DESC_NUM_SAMPLERS)?;
    let samplers_ptr = crate::guest_memory::read_u64(&mut *ctx.engine, address + DESC_SAMPLERS)?;
    let flags = read_u32(&mut *ctx.engine, address + DESC_FLAGS)?;
    if num_parameters > MAX_PARAMETERS {
        anyhow::bail!("{num_parameters} root parameters exceeds {MAX_PARAMETERS}");
    }
    if num_samplers > MAX_STATIC_SAMPLERS {
        anyhow::bail!("{num_samplers} static samplers exceeds {MAX_STATIC_SAMPLERS}");
    }
    if num_parameters != 0 && parameters_ptr == 0 {
        anyhow::bail!("{num_parameters} root parameters with a null array");
    }
    if num_samplers != 0 && samplers_ptr == 0 {
        anyhow::bail!("{num_samplers} static samplers with a null array");
    }
    let mut parameters = Vec::with_capacity(usize::try_from(num_parameters).unwrap_or(0));
    for index in 0..u64::from(num_parameters) {
        parameters.push(read_parameter(
            ctx,
            parameters_ptr + index * PARAMETER_STRIDE,
            version,
        )?);
    }
    let mut static_samplers = Vec::with_capacity(usize::try_from(num_samplers).unwrap_or(0));
    for index in 0..u64::from(num_samplers) {
        static_samplers.push(read_sampler(ctx, samplers_ptr + index * SAMPLER_STRIDE)?);
    }
    Ok(RootSignatureDesc {
        version: version.word(),
        flags,
        parameters,
        static_samplers,
    })
}

/// Read one `D3D12_ROOT_PARAMETER` / `D3D12_ROOT_PARAMETER1`.
fn read_parameter(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    version: RootSignatureVersion,
) -> Result<RootParameter> {
    let parameter_type = read_u32(&mut *ctx.engine, address + PARAMETER_TYPE)?;
    let visibility = read_u32(&mut *ctx.engine, address + PARAMETER_VISIBILITY)?;
    let mut parameter = RootParameter {
        parameter_type,
        visibility,
        ..RootParameter::default()
    };
    if parameter_type == PARAMETER_TYPE_DESCRIPTOR_TABLE {
        let num_ranges = read_u32(&mut *ctx.engine, address + PARAMETER_UNION_A)?;
        let ranges_ptr =
            crate::guest_memory::read_u64(&mut *ctx.engine, address + PARAMETER_UNION_B)?;
        if num_ranges > MAX_RANGES_PER_TABLE {
            anyhow::bail!("{num_ranges} ranges in one table exceeds {MAX_RANGES_PER_TABLE}");
        }
        if num_ranges != 0 && ranges_ptr == 0 {
            anyhow::bail!("{num_ranges} descriptor ranges with a null array");
        }
        let stride = match version {
            RootSignatureVersion::V1_0 => RANGE_STRIDE_V1_0,
            RootSignatureVersion::V1_1 => RANGE_STRIDE_V1_1,
        };
        for index in 0..u64::from(num_ranges) {
            parameter
                .ranges
                .push(read_range(ctx, ranges_ptr + index * stride, version)?);
        }
    } else if parameter_type == PARAMETER_TYPE_32BIT_CONSTANTS {
        parameter.shader_register = read_u32(&mut *ctx.engine, address + PARAMETER_UNION_A)?;
        parameter.register_space = read_u32(&mut *ctx.engine, address + PARAMETER_UNION_A + 4)?;
        parameter.num_32bit_values = read_u32(&mut *ctx.engine, address + PARAMETER_NUM_32BIT)?;
    } else {
        parameter.shader_register = read_u32(&mut *ctx.engine, address + PARAMETER_UNION_A)?;
        parameter.register_space = read_u32(&mut *ctx.engine, address + PARAMETER_UNION_A + 4)?;
    }
    Ok(parameter)
}

/// `D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS`.
const PARAMETER_TYPE_32BIT_CONSTANTS: u32 = 1;

/// Read one `D3D12_DESCRIPTOR_RANGE` / `D3D12_DESCRIPTOR_RANGE1`.
fn read_range(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    version: RootSignatureVersion,
) -> Result<DescriptorRange> {
    let range_type = read_u32(&mut *ctx.engine, address)?;
    let num_descriptors = read_u32(&mut *ctx.engine, address + 4)?;
    let base_shader_register = read_u32(&mut *ctx.engine, address + 8)?;
    let register_space = read_u32(&mut *ctx.engine, address + 12)?;
    let (flags, offset_in_table) = match version {
        RootSignatureVersion::V1_0 => (0, read_u32(&mut *ctx.engine, address + 16)?),
        RootSignatureVersion::V1_1 => (
            read_u32(&mut *ctx.engine, address + 16)?,
            read_u32(&mut *ctx.engine, address + 20)?,
        ),
    };
    Ok(DescriptorRange {
        range_type,
        num_descriptors,
        base_shader_register,
        register_space,
        offset_in_table,
        flags,
    })
}

/// Read one `D3D12_STATIC_SAMPLER_DESC`.
fn read_sampler(ctx: &mut HandlerContext<'_>, address: u64) -> Result<StaticSampler> {
    let mut words = [0_u32; 13];
    for (index, word) in words.iter_mut().enumerate() {
        let offset = u64::try_from(index).unwrap_or(0) * 4;
        *word = read_u32(&mut *ctx.engine, address + offset)?;
    }
    Ok(StaticSampler {
        filter: words[0],
        address_u: words[1],
        address_v: words[2],
        address_w: words[3],
        mip_lod_bias: words[4],
        max_anisotropy: words[5],
        comparison_func: words[6],
        border_color: words[7],
        min_lod: words[8],
        max_lod: words[9],
        shader_register: words[10],
        register_space: words[11],
        visibility: words[12],
    })
}

// ── Handlers ───────────────────────────────────────────────────────────────

/// `D3D12SerializeRootSignature` / `D3D12SerializeVersionedRootSignature`.
///
/// Both produce the same container; `versioned` only changes where the
/// description is read from and which version word the blob carries.
pub(crate) fn handle_serialize(
    ctx: &mut HandlerContext<'_>,
    versioned: bool,
) -> Result<WinApiHandlerResult> {
    let desc_ptr = arg(&mut *ctx.engine, 0)?;
    // A version word this runtime does not know is the guest's mistake, so it
    // answers `E_INVALIDARG` rather than escaping as an error the runtime would
    // have to invent an HRESULT for.
    let requested = if versioned {
        // `D3D12_VERSIONED_ROOT_SIGNATURE_DESC` carries the version word first,
        // then the union of the 1.0 and 1.1 descriptions — which starts 8 bytes
        // in, because a union holding pointers is pointer-aligned.
        read_u32(&mut *ctx.engine, desc_ptr)?
    } else {
        low_word(arg(&mut *ctx.engine, 1)?)
    };
    let Some(version) = RootSignatureVersion::from_word(requested) else {
        tracing::debug!(target: "wied3d12", requested, "unknown root signature version");
        return ctx.finish(E_INVALIDARG);
    };
    let desc_address = if versioned { desc_ptr + 8 } else { desc_ptr };
    let desc = match read_desc(ctx, desc_address, version) {
        Ok(desc) => desc,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "root signature description refused");
            return ctx.finish(E_INVALIDARG);
        }
    };
    let bytes = match desc.serialize() {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "root signature cannot be serialized");
            return ctx.finish(E_INVALIDARG);
        }
    };
    let pp_blob = arg(&mut *ctx.engine, if versioned { 1 } else { 2 })?;
    let pp_error = arg(&mut *ctx.engine, if versioned { 2 } else { 3 })?;
    if pp_error != 0 {
        write_u64(&mut *ctx.engine, pp_error, 0)?;
    }
    if pp_blob == 0 {
        return ctx.finish(E_POINTER);
    }
    let blob = match blob_from_bytes(ctx, &bytes) {
        Ok(blob) => blob,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "root signature blob allocation failed");
            return ctx.finish(E_OUTOFMEMORY);
        }
    };
    hand_out(ctx, blob, pp_blob)
}

/// The low 32 bits of a guest argument, for a `u32`-sized enum passed in a
/// 64-bit register.
fn low_word(value: u64) -> u32 {
    u32_of(value)
}

/// Which deserializer object a `D3D12Create…RootSignatureDeserializer` call
/// creates: the interface id, its vtable length, the `IID` family it answers,
/// and how the parsed description is recorded.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeserializerKind {
    /// [`crate::d3d12::IFACE_ROOT_SIGNATURE_DESERIALIZER`] or its versioned twin.
    pub interface: u16,
    /// Vtable length.
    pub slots: u8,
    /// The `IID`s the object answers besides `IUnknown`.
    pub family: &'static [[u8; 16]],
    /// Whether the versioned payload is recorded.
    pub versioned: bool,
}

/// `D3D12CreateRootSignatureDeserializer` and its versioned twin.
///
/// The blob is validated here — a malformed container never produces an object —
/// and then kept only as the parsed description, because none of the
/// deserializer's methods can hand back the description's pointer graph (see
/// [`crate::d3d12::dispatch_leaf_object`]).
pub(crate) fn handle_create_deserializer(
    ctx: &mut HandlerContext<'_>,
    kind: DeserializerKind,
) -> Result<WinApiHandlerResult> {
    let data = arg(&mut *ctx.engine, 0)?;
    let size = arg(&mut *ctx.engine, 1)?;
    let riid = arg(&mut *ctx.engine, 2)?;
    let out = arg(&mut *ctx.engine, 3)?;
    if data == 0 || size == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let len = match usize::try_from(size) {
        Ok(len) if len <= MAX_BLOB_BYTES => len,
        _ => return ctx.finish(E_INVALIDARG),
    };
    let mut bytes = vec![0_u8; len];
    read_bytes(&mut *ctx.engine, data, &mut bytes)?;
    let desc = match RootSignatureDesc::deserialize(&bytes) {
        Ok(desc) => desc,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "root signature blob refused");
            return ctx.finish(E_INVALIDARG);
        }
    };
    if !iid_ok(ctx, riid, kind.family)? {
        return ctx.finish(E_NOINTERFACE);
    }
    // The parse is the validation; the description itself is dropped because no
    // deserializer method can hand it back.
    let payload = if kind.versioned {
        ObjectPayload::VersionedDeserializer
    } else {
        ObjectPayload::Deserializer
    };
    drop(desc);
    let object = alloc_object(ctx, kind.interface, kind.slots, payload)?;
    hand_out(ctx, object, out)
}

/// Largest root-signature blob WIE will read. Far above any real signature
/// (which is a few hundred bytes) and low enough that a corrupt size cannot ask
/// the host for a gigabyte.
const MAX_BLOB_BYTES: usize = 1 << 20;

/// Wrap `bytes` in an `ID3DBlob` COM object.
///
/// The blob is a D3D12-window object rather than a `d3dcompiler` one: the
/// `d3dcompiler` blob table is private to that module and its `ID3DBlob` vtable
/// is exactly these five slots, so the two are interchangeable to a guest — it
/// receives a pointer, calls three or four slots on it, and releases it.
fn blob_from_bytes(ctx: &mut HandlerContext<'_>, bytes: &[u8]) -> Result<u64> {
    let size = u64::try_from(bytes.len()).context("blob size")?;
    let data_va = if size == 0 {
        0
    } else {
        let data_va = alloc_guest(ctx, size);
        if data_va == 0 {
            anyhow::bail!("guest heap exhausted for a root signature blob");
        }
        write_bytes(&mut *ctx.engine, data_va, bytes)?;
        data_va
    };
    let object = alloc_object(
        ctx,
        IFACE_D3D_BLOB,
        BLOB_SLOTS,
        ObjectPayload::Blob(crate::d3d12::BlobRecord::new(data_va, bytes.len())),
    )?;
    if object == 0 {
        if data_va != 0 {
            crate::d3d12::free_guest(ctx, data_va);
        }
        anyhow::bail!("guest heap exhausted for a root signature blob object");
    }
    Ok(object)
}

/// `ID3DBlob`'s slots 3 and 4, for the blobs this module hands out.
pub(crate) fn blob_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(ObjectPayload::Blob(blob)) = ctx.state.d3d12().payload(this) else {
        return ctx.finish(E_NOTIMPL);
    };
    let (data_va, size) = (blob.data_va(), blob.size());
    match slot {
        // 3: GetBufferPointer
        3 => ctx.finish(data_va),
        // 4: GetBufferSize
        _ => {
            let size = u64::try_from(size).context("blob size")?;
            ctx.finish(size)
        }
    }
}

/// The `IID` family the `ID3DBlob` objects this module hands out answer.
pub(crate) const BLOB_IIDS: &[[u8; 16]] = &[
    // {8BA5FB08-5195-40E2-AC58-0D989C3A0102} — IID_ID3D10Blob / IID_ID3DBlob
    [
        0x08, 0xFB, 0xA5, 0x8B, 0x95, 0x51, 0xE2, 0x40, 0xAC, 0x58, 0x0D, 0x98, 0x9C, 0x3A, 0x01,
        0x02,
    ],
];
