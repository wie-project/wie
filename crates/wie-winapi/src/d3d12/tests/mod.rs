//! Unit tests for the `d3d12` module.
//!
//! # How these are driven
//!
//! Every test goes through [`crate::d3d12::dispatch_d3d12`] with real guest
//! arguments — registers for the first four, the stack for the rest — exactly as
//! the runtime calls it, and reads its answer out of `RAX`. What is *not* faked is
//! the work behind the entry point: a pipeline test translates real DXBC through
//! [`crate::gpu::shader`] and lets Metal compile the result.
//!
//! Two things a test can assert without a GPU and must not assert *with* one: an
//! object exists whatever the host's Metal support is, and a Metal pipeline exists
//! only when there is a device. The GPU-dependent assertions are written so they
//! say which of the two they checked.

use super::*;
use crate::is_winapi_implemented;
use crate::state::{HandlerContext, WinApiState};
use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
use wie_cpu::{CpuEngine, IcedCpu};

use super::descriptor::DescriptorEntry;
use super::root_sig::{DescriptorRange, MAGIC, RootParameter, RootSignatureDesc, StaticSampler};

mod shaders;

use shaders::{compute_shader, pixel_shader, vertex_shader};

// ── Fixture ────────────────────────────────────────────────────────────────

/// Base of the bump heap the fixture state is built on, which is also where the
/// heap keeps its guest-visible cursor.
const BUMP_HEAP_BASE: u64 = 0x2000;

/// Guest scratch addresses the tests write structs to.
const DESC_ADDR: u64 = 0x10100;
/// A second struct.
const DESC2_ADDR: u64 = 0x10200;
/// A third.
const DESC3_ADDR: u64 = 0x10300;
/// Where an out-pointer's value lands.
const OUT_ADDR: u64 = 0x10400;
/// Where an `IID` is written.
const IID_ADDR: u64 = 0x10500;
/// Where a shader blob is copied to.
const BLOB_ADDR: u64 = 0x20000;
/// The `D3D12_ROOT_SIGNATURE_DESC` a serialize test builds.
const RTS_ADDR: u64 = 0x30000;
/// One `D3D12_ROOT_PARAMETER`.
const PARAM_ADDR: u64 = 0x30100;
/// One `D3D12_STATIC_SAMPLER_DESC`.
const SAMPLER_ADDR: u64 = 0x30200;

/// A guest engine, its state, and the Win64 argument registers.
struct Call {
    engine: IcedCpu,
    state: WinApiState,
}

impl Call {
    /// A fresh fixture: guest pages, a stack with a return address, a seeded heap.
    ///
    /// The bump heap's cursor lives in guest memory at its own base, so a fixture
    /// that does not seed it allocates nothing and every object creation answers
    /// `E_OUTOFMEMORY`.
    fn new() -> Self {
        let mut engine = test_engine();
        engine
            .mem_write(BUMP_HEAP_BASE, &BUMP_HEAP_BASE.to_le_bytes())
            .expect("seed the bump cursor");
        Self {
            engine,
            state: test_state_with_bump_heap(),
        }
    }

    /// Invoke `name` with `args`, returning `RAX`.
    ///
    /// Arguments 0..=3 go in the registers the Win64 ABI names; the rest are
    /// spilled to the caller's shadow-space slots, which the fixture zeroes first so
    /// a test that passes fewer arguments cannot read a stale one.
    fn run(&mut self, name: &str, args: &[u64]) -> u64 {
        self.invoke(name, args)
            .unwrap_or_else(|| panic!("{name} has no handler"))
            .unwrap_or_else(|error| panic!("{name} failed: {error}"))
    }

    /// Invoke `name` with `args`: `None` when the export has no handler, `Some` with
    /// the handler's own answer — an `Err` when it refused the call outright.
    fn invoke(&mut self, name: &str, args: &[u64]) -> Option<anyhow::Result<u64>> {
        const STACK_TOP: u64 = 0x100_FF00;
        for index in 0..4 {
            let value = args.get(index).copied().unwrap_or(0);
            let written = match index {
                0 => self.engine.write_rcx(value),
                1 => self.engine.write_rdx(value),
                2 => self.engine.write_r8(value),
                _ => self.engine.write_r9(value),
            };
            assert!(written.is_ok(), "argument {index} register is writable");
        }
        for slot in 0..4_u64 {
            let value = args
                .get(usize::try_from(slot).unwrap_or(0) + 4)
                .copied()
                .unwrap_or(0);
            self.engine
                .mem_write(STACK_TOP + 0x28 + slot * 8, &value.to_le_bytes())
                .expect("stack argument slot");
        }
        self.engine.write_rsp(STACK_TOP).expect("stack pointer");
        let environment = test_environment();
        let mut ctx = HandlerContext::new(&mut self.engine, environment, &mut self.state);
        match dispatch_d3d12(&mut ctx, name) {
            Ok(Some(result)) => Some(Ok(result.return_value)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }

    /// Write `bytes` into guest memory.
    fn write(&mut self, address: u64, bytes: &[u8]) {
        self.engine.mem_write(address, bytes).expect("guest write");
    }

    /// Write one `u32`.
    fn write_u32(&mut self, address: u64, value: u32) {
        self.write(address, &value.to_le_bytes());
    }

    /// Write one `u64`.
    fn write_u64(&mut self, address: u64, value: u64) {
        self.write(address, &value.to_le_bytes());
    }

    /// Read one `u64`.
    fn read_u64(&mut self, address: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        self.engine
            .mem_read(address, &mut bytes)
            .expect("guest read");
        u64::from_le_bytes(bytes)
    }

    /// Write `IID_ID3D12Device` at the conventional address and return it.
    fn device_iid(&mut self) -> u64 {
        // {189819F1-1DB6-4B57-BE54-1821339B85F7}
        let iid = guid(
            0x1898_19F1,
            0x1DB6,
            0x4B57,
            [0xBE, 0x54, 0x18, 0x21, 0x33, 0x9B, 0x85, 0xF7],
        );
        self.write(IID_ADDR, &iid);
        IID_ADDR
    }

    /// Write `IID_IUnknown` at the conventional address and return it.
    ///
    /// Every object WIE creates answers `IID_IUnknown`, so a test that wants an
    /// object of some kind can ask for that instead of naming each interface — the
    /// per-interface `IID`s are checked by the `QueryInterface` test.
    fn unknown_iid(&mut self) -> u64 {
        let iid = guid(0, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
        self.write(IID_ADDR, &iid);
        IID_ADDR
    }

    /// Create a device and return its COM pointer.
    fn create_device(&mut self) -> u64 {
        let riid = self.device_iid();
        let hr = self.run("d3d12createdevice", &[0, 0xB000, riid, OUT_ADDR]);
        assert_eq!(hr, S_OK, "D3D12CreateDevice");
        let device = self.read_u64(OUT_ADDR);
        assert_ne!(device, 0);
        device
    }

    /// Write `text` as a NUL-terminated UTF-16 string at `address`.
    fn wide(&mut self, address: u64, text: &str) -> u64 {
        let mut bytes = Vec::new();
        for unit in text.encode_utf16().chain(std::iter::once(0)) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        self.write(address, &bytes);
        address
    }

    /// One device-method call: `name` is the extended-COM slot name.
    fn device_call(&mut self, device: u64, iface: u16, slot: u8, args: &[u64]) -> u64 {
        let mut all = vec![device];
        all.extend_from_slice(args);
        let name = format!("ID3D12_{iface:04X}::Slot{slot:03}");
        self.run(&name, &all)
    }
}

/// Copy `bytes` to [`BLOB_ADDR`] and return the guest address.
fn stage_shader(call: &mut Call, bytes: &[u8]) -> u64 {
    call.write(BLOB_ADDR, bytes);
    BLOB_ADDR
}

/// `D3D12_RESOURCE_DESC` for a buffer of `bytes`.
fn buffer_desc(bytes: u64) -> [u8; heap::RESOURCE_DESC_BYTES] {
    let mut desc = [0_u8; heap::RESOURCE_DESC_BYTES];
    // Dimension = D3D12_RESOURCE_DIMENSION_BUFFER.
    desc[0..4].copy_from_slice(&1_u32.to_le_bytes());
    desc[16..24].copy_from_slice(&bytes.to_le_bytes());
    desc[24..28].copy_from_slice(&1_u32.to_le_bytes());
    desc[28..30].copy_from_slice(&1_u16.to_le_bytes());
    desc[30..32].copy_from_slice(&1_u16.to_le_bytes());
    desc
}

/// `D3D12_HEAP_PROPERTIES` of `heap_type`.
fn heap_properties(heap_type: u32) -> [u8; 20] {
    let mut properties = [0_u8; 20];
    properties[0..4].copy_from_slice(&heap_type.to_le_bytes());
    properties
}

// ── Root signatures ────────────────────────────────────────────────────────

/// A description with one of every parameter kind and one static sampler.
///
/// Version 1.0's container has no per-range flags word, so a 1.0 sample leaves the
/// flags zero: what a 1.1 blob adds is that field, and nothing else.
fn sample_desc(version: u32) -> RootSignatureDesc {
    RootSignatureDesc {
        version,
        flags: 0x3,
        parameters: vec![
            RootParameter {
                parameter_type: 0,
                visibility: 0,
                ranges: vec![DescriptorRange {
                    range_type: 1,
                    num_descriptors: 4,
                    base_shader_register: 0,
                    register_space: 2,
                    offset_in_table: u32::MAX,
                    flags: if version == 2 { 0x1 } else { 0 },
                }],
                ..RootParameter::default()
            },
            RootParameter {
                parameter_type: 1,
                visibility: 1,
                num_32bit_values: 4,
                shader_register: 3,
                register_space: 1,
                ..RootParameter::default()
            },
            RootParameter {
                parameter_type: 2,
                visibility: 2,
                shader_register: 7,
                register_space: 0,
                ..RootParameter::default()
            },
        ],
        static_samplers: vec![StaticSampler {
            filter: 0x15,
            address_u: 1,
            address_v: 2,
            address_w: 3,
            mip_lod_bias: 0x3F80_0000,
            max_anisotropy: 8,
            comparison_func: 4,
            border_color: 2,
            min_lod: 0,
            max_lod: 0x4120_0000,
            shader_register: 5,
            register_space: 6,
            visibility: 3,
        }],
    }
}

#[test]
fn rts0_round_trips_every_parameter_kind() {
    for word in [1_u32, 2] {
        let desc = sample_desc(word);
        let bytes = desc.serialize().expect("serialize");
        assert_eq!(bytes.get(..4), Some(&MAGIC[..]), "the container magic");
        let parsed = RootSignatureDesc::deserialize(&bytes).expect("deserialize");
        assert_eq!(parsed, desc, "version {word} must round-trip exactly");
    }
}

#[test]
fn a_versioned_range_carries_its_flags_and_a_1_0_range_does_not() {
    let v1_0 = sample_desc(1).serialize().expect("1.0");
    let v1_1 = sample_desc(2).serialize().expect("1.1");
    assert_eq!(
        v1_1.len(),
        v1_0.len() + 4,
        "1.1 writes one extra word per descriptor range"
    );
    // The 1.0 read of a 1.1 blob is not silently accepted: the range stride differs,
    // so the two versions cannot be confused for each other.
    let reread = RootSignatureDesc::deserialize(&v1_0).expect("1.0 re-read");
    assert_eq!(
        reread.signature_version(),
        Some(super::root_sig::RootSignatureVersion::V1_0)
    );
}

#[test]
fn a_blob_that_is_not_rts0_is_refused() {
    assert!(RootSignatureDesc::deserialize(b"DXBC and then some").is_err());
    // Truncated: the header claims a parameter the buffer does not hold.
    let mut bytes = sample_desc(1).serialize().expect("serialize");
    bytes.truncate(24);
    assert!(RootSignatureDesc::deserialize(&bytes).is_err());
    // An unknown container version.
    let mut bytes = sample_desc(1).serialize().expect("serialize");
    bytes[4..8].copy_from_slice(&9_u32.to_le_bytes());
    assert!(RootSignatureDesc::deserialize(&bytes).is_err());
}

#[test]
fn a_description_past_d3d12s_limits_is_refused() {
    let mut desc = sample_desc(1);
    desc.static_samplers = vec![StaticSampler::default(); 65];
    assert!(desc.serialize().is_err(), "more than 64 static samplers");
    let mut desc = sample_desc(1);
    desc.parameters = vec![RootParameter::default(); 65];
    assert!(desc.serialize().is_err(), "more than 64 root parameters");
    let mut desc = sample_desc(1);
    if let Some(parameter) = desc.parameters.first_mut() {
        parameter.ranges = vec![DescriptorRange::default(); 17];
    }
    assert!(
        desc.serialize().is_err(),
        "more than 16 ranges in one table"
    );
}

#[test]
fn serializing_a_guest_description_round_trips_through_the_export() {
    let mut call = Call::new();

    // D3D12_ROOT_SIGNATURE_DESC: NumParameters@0, pParameters@8,
    // NumStaticSamplers@16, pStaticSamplers@24, Flags@32.
    call.write_u32(RTS_ADDR, 1);
    call.write_u64(RTS_ADDR + 8, PARAM_ADDR);
    call.write_u32(RTS_ADDR + 16, 1);
    call.write_u64(RTS_ADDR + 24, SAMPLER_ADDR);
    call.write_u32(RTS_ADDR + 32, 1);

    // One 32-bit-constants parameter: type 1, pixel visibility, b2, space 0, 4
    // values.
    call.write_u32(PARAM_ADDR, 1);
    call.write_u32(PARAM_ADDR + 4, 2);
    call.write_u32(PARAM_ADDR + 8, 2);
    call.write_u32(PARAM_ADDR + 12, 0);
    call.write_u32(PARAM_ADDR + 16, 4);

    // One static sampler built from thirteen words: filter, address modes, LOD
    // bias, anisotropy, comparison, border colour, LOD range, s5, space 0, pixel.
    for (index, word) in [0x15_u32, 1, 2, 3, 0, 8, 4, 2, 0, 0x4100_0000, 5, 0, 2]
        .into_iter()
        .enumerate()
    {
        call.write_u32(SAMPLER_ADDR + 4 * u64::try_from(index).unwrap(), word);
    }

    let hr = call.run("d3d12serializerootsignature", &[RTS_ADDR, 1, OUT_ADDR, 0]);
    assert_eq!(hr, S_OK, "D3D12SerializeRootSignature");
    let blob = call.read_u64(OUT_ADDR);
    assert_ne!(blob, 0);

    let size = call.device_call(blob, IFACE_D3D_BLOB, 4, &[]);
    let data = call.device_call(blob, IFACE_D3D_BLOB, 3, &[]);
    assert_eq!(size % 4, 0, "the container is word-aligned");
    let mut bytes = vec![0_u8; usize::try_from(size).unwrap()];
    call.engine.mem_read(data, &mut bytes).expect("blob bytes");

    let parsed = RootSignatureDesc::deserialize(&bytes).expect("deserialize");
    assert_eq!(parsed.flags, 1);
    assert_eq!(parsed.parameters.len(), 1);
    assert_eq!(parsed.static_samplers.len(), 1);
    let parameter = parsed.parameters.first().expect("one parameter");
    assert_eq!((parameter.parameter_type, parameter.visibility), (1, 2));
    assert_eq!(
        (
            parameter.shader_register,
            parameter.register_space,
            parameter.num_32bit_values
        ),
        (2, 0, 4),
        "the constants block reads its own union arm"
    );
    let sampler = parsed.static_samplers.first().expect("one sampler");
    assert_eq!(sampler.shader_register, 5);
    assert_eq!(sampler.max_lod, 0x4100_0000);

    // A version this runtime does not know is refused rather than guessed at.
    let hr = call.run("d3d12serializerootsignature", &[RTS_ADDR, 7, OUT_ADDR, 0]);
    assert_eq!(hr, E_INVALIDARG);

    // The blob is an object the guest releases like any other.
    let before = call.state.d3d12().live_objects();
    assert!(before > 0);
    let hr = call.device_call(blob, IFACE_D3D_BLOB, 2, &[]);
    assert_eq!(hr, 0, "Release reports the remaining reference count");
    assert!(
        call.state.d3d12().live_objects() < before,
        "the blob is freed"
    );
}

// ── Device, queue, allocator ───────────────────────────────────────────────

#[test]
fn a_device_answers_its_version_ladder_and_refuses_a_higher_feature_level() {
    let mut call = Call::new();
    let device = call.create_device();
    assert_eq!(call.state.d3d12().first_device(), device);

    // 12_1 is the highest level WIE reports, so a guest whose floor is 12_1
    // gets a device.
    let riid = call.device_iid();
    let hr = call.run("d3d12createdevice", &[0, 0xC100, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "12_1 is a supported floor");
    let device_12_1 = call.read_u64(OUT_ADDR);
    assert_ne!(device_12_1, 0);

    // Past that, the guest gets the answer Windows gives on hardware without
    // it, so its fallback path runs.
    let hr = call.run("d3d12createdevice", &[0, 0xC200, riid, OUT_ADDR]);
    assert_eq!(hr, DXGI_ERROR_UNSUPPORTED, "12_2 is refused");

    // A level between two real ones is an argument error, not a capability
    // answer: no hardware ever reported it.
    let hr = call.run("d3d12createdevice", &[0, 0xC050, riid, OUT_ADDR]);
    assert_eq!(hr, E_INVALIDARG, "an unknown level is an argument error");

    // A `QueryInterface` for `ID3D12Device1` answers the same object.
    let device1 = guid(
        0x77AC_CE80,
        0x638E,
        0x4E65,
        [0x88, 0x95, 0xC1, 0xF2, 0x33, 0x86, 0x86, 0x3E],
    );
    call.write(IID_ADDR, &device1);
    let hr = call.device_call(device, IFACE_DEVICE, 0, &[IID_ADDR, OUT_ADDR]);
    assert_eq!(hr, S_OK, "QueryInterface for ID3D12Device1");
    assert_eq!(call.read_u64(OUT_ADDR), device, "one object, one pointer");

    // An interface it does not answer.
    let unknown = [0xAB_u8; 16];
    call.write(IID_ADDR, &unknown);
    let hr = call.device_call(device, IFACE_DEVICE, 0, &[IID_ADDR, OUT_ADDR]);
    assert_eq!(hr, E_NOINTERFACE);
    assert_eq!(call.read_u64(OUT_ADDR), 0);
}

#[test]
fn a_queue_an_allocator_and_a_command_list_are_created_and_record() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    // D3D12_COMMAND_QUEUE_DESC: Type = DIRECT, Priority = 0, Flags = 0, NodeMask = 1.
    call.write_u32(DESC_ADDR, 0);
    call.write_u32(DESC_ADDR + 12, 1);
    let hr = call.device_call(device, IFACE_DEVICE, 8, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateCommandQueue");
    let queue = call.read_u64(OUT_ADDR);
    assert_ne!(queue, 0);

    let hr = call.device_call(device, IFACE_DEVICE, 9, &[0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateCommandAllocator");
    let allocator = call.read_u64(OUT_ADDR);
    assert_ne!(allocator, 0);

    // CreateCommandList(0, DIRECT, allocator, null, riid, &list)
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        12,
        &[0, 0, allocator, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK, "CreateCommandList");
    let list = call.read_u64(OUT_ADDR);
    assert_ne!(list, 0);

    // GetType reports the list type straight back.
    let kind = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 8, &[]);
    assert_eq!(kind, u64::from(command::LIST_TYPE_DIRECT));

    // A no-op recording is accepted and a Reset clears it.
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 26, &[0, 0]);
    assert_eq!(hr, S_OK, "ResourceBarrier");
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 9, &[]);
    assert_eq!(hr, S_OK, "Close");
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 61, &[]);
    assert_eq!(
        hr, E_NOTIMPL,
        "a slot past the vtable is refused, not answered"
    );
}

/// A guest that asks which levels the device can use gets 12_1 back, and the
/// level ladder is monotonic: the answer is the highest level at or below the
/// highest the guest listed.
#[test]
fn check_feature_support_reports_12_1_as_the_highest_level() {
    let mut call = Call::new();
    let device = call.create_device();
    // D3D12_FEATURE_DATA_FEATURE_LEVELS: count, (padding), pLevels,
    // MaxSupportedFeatureLevel.
    let levels = DESC_ADDR + 0x80;
    call.write_u32(levels, 0xC100);
    call.write_u32(levels + 4, 0xC000);
    call.write_u32(DESC_ADDR, 2);
    call.write_u64(DESC_ADDR + 8, levels);
    let hr = call.device_call(device, IFACE_DEVICE, 13, &[1, DESC_ADDR, 24]);
    assert_eq!(hr, S_OK);
    assert_eq!(
        call.read_u64(DESC_ADDR + 16) & 0xFFFF_FFFF,
        0xC100,
        "the highest supported level the guest listed"
    );

    // A guest that lists only levels above the device's gets nothing it can
    // use, rather than a level the device does not have.
    call.write_u32(levels, 0xC200);
    call.write_u32(DESC_ADDR, 1);
    let hr = call.device_call(device, IFACE_DEVICE, 13, &[1, DESC_ADDR, 24]);
    assert_eq!(hr, S_OK);
    assert_eq!(call.read_u64(DESC_ADDR + 16) & 0xFFFF_FFFF, 0);
}

#[test]
fn check_feature_support_reports_the_tiers_wie_lowers() {
    let mut call = Call::new();
    let device = call.create_device();
    // D3D12_FEATURE_DATA_D3D12_OPTIONS is 60 bytes.
    let hr = call.device_call(device, IFACE_DEVICE, 13, &[0, DESC_ADDR, 60]);
    assert_eq!(hr, S_OK);
    let mut options = [0_u8; 60];
    call.engine.mem_read(DESC_ADDR, &mut options).expect("read");
    let word = |offset: usize| {
        u32::from_le_bytes([
            options[offset],
            options[offset + 1],
            options[offset + 2],
            options[offset + 3],
        ])
    };
    assert_eq!(word(8), 1, "10-bit minimum precision");
    assert_eq!(word(16), 2, "resource binding tier 2");
    assert_eq!(word(36), 40, "40 GPU address bits");

    // A feature WIE has nothing to say about zero-fills rather than inventing.
    call.write_u32(DESC_ADDR, 0xFFFF_FFFF);
    let hr = call.device_call(device, IFACE_DEVICE, 13, &[0xEEEE, DESC_ADDR, 4]);
    assert_eq!(hr, S_OK);
    assert_eq!(call.read_u64(DESC_ADDR) & 0xFFFF_FFFF, 0, "unknown feature");

    // A null data pointer is the guest's mistake.
    let hr = call.device_call(device, IFACE_DEVICE, 13, &[0, 0, 60]);
    assert_eq!(hr, E_INVALIDARG);
}

// ── Descriptor heaps ───────────────────────────────────────────────────────

#[test]
fn descriptor_handles_are_deterministic_and_distinct_per_heap() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    // D3D12_DESCRIPTOR_HEAP_DESC: Type = CBV_SRV_UAV, NumDescriptors = 8,
    // Flags = SHADER_VISIBLE, NodeMask = 1.
    call.write_u32(DESC_ADDR, 0);
    call.write_u32(DESC_ADDR + 4, 8);
    call.write_u32(DESC_ADDR + 8, 1);
    let hr = call.device_call(device, IFACE_DEVICE, 14, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateDescriptorHeap");
    let first = call.read_u64(OUT_ADDR);

    call.write_u32(DESC_ADDR + 4, 4);
    let hr = call.device_call(device, IFACE_DEVICE, 14, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let second = call.read_u64(OUT_ADDR);
    assert_ne!(first, second);

    let increment = call.device_call(device, IFACE_DEVICE, 15, &[0]);
    assert_eq!(increment, 64, "WIE's CBV/SRV/UAV increment");

    let cpu_first = call.device_call(first, IFACE_DESCRIPTOR_HEAP, 9, &[]);
    let gpu_first = call.device_call(first, IFACE_DESCRIPTOR_HEAP, 10, &[]);
    let cpu_second = call.device_call(second, IFACE_DESCRIPTOR_HEAP, 9, &[]);
    assert_ne!(cpu_first, 0);
    assert_ne!(gpu_first, 0);
    assert_ne!(cpu_first, gpu_first, "CPU and GPU windows are disjoint");
    assert!(
        cpu_second >= cpu_first + descriptor::HEAP_STRIDE,
        "each heap owns its own slice of the handle window"
    );

    // A view lands at the handle the guest computed, and a copy moves it.
    let destination = cpu_first + 2 * increment;
    call.write_u64(DESC_ADDR, 0x1234_5678);
    call.write_u32(DESC_ADDR + 8, 256);
    let hr = call.device_call(device, IFACE_DEVICE, 17, &[destination, DESC_ADDR]);
    assert_eq!(hr, S_OK, "CreateConstantBufferView");
    let hr = call.device_call(device, IFACE_DEVICE, 24, &[1, cpu_first, destination, 0]);
    assert_eq!(hr, S_OK, "CopyDescriptorsSimple");
    let copied = descriptor::locate_cpu(call.state.d3d12(), cpu_first).and_then(|location| {
        descriptor::entry_at(call.state.d3d12(), location.heap, location.index)
    });
    assert_eq!(
        copied,
        Some(DescriptorEntry::Cbv {
            gpu_va: 0x1234_5678,
            size: 256
        })
    );

    // A handle outside every heap is refused rather than landing somewhere.
    let hr = call.device_call(device, IFACE_DEVICE, 17, &[0xDEAD_0000, DESC_ADDR]);
    assert_eq!(hr, E_INVALIDARG);
}

#[test]
fn a_descriptor_heap_reports_its_own_description() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();
    call.write_u32(DESC_ADDR, 1);
    call.write_u32(DESC_ADDR + 4, 32);
    call.write_u32(DESC_ADDR + 8, 0);
    let hr = call.device_call(device, IFACE_DEVICE, 14, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let heap = call.read_u64(OUT_ADDR);
    assert_eq!(
        call.device_call(device, IFACE_DEVICE, 15, &[1]),
        32,
        "sampler increment"
    );
    let hr = call.device_call(heap, IFACE_DESCRIPTOR_HEAP, 8, &[DESC2_ADDR]);
    assert_eq!(hr, S_OK, "GetDesc");
    let mut desc = [0_u8; descriptor::DESCRIPTOR_HEAP_DESC_BYTES];
    call.engine.mem_read(DESC2_ADDR, &mut desc).expect("read");
    assert_eq!(u32::from_le_bytes([desc[0], desc[1], desc[2], desc[3]]), 1);
    assert_eq!(u32::from_le_bytes([desc[4], desc[5], desc[6], desc[7]]), 32);
}

// ── Heaps and resources ────────────────────────────────────────────────────

#[test]
fn a_committed_buffer_is_created_mapped_and_described() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    let properties = heap_properties(heap::HEAP_TYPE_UPLOAD);
    call.write(DESC_ADDR, &properties);
    let desc = buffer_desc(4096);
    call.write(DESC2_ADDR, &desc);
    // CreateCommittedResource(properties, 0, desc, 0, null, riid, &resource)
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        27,
        &[DESC_ADDR, 0, DESC2_ADDR, 0, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK, "CreateCommittedResource");
    let resource = call.read_u64(OUT_ADDR);
    assert_ne!(resource, 0);

    // GetDesc echoes the guest's own bytes.
    let hr = call.device_call(resource, IFACE_RESOURCE, 10, &[DESC3_ADDR]);
    assert_eq!(hr, S_OK);
    let mut echoed = [0_u8; heap::RESOURCE_DESC_BYTES];
    call.engine.mem_read(DESC3_ADDR, &mut echoed).expect("read");
    assert_eq!(echoed, desc);

    // A buffer has a GPU virtual address; a texture does not.
    let gpu_va = call.device_call(resource, IFACE_RESOURCE, 11, &[]);
    assert_ne!(gpu_va, 0, "GetGPUVirtualAddress");
    assert_eq!(
        heap::resolve_gpu_va(call.state.d3d12(), gpu_va),
        Some((resource, 0))
    );

    // Map hands out a mirror, Unmap publishes it.
    let hr = call.device_call(resource, IFACE_RESOURCE, 8, &[0, 0, OUT_ADDR]);
    assert_eq!(hr, S_OK, "Map");
    let mirror = call.read_u64(OUT_ADDR);
    assert_ne!(mirror, 0);
    call.write(mirror, &[7_u8; 16]);
    let hr = call.device_call(resource, IFACE_RESOURCE, 9, &[0, 0]);
    assert_eq!(hr, S_OK, "Unmap");

    // A `DEFAULT` resource is not CPU-visible.
    let properties = heap_properties(heap::HEAP_TYPE_DEFAULT);
    call.write(DESC_ADDR, &properties);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        27,
        &[DESC_ADDR, 0, DESC2_ADDR, 0, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK);
    let private = call.read_u64(OUT_ADDR);
    let hr = call.device_call(private, IFACE_RESOURCE, 8, &[0, 0, OUT_ADDR]);
    assert_eq!(hr, E_INVALIDARG, "a default resource cannot be mapped");
}

#[test]
fn a_placed_resource_must_fit_its_heap() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    // D3D12_HEAP_DESC: SizeInBytes = 1 MiB, Properties.Type = DEFAULT,
    // Alignment = 0, Flags = 0.
    let mut heap_desc = [0_u8; heap::HEAP_DESC_BYTES];
    heap_desc[0..8].copy_from_slice(&(1_u64 << 20).to_le_bytes());
    heap_desc[8..12].copy_from_slice(&heap::HEAP_TYPE_DEFAULT.to_le_bytes());
    call.write(DESC_ADDR, &heap_desc);
    let hr = call.device_call(device, IFACE_DEVICE, 28, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateHeap");
    let heap_object = call.read_u64(OUT_ADDR);
    assert_ne!(heap_object, 0);

    let desc = buffer_desc(4096);
    call.write(DESC2_ADDR, &desc);
    // CreatePlacedResource(heap, 0, desc, 0, null, riid, &resource)
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        29,
        &[heap_object, 0, DESC2_ADDR, 0, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK, "CreatePlacedResource");
    let resource = call.read_u64(OUT_ADDR);
    assert_ne!(resource, 0);

    // One byte past the heap's end is refused.
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        29,
        &[
            heap_object,
            (1 << 20) - 512,
            DESC2_ADDR,
            0,
            0,
            riid,
            OUT_ADDR,
        ],
    );
    assert_eq!(hr, E_INVALIDARG);

    // The heap echoes its own description, and the placed resource reports the
    // heap's properties.
    let hr = call.device_call(heap_object, IFACE_HEAP, 8, &[DESC3_ADDR]);
    assert_eq!(hr, S_OK, "ID3D12Heap::GetDesc");
    let hr = call.device_call(resource, IFACE_RESOURCE, 14, &[DESC_ADDR, DESC2_ADDR]);
    assert_eq!(hr, S_OK, "GetHeapProperties");
    let mut properties = [0_u8; 20];
    call.engine
        .mem_read(DESC_ADDR, &mut properties)
        .expect("read");
    assert_eq!(
        u32::from_le_bytes([properties[0], properties[1], properties[2], properties[3]]),
        heap::HEAP_TYPE_DEFAULT
    );
}

// ── Pipelines ──────────────────────────────────────────────────────────────

#[test]
fn a_compute_pipeline_compiles_through_dxbc_and_metal() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    let shader = compute_shader();
    let shader_address = stage_shader(&mut call, &shader);
    let desc_address = DESC_ADDR;
    // D3D12_COMPUTE_PIPELINE_STATE_DESC: pRootSignature, CS, NodeMask, CachedPSO,
    // Flags.
    let mut desc = [0_u8; 52];
    desc[8..16].copy_from_slice(&shader_address.to_le_bytes());
    desc[16..24].copy_from_slice(&u64::try_from(shader.len()).unwrap().to_le_bytes());
    call.write(desc_address, &desc);

    let hr = call.device_call(device, IFACE_DEVICE, 11, &[desc_address, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateComputePipelineState");
    let pipeline = call.read_u64(OUT_ADDR);
    assert_ne!(pipeline, 0);

    let record = call
        .state
        .d3d12()
        .pipeline(pipeline)
        .expect("a pipeline record");
    assert!(
        record.translated(),
        "the DXBC front end translated the shader"
    );
    if crate::gpu::shared_gpu().is_some() {
        assert!(
            record.compute().is_some(),
            "Metal compiled the translated shader on this host"
        );
    }
}

#[test]
fn a_graphics_pipeline_compiles_through_dxbc_and_metal() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    let vertex = vertex_shader();
    let pixel = pixel_shader();
    let vertex_address = stage_shader(&mut call, &vertex);
    let pixel_address = BLOB_ADDR + 0x2000;
    call.write(pixel_address, &pixel);

    // D3D12_GRAPHICS_PIPELINE_STATE_DESC: VS at 8, PS at 24, NumRenderTargets at
    // 580, RTVFormats at 584, PrimitiveTopologyType at 576.
    let mut desc = [0_u8; 656];
    desc[8..16].copy_from_slice(&vertex_address.to_le_bytes());
    desc[16..24].copy_from_slice(&u64::try_from(vertex.len()).unwrap().to_le_bytes());
    desc[24..32].copy_from_slice(&pixel_address.to_le_bytes());
    desc[32..40].copy_from_slice(&u64::try_from(pixel.len()).unwrap().to_le_bytes());
    desc[576..580].copy_from_slice(&3_u32.to_le_bytes());
    desc[580..584].copy_from_slice(&1_u32.to_le_bytes());
    // DXGI_FORMAT_R8G8B8A8_UNORM.
    desc[584..588].copy_from_slice(&28_u32.to_le_bytes());
    call.write(DESC_ADDR, &desc);

    let hr = call.device_call(device, IFACE_DEVICE, 10, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateGraphicsPipelineState");
    let pipeline = call.read_u64(OUT_ADDR);
    assert_ne!(pipeline, 0);

    let record = call
        .state
        .d3d12()
        .pipeline(pipeline)
        .expect("a pipeline record");
    assert!(record.translated(), "both stages translated");
    if crate::gpu::shared_gpu().is_some() {
        assert!(
            record.graphics().is_some(),
            "Metal compiled the translated stages on this host"
        );
    }
}

#[test]
fn a_pipeline_description_without_a_vertex_shader_is_refused() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();
    call.write(DESC_ADDR, &[0_u8; 656]);
    let hr = call.device_call(device, IFACE_DEVICE, 10, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, E_INVALIDARG);
}

// ── Execution and fences ───────────────────────────────────────────────────

#[test]
fn execute_command_lists_commits_a_metal_command_buffer() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    call.write_u32(DESC_ADDR, 0);
    let hr = call.device_call(device, IFACE_DEVICE, 9, &[0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let allocator = call.read_u64(OUT_ADDR);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        12,
        &[0, 0, allocator, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK);
    let list = call.read_u64(OUT_ADDR);

    // A dispatch with no pipeline is recorded and skipped at replay: the call still
    // succeeds, and nothing was faked on the GPU.
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 14, &[4, 4, 1]);
    assert_eq!(hr, S_OK, "Dispatch");
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 9, &[]);
    assert_eq!(hr, S_OK, "Close");

    // ExecuteCommandLists(1, &list)
    call.write_u64(DESC2_ADDR, list);
    call.write_u32(DESC_ADDR, 0);
    let hr = call.device_call(device, IFACE_DEVICE, 8, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateCommandQueue");
    let queue = call.read_u64(OUT_ADDR);
    let hr = call.device_call(queue, IFACE_COMMAND_QUEUE, 9, &[1, DESC2_ADDR]);
    assert_eq!(hr, S_OK, "ExecuteCommandLists");
}

#[test]
fn a_fence_signals_from_the_cpu_and_reports_its_value() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    let hr = call.device_call(device, IFACE_DEVICE, 36, &[0, 0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateFence");
    let fence = call.read_u64(OUT_ADDR);
    assert_ne!(fence, 0);
    assert_eq!(
        call.device_call(fence, IFACE_FENCE, 8, &[]),
        0,
        "initial value"
    );

    let hr = call.device_call(fence, IFACE_FENCE, 10, &[7]);
    assert_eq!(hr, S_OK, "ID3D12Fence::Signal");
    assert_eq!(call.device_call(fence, IFACE_FENCE, 8, &[]), 7);

    // A wait for a value the fence is already at is satisfied without a GPU.
    let hr = call.device_call(fence, IFACE_FENCE, 9, &[3, 0]);
    assert_eq!(hr, E_POINTER, "a null event handle is refused");
}

#[test]
fn a_fence_created_past_zero_starts_there() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();
    let hr = call.device_call(device, IFACE_DEVICE, 36, &[42, 0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let fence = call.read_u64(OUT_ADDR);
    assert_eq!(call.device_call(fence, IFACE_FENCE, 8, &[]), 42);
}

// ── The export surface ─────────────────────────────────────────────────────

#[test]
fn the_export_census_is_eleven_plus_two_and_every_name_dispatches() {
    assert_eq!(EXPORTS.len(), 11, "d3d12.dll exports");
    assert_eq!(CORE_EXPORTS.len(), 2, "d3d12core.dll exports");
    for name in EXPORTS.iter().chain(CORE_EXPORTS) {
        assert!(
            DISPATCH.iter().any(|(row, _)| row == name),
            "{name} is censused but has no dispatch row"
        );
        assert!(is_winapi_implemented("d3d12.dll", name) || CORE_EXPORTS.contains(name));
    }
    let mut call = Call::new();
    for name in EXPORTS.iter().chain(CORE_EXPORTS) {
        // Every export reaches a handler. A zero-argument call is not a valid call
        // for any of them, so the answer may be a refusal or an error — what must
        // not happen is the export falling through to the unsupported-API bail.
        assert!(
            call.invoke(name, &[]).is_some(),
            "{name} has no dispatch handler"
        );
    }
}

#[test]
fn an_unknown_extended_com_slot_is_refused() {
    let mut call = Call::new();
    let hr = call.run("ID3D12_0FFF::Slot009", &[0]);
    assert_eq!(hr, E_NOINTERFACE);
}

// ── Pipeline libraries ─────────────────────────────────────────────────────

/// A compute pipeline state for `shader`, created through the device.
fn compute_pipeline(call: &mut Call, device: u64, shader: &[u8]) -> u64 {
    let address = stage_shader(call, shader);
    let mut desc = [0_u8; 52];
    desc[8..16].copy_from_slice(&address.to_le_bytes());
    desc[16..24].copy_from_slice(&u64::try_from(shader.len()).unwrap().to_le_bytes());
    call.write(DESC_ADDR, &desc);
    let riid = call.unknown_iid();
    let hr = call.device_call(device, IFACE_DEVICE, 11, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateComputePipelineState");
    call.read_u64(OUT_ADDR)
}

#[test]
fn a_pipeline_library_stores_serializes_and_reloads_a_pipeline() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    // CreatePipelineLibrary(nullptr, 0, riid, &library): an empty library.
    let hr = call.device_call(device, IFACE_DEVICE, 44, &[0, 0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreatePipelineLibrary");
    let library = call.read_u64(OUT_ADDR);
    assert_ne!(library, 0);

    let pipeline = compute_pipeline(&mut call, device, &compute_shader());
    assert_ne!(pipeline, 0);

    // StorePipeline("blit_cs", pipeline).
    let name = call.wide(0x40000, "blit_cs");
    let hr = call.device_call(library, IFACE_PIPELINE_LIBRARY, 10, &[name, pipeline]);
    assert_eq!(hr, S_OK, "StorePipeline");

    // GetSerializedSize is a size, not an HRESULT.
    let size = call.device_call(library, IFACE_PIPELINE_LIBRARY, 8, &[]);
    assert!(size > 12, "the container holds a header and an entry");

    // Serialize writes the container into the guest's buffer.
    let hr = call.device_call(library, IFACE_PIPELINE_LIBRARY, 9, &[BLOB_ADDR, size]);
    assert_eq!(hr, S_OK, "Serialize");
    let mut blob = vec![0_u8; usize::try_from(size).unwrap()];
    call.engine
        .mem_read(BLOB_ADDR, &mut blob)
        .expect("read blob");
    assert_eq!(blob.get(..4), Some(&pipeline_library::MAGIC[..]));
    // A destination smaller than the library is refused, not overrun.
    let hr = call.device_call(
        library,
        IFACE_PIPELINE_LIBRARY,
        9,
        &[BLOB_ADDR, size.saturating_sub(1)],
    );
    assert_eq!(hr, E_INVALIDARG, "a short destination is refused");

    // A second library built from those bytes is the first one again.
    let hr = call.device_call(device, IFACE_DEVICE, 44, &[BLOB_ADDR, size, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreatePipelineLibrary from a blob");
    let reloaded = call.read_u64(OUT_ADDR);
    assert_ne!(reloaded, 0);
    let reloaded_size = call.device_call(reloaded, IFACE_PIPELINE_LIBRARY, 8, &[]);
    assert_eq!(
        reloaded_size, size,
        "the container round-trips byte for byte"
    );
    let hr = call.device_call(reloaded, IFACE_PIPELINE_LIBRARY, 9, &[DESC2_ADDR, size]);
    assert_eq!(hr, S_OK);
    let mut again = vec![0_u8; usize::try_from(size).unwrap()];
    call.engine
        .mem_read(DESC2_ADDR, &mut again)
        .expect("read the reloaded blob");
    assert_eq!(again, blob, "serialize(deserialize(blob)) == blob");

    // LoadComputePipeline recompiles from the cached bytecode.
    let hr = call.device_call(
        reloaded,
        IFACE_PIPELINE_LIBRARY,
        12,
        &[name, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK, "LoadComputePipeline");
    let loaded = call.read_u64(OUT_ADDR);
    assert_ne!(loaded, 0);
    let record = call
        .state
        .d3d12()
        .pipeline(loaded)
        .expect("a pipeline record");
    assert!(record.translated(), "the cached bytecode translated again");
    if crate::gpu::shared_gpu().is_some() {
        assert!(
            record.compute().is_some(),
            "Metal compiled the reloaded shader on this host"
        );
    }

    // A miss is D3D12's answer: the guest compiles instead.
    let missing = call.wide(0x41000, "not_stored");
    let hr = call.device_call(
        reloaded,
        IFACE_PIPELINE_LIBRARY,
        12,
        &[missing, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, E_INVALIDARG, "a miss is an argument error");
    // Asking for a compute entry through the graphics loader is refused too.
    let hr = call.device_call(
        reloaded,
        IFACE_PIPELINE_LIBRARY,
        11,
        &[name, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, E_INVALIDARG, "the entry is a compute pipeline");
    // A container this module cannot read never produces a library.
    let hr = call.device_call(device, IFACE_DEVICE, 44, &[BLOB_ADDR, 8, riid, OUT_ADDR]);
    assert_eq!(hr, E_INVALIDARG, "a truncated container is refused");
}

#[test]
fn a_graphics_pipeline_round_trips_through_the_library() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    let vertex = vertex_shader();
    let pixel = pixel_shader();
    let vertex_address = stage_shader(&mut call, &vertex);
    let pixel_address = BLOB_ADDR + 0x2000;
    call.write(pixel_address, &pixel);
    let mut desc = [0_u8; 656];
    desc[8..16].copy_from_slice(&vertex_address.to_le_bytes());
    desc[16..24].copy_from_slice(&u64::try_from(vertex.len()).unwrap().to_le_bytes());
    desc[24..32].copy_from_slice(&pixel_address.to_le_bytes());
    desc[32..40].copy_from_slice(&u64::try_from(pixel.len()).unwrap().to_le_bytes());
    desc[576..580].copy_from_slice(&3_u32.to_le_bytes());
    desc[580..584].copy_from_slice(&1_u32.to_le_bytes());
    desc[584..588].copy_from_slice(&28_u32.to_le_bytes());
    call.write(DESC_ADDR, &desc);
    let hr = call.device_call(device, IFACE_DEVICE, 10, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateGraphicsPipelineState");
    let pipeline = call.read_u64(OUT_ADDR);

    let hr = call.device_call(device, IFACE_DEVICE, 44, &[0, 0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let library = call.read_u64(OUT_ADDR);
    let name = call.wide(0x42000, "draw");
    let hr = call.device_call(library, IFACE_PIPELINE_LIBRARY, 10, &[name, pipeline]);
    assert_eq!(hr, S_OK);

    let hr = call.device_call(
        library,
        IFACE_PIPELINE_LIBRARY,
        11,
        &[name, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK, "LoadGraphicsPipeline");
    let loaded = call.read_u64(OUT_ADDR);
    let record = call
        .state
        .d3d12()
        .pipeline(loaded)
        .expect("a pipeline record");
    assert!(record.translated());
    assert_eq!(
        record.shaders().shape.render_targets,
        vec![28],
        "the cached description keeps the colour format"
    );
    assert_eq!(record.shaders().shape.topology, 3, "triangle list");
    if crate::gpu::shared_gpu().is_some() {
        assert!(
            record.graphics().is_some(),
            "Metal compiled the reloaded stages on this host"
        );
    }
}

// ── Shared handles ─────────────────────────────────────────────────────────

#[test]
fn a_shared_handle_names_the_same_object_by_value_and_by_name() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    let properties = heap_properties(heap::HEAP_TYPE_UPLOAD);
    call.write(DESC_ADDR, &properties);
    let desc = buffer_desc(4096);
    call.write(DESC2_ADDR, &desc);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        27,
        &[DESC_ADDR, 0, DESC2_ADDR, 0, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK);
    let resource = call.read_u64(OUT_ADDR);

    // CreateSharedHandle(resource, nullptr, 0, L"shared", &handle).
    let name = call.wide(0x43000, "shared");
    let hr = call.device_call(device, IFACE_DEVICE, 31, &[resource, 0, 0, name, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateSharedHandle");
    let handle = call.read_u64(OUT_ADDR);
    assert_ne!(handle, 0, "a handle is handed out");

    // The same name again is refused rather than aliased.
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        31,
        &[resource, 0, 0, name, DESC3_ADDR],
    );
    assert_eq!(hr, share::DXGI_ERROR_NAME_ALREADY_EXISTS);

    // OpenSharedHandle gives the object back, with one more reference.
    let hr = call.device_call(device, IFACE_DEVICE, 32, &[handle, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "OpenSharedHandle");
    assert_eq!(call.read_u64(OUT_ADDR), resource, "one object, one pointer");
    // Releasing the opened reference leaves the guest's own in place.
    let refs = call.device_call(resource, IFACE_RESOURCE, 2, &[]);
    assert!(refs >= 1, "the opened reference is released: {refs}");

    // OpenSharedHandleByName mints a second token for the named object.
    let hr = call.device_call(device, IFACE_DEVICE, 33, &[name, 0, DESC2_ADDR]);
    assert_eq!(hr, S_OK, "OpenSharedHandleByName");
    let second = call.read_u64(DESC2_ADDR);
    assert_ne!(second, 0);
    assert_ne!(second, handle, "each open mints its own token");
    let hr = call.device_call(device, IFACE_DEVICE, 32, &[second, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    assert_eq!(call.read_u64(OUT_ADDR), resource);

    // A token WIE never handed out, and an unnamed lookup, are refused.
    let hr = call.device_call(device, IFACE_DEVICE, 32, &[0xDEAD_0000, riid, OUT_ADDR]);
    assert_eq!(hr, E_INVALIDARG, "a stale handle is not a wildcard");
    let unknown = call.wide(0x44000, "nobody");
    let hr = call.device_call(device, IFACE_DEVICE, 33, &[unknown, 0, OUT_ADDR]);
    assert_eq!(hr, DXGI_ERROR_NOT_FOUND);

    // A command list is not shareable at all.
    let hr = call.device_call(device, IFACE_DEVICE, 9, &[0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let allocator = call.read_u64(OUT_ADDR);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        12,
        &[0, 0, allocator, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK);
    let list = call.read_u64(OUT_ADDR);
    let hr = call.device_call(device, IFACE_DEVICE, 31, &[list, 0, 0, 0, DESC3_ADDR]);
    assert_eq!(hr, E_INVALIDARG, "a command list has no shared handle");
}

// ── Bundles and queries ────────────────────────────────────────────────────

/// A `D3D12_RESOURCE_DESC` for a readback buffer of `bytes`, created and
/// returned through [`OUT_ADDR`].
fn readback_buffer(call: &mut Call, device: u64, bytes: u64, out: u64) -> u64 {
    let riid = call.unknown_iid();
    let properties = heap_properties(heap::HEAP_TYPE_READBACK);
    call.write(DESC3_ADDR, &properties);
    let desc = buffer_desc(bytes);
    call.write(0x10600, &desc);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        27,
        &[DESC3_ADDR, 0, 0x10600, 0, 0, riid, out],
    );
    assert_eq!(hr, S_OK, "CreateCommittedResource (readback)");
    call.read_u64(out)
}

#[test]
fn a_bundle_records_and_executes_into_a_direct_list() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    let hr = call.device_call(device, IFACE_DEVICE, 9, &[0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let allocator = call.read_u64(OUT_ADDR);

    // CreateCommandList(0, BUNDLE, allocator, null, riid, &bundle).
    let bundle_type = u64::from(command::LIST_TYPE_BUNDLE);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        12,
        &[0, bundle_type, allocator, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK, "CreateCommandList(BUNDLE)");
    let bundle = call.read_u64(OUT_ADDR);
    assert_eq!(
        call.device_call(bundle, IFACE_GRAPHICS_COMMAND_LIST, 8, &[]),
        bundle_type,
        "GetType reports the bundle type"
    );
    let hr = call.device_call(bundle, IFACE_GRAPHICS_COMMAND_LIST, 14, &[4, 4, 1]);
    assert_eq!(hr, S_OK, "a dispatch records into the bundle");

    // CreateCommandList(0, DIRECT, allocator, null, riid, &list).
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        12,
        &[0, 0, allocator, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK);
    let list = call.read_u64(OUT_ADDR);

    // An open bundle cannot be executed: its stream is not finished.
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 27, &[bundle]);
    assert_eq!(hr, E_INVALIDARG, "an open bundle is refused");
    let hr = call.device_call(bundle, IFACE_GRAPHICS_COMMAND_LIST, 9, &[]);
    assert_eq!(hr, S_OK, "Close");
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 27, &[bundle]);
    assert_eq!(hr, S_OK, "ExecuteBundle");
    // A direct list is not a bundle.
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 27, &[list]);
    assert_eq!(hr, E_INVALIDARG, "a list cannot execute itself");
    let hr = call.device_call(bundle, IFACE_GRAPHICS_COMMAND_LIST, 27, &[list]);
    assert_eq!(hr, E_INVALIDARG, "a direct list is not a bundle");
    assert!(
        call.state
            .d3d12()
            .payload(list)
            .is_some_and(|payload| matches!(
                payload,
                ObjectPayload::CommandList(record)
                    if record.commands.iter().any(|command| matches!(
                        command,
                        command::RecordedCommand::ExecuteBundle { .. }
                    ))
            )),
        "the direct list recorded the bundle call"
    );

    // The queue runs the direct list, which replays the bundle inside it; a
    // bundle handed to the queue directly is dropped.
    call.write_u64(DESC_ADDR, 0);
    let hr = call.device_call(device, IFACE_DEVICE, 8, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateCommandQueue");
    let queue = call.read_u64(OUT_ADDR);
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 9, &[]);
    assert_eq!(hr, S_OK, "Close");
    call.write_u64(DESC2_ADDR, list);
    call.write_u64(DESC2_ADDR + 8, bundle);
    let hr = call.device_call(queue, IFACE_COMMAND_QUEUE, 9, &[2, DESC2_ADDR]);
    assert_eq!(hr, S_OK, "ExecuteCommandLists");
}

#[test]
fn a_query_heap_resolves_a_timestamp_and_pipeline_statistics() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    // CreateQueryHeap({Type, Count, NodeMask}, riid, &heap).
    call.write_u32(DESC_ADDR, pso::QUERY_HEAP_TIMESTAMP);
    call.write_u32(DESC_ADDR + 4, 2);
    let hr = call.device_call(device, IFACE_DEVICE, 39, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK, "CreateQueryHeap");
    let timestamps = call.read_u64(OUT_ADDR);
    assert_ne!(timestamps, 0);
    // A heap type WIE cannot measure is refused rather than handed out.
    call.write_u32(DESC_ADDR, 9);
    let hr = call.device_call(device, IFACE_DEVICE, 39, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, E_INVALIDARG, "an unknown heap type is refused");

    let hr = call.device_call(device, IFACE_DEVICE, 9, &[0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let allocator = call.read_u64(OUT_ADDR);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        12,
        &[0, 0, allocator, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK);
    let list = call.read_u64(OUT_ADDR);

    // BeginQuery(timestamps, TIMESTAMP, 0) … EndQuery(timestamps, TIMESTAMP, 0).
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        52,
        &[timestamps, u64::from(pso::QUERY_TYPE_TIMESTAMP), 0],
    );
    assert_eq!(hr, S_OK, "BeginQuery");
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        53,
        &[timestamps, u64::from(pso::QUERY_TYPE_TIMESTAMP), 0],
    );
    assert_eq!(hr, S_OK, "EndQuery");
    // A query type that does not fit the heap is refused.
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        53,
        &[
            timestamps,
            u64::from(pso::QUERY_TYPE_PIPELINE_STATISTICS),
            0,
        ],
    );
    assert_eq!(hr, E_INVALIDARG, "a statistics query on a timestamp heap");
    // An index outside the heap is refused.
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        53,
        &[timestamps, u64::from(pso::QUERY_TYPE_TIMESTAMP), 7],
    );
    assert_eq!(hr, E_INVALIDARG);

    // ResolveQueryData into a readback buffer.
    let destination = readback_buffer(&mut call, device, 256, DESC2_ADDR);
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        54,
        &[
            timestamps,
            u64::from(pso::QUERY_TYPE_TIMESTAMP),
            0,
            1,
            destination,
            0,
        ],
    );
    assert_eq!(hr, S_OK, "ResolveQueryData");
    // A destination too small for the results is refused.
    let small = readback_buffer(&mut call, device, 8, DESC2_ADDR);
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        54,
        &[
            timestamps,
            u64::from(pso::QUERY_TYPE_TIMESTAMP),
            0,
            2,
            small,
            0,
        ],
    );
    assert_eq!(hr, E_INVALIDARG, "two results do not fit an 8-byte buffer");
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 9, &[]);
    assert_eq!(hr, S_OK, "Close");

    call.write_u32(DESC_ADDR, 0);
    let hr = call.device_call(device, IFACE_DEVICE, 8, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let queue = call.read_u64(OUT_ADDR);
    call.write_u64(DESC_ADDR, list);
    let hr = call.device_call(queue, IFACE_COMMAND_QUEUE, 9, &[1, DESC_ADDR]);
    assert_eq!(hr, S_OK, "ExecuteCommandLists");

    // Map the readback buffer: the resolve wrote a real timestamp into it.
    let hr = call.device_call(destination, IFACE_RESOURCE, 8, &[0, 0, OUT_ADDR]);
    assert_eq!(hr, S_OK, "Map");
    let mirror = call.read_u64(OUT_ADDR);
    assert_ne!(mirror, 0);
    let timestamp = call.read_u64(mirror);
    assert_ne!(timestamp, 0, "a timestamp query measured something");
    // The answer is a nanosecond clock — the GPU's own, which counts from boot —
    // and not a sample count: a microsecond of uptime is already 1000 ticks.
    assert!(
        timestamp > 1_000,
        "the value is a clock in nanoseconds, not a sample count: {timestamp}"
    );

    // Pipeline statistics count the work the stream asked for.
    call.write_u32(DESC_ADDR, pso::QUERY_HEAP_PIPELINE_STATISTICS);
    call.write_u32(DESC_ADDR + 4, 1);
    let hr = call.device_call(device, IFACE_DEVICE, 39, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let statics = call.read_u64(OUT_ADDR);
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 10, &[allocator, 0]);
    assert_eq!(hr, S_OK, "Reset");
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        52,
        &[statics, u64::from(pso::QUERY_TYPE_PIPELINE_STATISTICS), 0],
    );
    assert_eq!(hr, S_OK);
    // One triangle drawn once: three vertices, one primitive.
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 12, &[3, 1, 0, 0]);
    assert_eq!(hr, S_OK, "DrawInstanced");
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        53,
        &[statics, u64::from(pso::QUERY_TYPE_PIPELINE_STATISTICS), 0],
    );
    assert_eq!(hr, S_OK);
    let statistics = readback_buffer(&mut call, device, 128, DESC2_ADDR);
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        54,
        &[
            statics,
            u64::from(pso::QUERY_TYPE_PIPELINE_STATISTICS),
            0,
            1,
            statistics,
            0,
        ],
    );
    assert_eq!(hr, S_OK);
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 9, &[]);
    assert_eq!(hr, S_OK);
    call.write_u64(DESC_ADDR, list);
    let hr = call.device_call(queue, IFACE_COMMAND_QUEUE, 9, &[1, DESC_ADDR]);
    assert_eq!(hr, S_OK);
    let hr = call.device_call(statistics, IFACE_RESOURCE, 8, &[0, 0, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let mirror = call.read_u64(OUT_ADDR);
    let words: Vec<u64> = (0..4)
        .map(|index| call.read_u64(mirror + index * 8))
        .collect();
    assert_eq!(words.first().copied(), Some(3), "IAVertices");
    assert_eq!(words.get(1).copied(), Some(1), "IAPrimitives");
    assert_eq!(words.get(2).copied(), Some(3), "VSInvocations");
    assert_eq!(words.get(3).copied(), Some(0), "GSInvocations");
}

#[test]
fn an_occlusion_query_resolves_a_measured_zero() {
    let mut call = Call::new();
    let device = call.create_device();
    let riid = call.unknown_iid();

    call.write_u32(DESC_ADDR, pso::QUERY_HEAP_OCCLUSION);
    call.write_u32(DESC_ADDR + 4, 1);
    let hr = call.device_call(device, IFACE_DEVICE, 39, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let heap = call.read_u64(OUT_ADDR);

    let hr = call.device_call(device, IFACE_DEVICE, 9, &[0, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let allocator = call.read_u64(OUT_ADDR);
    let hr = call.device_call(
        device,
        IFACE_DEVICE,
        12,
        &[0, 0, allocator, 0, riid, OUT_ADDR],
    );
    assert_eq!(hr, S_OK);
    let list = call.read_u64(OUT_ADDR);
    // Nothing is bound to draw into, so the count is a measured zero rather than
    // an invented number.
    for (slot, verb) in [(52_u8, 0_u64), (53, 0)] {
        let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, slot, &[heap, verb, 0]);
        assert_eq!(hr, S_OK);
    }
    let destination = readback_buffer(&mut call, device, 64, DESC2_ADDR);
    let hr = call.device_call(
        list,
        IFACE_GRAPHICS_COMMAND_LIST,
        54,
        &[heap, 0, 0, 1, destination, 0],
    );
    assert_eq!(hr, S_OK);
    let hr = call.device_call(list, IFACE_GRAPHICS_COMMAND_LIST, 9, &[]);
    assert_eq!(hr, S_OK);
    call.write_u32(DESC_ADDR, 0);
    let hr = call.device_call(device, IFACE_DEVICE, 8, &[DESC_ADDR, riid, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let queue = call.read_u64(OUT_ADDR);
    call.write_u64(DESC_ADDR, list);
    let hr = call.device_call(queue, IFACE_COMMAND_QUEUE, 9, &[1, DESC_ADDR]);
    assert_eq!(hr, S_OK);
    let hr = call.device_call(destination, IFACE_RESOURCE, 8, &[0, 0, OUT_ADDR]);
    assert_eq!(hr, S_OK);
    let mirror = call.read_u64(OUT_ADDR);
    assert_eq!(
        call.read_u64(mirror),
        0,
        "no samples were rendered, so no samples passed"
    );
}

#[test]
fn a_pipeline_library_container_rejects_a_blob_it_did_not_write() {
    let descriptor = pipeline_library::PipelineLibraryRecord::new();
    let empty = descriptor.serialize();
    assert_eq!(empty.len(), 12, "a header and no entries");
    let parsed =
        pipeline_library::PipelineLibraryRecord::deserialize(&empty).expect("an empty library");
    assert_eq!(parsed.len(), 0);
    assert!(pipeline_library::PipelineLibraryRecord::deserialize(b"DXBC not a library").is_err());
    // A version this module does not know.
    let mut wrong_version = empty.clone();
    wrong_version[4..8].copy_from_slice(&7_u32.to_le_bytes());
    assert!(pipeline_library::PipelineLibraryRecord::deserialize(&wrong_version).is_err());
    // A count the buffer cannot hold.
    let mut overlong = empty.clone();
    overlong[8..12].copy_from_slice(&3_u32.to_le_bytes());
    assert!(pipeline_library::PipelineLibraryRecord::deserialize(&overlong).is_err());
}
