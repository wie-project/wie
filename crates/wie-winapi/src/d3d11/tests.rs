//! Tests for the `d3d11.dll` layer: device and resource creation, `Map`/`Unmap`,
//! DXBC shader creation, the GPU replay (clear, draw, dispatch), and deferred
//! command lists.
//!
//! The handler-level tests drive `dispatch_d3d11` with the guest registers a
//! Win64 call would carry, exactly as `wie-runtime` does, so the argument
//! decoding, the extended-COM routing and the return value are all under test.
//! The GPU assertions are skipped when the host has no Metal device: on such a
//! host the layer still answers every call, it simply drops the draws, which is
//! the documented headless behaviour.

use wie_cpu::{CpuEngine, IcedCpu};

use super::state::ResourceKind;
use super::test_blob;
use super::*;
use crate::WinApiState;
use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};

/// Guest scratch area, above the fixture heap window (`0x2000..0x10000`) and
/// inside the fixture's mapped pages.
const SCRATCH: u64 = 0x1_0000;
/// The handler-entry `RSP` `crate::test_support` seeds.
const STACK_TOP: u64 = 0x100_FF00;
/// Offset of the first stack-passed argument from `RSP` at handler entry.
const FIRST_STACK_ARG: u64 = 0x28;
/// The guest-heap control block's address, whose first qword is the bump cursor.
const HEAP_CTRL: u64 = 0x2000;

/// A test fixture: an engine with a stack, guest pages, a seeded heap cursor, and
/// the matching state.
struct Fixture {
    engine: IcedCpu,
    state: WinApiState,
}

impl Fixture {
    fn new() -> Self {
        let mut engine = test_engine();
        engine
            .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
            .expect("seed the heap bump cursor");
        Self {
            engine,
            state: test_state_with_bump_heap(),
        }
    }

    /// Dispatch one name with `args` in the Win64 argument locations.
    fn call(&mut self, name: &str, args: &[u64]) -> u64 {
        let register = |index: usize| args.get(index).copied().unwrap_or(0);
        self.engine.write_rcx(register(0)).expect("write rcx");
        self.engine.write_rdx(register(1)).expect("write rdx");
        self.engine.write_r8(register(2)).expect("write r8");
        self.engine.write_r9(register(3)).expect("write r9");
        self.engine.write_rsp(STACK_TOP).expect("reset rsp");
        self.engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("write the return address");
        for (spilled, value) in args.iter().skip(4).enumerate() {
            let address = STACK_TOP + FIRST_STACK_ARG + (spilled as u64) * 8;
            self.engine
                .mem_write(address, &value.to_le_bytes())
                .expect("write a spilled argument");
        }
        dispatch_d3d11(
            &mut HandlerContext::new(&mut self.engine, test_environment(), &mut self.state),
            name,
        )
        .unwrap_or_else(|error| panic!("dispatch {name}: {error}"))
        .unwrap_or_else(|| panic!("handler {name} is missing"))
        .return_value
    }

    fn write_u32(&mut self, address: u64, value: u32) {
        self.engine
            .mem_write(address, &value.to_le_bytes())
            .expect("write u32");
    }

    fn write_u64(&mut self, address: u64, value: u64) {
        self.engine
            .mem_write(address, &value.to_le_bytes())
            .expect("write u64");
    }

    fn read_u64(&mut self, address: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        self.engine.mem_read(address, &mut bytes).expect("read u64");
        u64::from_le_bytes(bytes)
    }

    #[allow(dead_code)]
    fn read_bytes(&mut self, address: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        self.engine
            .mem_read(address, &mut bytes)
            .expect("read bytes");
        bytes
    }

    /// `D3D11CreateDevice`, returning `(device, context)`.
    fn create_device(&mut self) -> (u64, u64) {
        let levels = SCRATCH + 0x100;
        self.write_u32(levels, FEATURE_LEVEL_11_0);
        let status = self.call(
            "d3d11createdevice",
            &[
                0,
                1,
                0,
                0,
                levels,
                1,
                u64::from(SDK_VERSION),
                SCRATCH,
                SCRATCH + 8,
                SCRATCH + 16,
            ],
        );
        assert_eq!(status, S_OK, "D3D11CreateDevice must succeed");
        let level = {
            let mut bytes = [0_u8; 4];
            self.engine
                .mem_read(SCRATCH + 8, &mut bytes)
                .expect("read the feature level");
            u32::from_le_bytes(bytes)
        };
        assert_eq!(level, FEATURE_LEVEL_11_0, "the requested level is reported");
        (self.read_u64(SCRATCH), self.read_u64(SCRATCH + 16))
    }

    /// A buffer object, optionally carried into being by initial data.
    fn create_buffer(&mut self, bytes: u32, bind: u32, initial: Option<&[u8]>) -> u64 {
        let desc = SCRATCH + 0x200;
        self.write_u32(desc, bytes);
        self.write_u32(desc + 4, USAGE_DEFAULT);
        self.write_u32(desc + 8, bind);
        self.write_u32(desc + 12, 0);
        self.write_u32(desc + 16, 0);
        self.write_u32(desc + 20, 0);
        let data = SCRATCH + 0x300;
        let initial_block = match initial {
            Some(contents) => {
                self.engine
                    .mem_write(data, contents)
                    .expect("write the initial data");
                let block = SCRATCH + 0x400;
                self.write_u64(block, data);
                self.write_u32(block + 8, 0);
                self.write_u32(block + 12, 0);
                block
            }
            None => 0,
        };
        let (device, _) = (self.read_u64(SCRATCH), 0);
        let status = self.call(
            "ID3D11_0100::Slot003",
            &[device, desc, initial_block, SCRATCH + 0x18],
        );
        assert_eq!(status, S_OK, "CreateBuffer must succeed");
        self.read_u64(SCRATCH + 0x18)
    }

    /// A render-target-capable 2D texture, returning its object.
    fn create_render_target_texture(&mut self, width: u32, height: u32) -> u64 {
        let desc = SCRATCH + 0x500;
        self.write_u32(desc, width);
        self.write_u32(desc + 4, height);
        self.write_u32(desc + 8, 1);
        self.write_u32(desc + 12, 1);
        self.write_u32(desc + 16, FORMAT_R8G8B8A8_UNORM);
        self.write_u32(desc + 20, 1);
        self.write_u32(desc + 24, 0);
        self.write_u32(desc + 28, USAGE_DEFAULT);
        // D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE.
        self.write_u32(desc + 32, 0x20 | 0x08);
        self.write_u32(desc + 36, 0);
        self.write_u32(desc + 40, 0);
        let device = self.read_u64(SCRATCH);
        let status = self.call("ID3D11_0100::Slot005", &[device, desc, 0, SCRATCH + 0x18]);
        assert_eq!(status, S_OK, "CreateTexture2D must succeed");
        self.read_u64(SCRATCH + 0x18)
    }
}

/// `DXGI_FORMAT_R8G8B8A8_UNORM`.
const FORMAT_R8G8B8A8_UNORM: u32 = 28;

/// `DXGI_FORMAT_R32G32B32_FLOAT`.
const FORMAT_R32G32B32_FLOAT: u32 = 6;

/// `DXGI_FORMAT_R32_UINT`.
const FORMAT_R32_UINT: u32 = 42;

/// `DXGI_FORMAT_R32_FLOAT`.
const FORMAT_R32_FLOAT: u32 = 41;
/// `D3D11_BIND_CONSTANT_BUFFER`.
const BIND_CONSTANT_BUFFER: u32 = 0x04;

#[test]
fn device_creation_answers_a_feature_level_and_an_immediate_context() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    assert_ne!(device, 0, "the device object is handed out");
    assert_ne!(context, 0, "the immediate context is handed out");
    // GetFeatureLevel.
    let level = fixture.call("ID3D11_0100::Slot037", &[device]);
    assert_eq!(level, u64::from(FEATURE_LEVEL_11_0));
    // GetImmediateContext returns the same context the creation call made.
    let status = fixture.call("ID3D11_0100::Slot040", &[device, SCRATCH + 0x20]);
    assert_eq!(status, S_OK);
    assert_eq!(fixture.read_u64(SCRATCH + 0x20), context);
    // A device with no adapter still reports the 11_1 feature level.
    assert_eq!(FEATURE_LEVEL, FEATURE_LEVEL_11_1);
}

#[test]
fn device_creation_rejects_a_wrong_sdk_version() {
    let mut fixture = Fixture::new();
    let status = fixture.call(
        "d3d11createdevice",
        &[0, 1, 0, 0, 0, 0, 99, SCRATCH, SCRATCH + 8, SCRATCH + 16],
    );
    assert_eq!(status, E_INVALIDARG, "the SDK version is checked");
}

#[test]
fn buffer_creation_carries_the_guest_bytes_into_the_mirror() {
    let mut fixture = Fixture::new();
    fixture.create_device();
    let contents = [1_u8, 2, 3, 4, 5, 6, 7, 8];
    let buffer = fixture.create_buffer(8, 0, Some(&contents));
    assert_ne!(buffer, 0);
    let record = fixture
        .state
        .d3d11()
        .resource(buffer)
        .expect("the buffer record");
    assert_eq!(record.kind, ResourceKind::Buffer);
    assert_eq!(record.width, 8);
    assert_eq!(
        record.bytes, contents,
        "the initial data reached the mirror"
    );
}

#[test]
fn map_and_unmap_round_trip_through_the_guest_block() {
    let mut fixture = Fixture::new();
    fixture.create_device();
    let buffer = fixture.create_buffer(16, 0, None);
    let context = fixture.read_u64(SCRATCH + 16);
    // D3D11_MAP_WRITE (2): a writable mapping.
    let status = fixture.call(
        "ID3D11_0101::Slot014",
        &[context, buffer, 0, 2, 0, SCRATCH + 0x600],
    );
    assert_eq!(status, S_OK, "Map must succeed");
    let block = fixture.read_u64(SCRATCH + 0x600);
    assert_ne!(block, 0, "Map hands out a guest block");
    let pitch = {
        let mut bytes = [0_u8; 4];
        fixture
            .engine
            .mem_read(SCRATCH + 0x600 + 8, &mut bytes)
            .expect("read the row pitch");
        u32::from_le_bytes(bytes)
    };
    assert_eq!(pitch, 16, "a buffer's row pitch is its byte width");
    // The guest writes through the pointer, then unmaps.
    fixture
        .engine
        .mem_write(block, &[0xAA_u8; 16])
        .expect("write through the mapped pointer");
    let status = fixture.call("ID3D11_0101::Slot015", &[context, buffer, 0]);
    assert_eq!(status, S_OK, "Unmap must succeed");
    let bytes = fixture
        .state
        .d3d11()
        .resource(buffer)
        .map(|record| record.bytes.clone())
        .expect("the buffer record");
    assert_eq!(bytes, [0xAA_u8; 16], "Unmap copied the guest block back");
}

#[test]
fn update_subresource_writes_the_mirror() {
    let mut fixture = Fixture::new();
    fixture.create_device();
    let buffer = fixture.create_buffer(8, 0, None);
    let source = SCRATCH + 0x700;
    fixture
        .engine
        .mem_write(source, &[9_u8; 8])
        .expect("write the update source");
    let context = fixture.read_u64(SCRATCH + 16);
    // UpdateSubresource(resource, 0, pDstBox, data, row_pitch, depth_pitch).
    let status = fixture.call(
        "ID3D11_0101::Slot048",
        &[context, buffer, 0, 0, source, 8, 8],
    );
    assert_eq!(status, S_OK);
    let bytes = fixture
        .state
        .d3d11()
        .resource(buffer)
        .map(|record| record.bytes.clone())
        .expect("the buffer record");
    assert_eq!(bytes, [9_u8; 8]);
}

#[test]
fn update_subresource_reads_its_arguments_past_the_box() {
    let mut fixture = Fixture::new();
    fixture.create_device();
    let buffer = fixture.create_buffer(8, 0, None);
    let source = SCRATCH + 0x700;
    fixture
        .engine
        .mem_write(source, &[9_u8; 8])
        .expect("write the update source");
    let context = fixture.read_u64(SCRATCH + 16);

    // `pDstBox` is the fourth argument, so a decode that skipped it would read
    // the box pointer as the source and the source as the row pitch. A boxed
    // update copies only the box's byte range, leaving the rest of the mirror
    // alone.
    let box_ptr = SCRATCH + 0x7C0;
    fixture.write_u32(box_ptr, 2);
    fixture.write_u32(box_ptr + 4, 0);
    fixture.write_u32(box_ptr + 8, 0);
    fixture.write_u32(box_ptr + 12, 6);
    fixture.write_u32(box_ptr + 16, 0);
    fixture.write_u32(box_ptr + 20, 0);
    let status = fixture.call(
        "ID3D11_0101::Slot048",
        &[context, buffer, 0, box_ptr, source, 8, 8],
    );
    assert_eq!(status, S_OK, "a boxed update copies the box's range");
    assert_eq!(
        fixture
            .state
            .d3d11()
            .resource(buffer)
            .map(|record| record.bytes.clone()),
        Some(vec![0, 0, 9, 9, 9, 9, 0, 0]),
        "the boxed update left the bytes outside the box alone"
    );
}

#[test]
fn a_dxbc_vertex_shader_is_translated_at_creation() {
    let mut fixture = Fixture::new();
    let (device, _) = fixture.create_device();
    let bytecode = test_blob::vertex_shader();
    let address = SCRATCH + 0x800;
    fixture
        .engine
        .mem_write(address, &bytecode)
        .expect("write the shader bytecode");
    // CreateVertexShader(bytecode, length, linkage, out) — argument 3 is R9.
    let status = fixture.call(
        "ID3D11_0100::Slot012",
        &[device, address, bytecode.len() as u64, 0, SCRATCH + 0x18],
    );
    assert_eq!(status, S_OK, "CreateVertexShader must succeed");
    let shader = fixture.read_u64(SCRATCH + 0x18);
    let program = fixture
        .state
        .d3d11()
        .shader(shader)
        .and_then(|record| record.program.as_ref())
        .expect("the vertex shader translated to Metal source");
    assert!(
        program.msl_source.contains("vertex"),
        "the translated source declares a vertex function"
    );
    assert!(
        program
            .bindings
            .constant_buffers
            .iter()
            .any(|entry| entry.register == 0),
        "cb0 is bound at the Metal slot the replay uses"
    );
}

#[test]
fn a_refused_shader_still_creates_an_object() {
    let mut fixture = Fixture::new();
    let (device, _) = fixture.create_device();
    // Not a DXBC container: the front end refuses it, and the object exists so
    // the guest's `Release` bookkeeping still balances.
    let garbage = [0x11_u8; 32];
    let address = SCRATCH + 0x900;
    fixture
        .engine
        .mem_write(address, &garbage)
        .expect("write the garbage bytecode");
    let status = fixture.call(
        "ID3D11_0100::Slot012",
        &[device, address, garbage.len() as u64, 0, SCRATCH + 0x18],
    );
    assert_eq!(status, S_OK);
    let shader = fixture.read_u64(SCRATCH + 0x18);
    let record = fixture
        .state
        .d3d11()
        .shader(shader)
        .expect("the shader object exists");
    assert!(
        record.program.is_none(),
        "the refusal is recorded, not hidden"
    );
}

#[test]
fn clear_draw_and_dispatch_reach_the_gpu_replay() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(64, 64);
    // CreateRenderTargetView(resource, NULL desc, out).
    let status = fixture.call("ID3D11_0100::Slot009", &[device, target, 0, SCRATCH + 0x28]);
    assert_eq!(status, S_OK, "CreateRenderTargetView must succeed");
    let view = fixture.read_u64(SCRATCH + 0x28);
    // A vertex shader, a pixel shader and an input layout for the draw.
    let vertex = test_blob::vertex_shader();
    let pixel = test_blob::pixel_shader();
    let vertex_address = SCRATCH + 0xA00;
    let pixel_address = SCRATCH + 0xC00;
    fixture
        .engine
        .mem_write(vertex_address, &vertex)
        .expect("write the vertex bytecode");
    fixture
        .engine
        .mem_write(pixel_address, &pixel)
        .expect("write the pixel bytecode");
    let status = fixture.call(
        "ID3D11_0100::Slot012",
        &[
            device,
            vertex_address,
            vertex.len() as u64,
            0,
            SCRATCH + 0x30,
        ],
    );
    assert_eq!(status, S_OK);
    let status = fixture.call(
        "ID3D11_0100::Slot015",
        &[device, pixel_address, pixel.len() as u64, 0, SCRATCH + 0x38],
    );
    assert_eq!(status, S_OK);
    let vertex_shader = fixture.read_u64(SCRATCH + 0x30);
    let pixel_shader = fixture.read_u64(SCRATCH + 0x38);
    // An input layout: one R32G32B32_FLOAT POSITION at slot 0, offset 0.
    let elements = SCRATCH + 0xE00;
    let semantic = SCRATCH + 0xE80;
    fixture
        .engine
        .mem_write(semantic, b"POSITION\0")
        .expect("write the semantic");
    fixture.write_u64(elements, semantic);
    fixture.write_u32(elements + 8, 0);
    fixture.write_u32(elements + 12, 6);
    fixture.write_u32(elements + 16, 0);
    fixture.write_u32(elements + 20, 0);
    fixture.write_u32(elements + 24, 0);
    fixture.write_u32(elements + 28, 0);
    let status = fixture.call(
        "ID3D11_0100::Slot011",
        &[
            device,
            elements,
            1,
            vertex_address,
            vertex.len() as u64,
            SCRATCH + 0x40,
        ],
    );
    assert_eq!(status, S_OK, "CreateInputLayout must succeed");
    let layout = fixture.read_u64(SCRATCH + 0x40);
    // Three float3 vertices, and a constant buffer for cb0.
    let vertices: [f32; 9] = [0.0, 0.5, 0.0, 0.5, -0.5, 0.0, -0.5, -0.5, 0.0];
    let mut vertex_bytes = Vec::new();
    for value in vertices {
        vertex_bytes.extend_from_slice(&value.to_le_bytes());
    }
    let vertex_buffer = fixture.create_buffer(36, 0, Some(&vertex_bytes));
    let constant_buffer = fixture.create_buffer(64, BIND_CONSTANT_BUFFER, None);
    // Bind the pipeline state.
    fixture.call("ID3D11_0101::Slot017", &[context, layout]);
    let strides = SCRATCH + 0xF00;
    let offsets = SCRATCH + 0xF08;
    fixture.write_u32(strides, 12);
    fixture.write_u32(offsets, 0);
    let buffers = SCRATCH + 0xF10;
    fixture.write_u64(buffers, vertex_buffer);
    fixture.call(
        "ID3D11_0101::Slot018",
        &[context, 0, 1, buffers, strides, offsets],
    );
    fixture.call("ID3D11_0101::Slot024", &[context, 4]);
    fixture.call("ID3D11_0101::Slot011", &[context, vertex_shader]);
    fixture.call("ID3D11_0101::Slot009", &[context, pixel_shader]);
    let cbuffers = SCRATCH + 0xF20;
    fixture.write_u64(cbuffers, constant_buffer);
    fixture.call("ID3D11_0101::Slot007", &[context, 0, 1, cbuffers]);
    fixture.call("ID3D11_0101::Slot016", &[context, 0, 1, cbuffers]);
    fixture.write_u64(SCRATCH + 0xF30, view);
    fixture.call("ID3D11_0101::Slot033", &[context, 1, SCRATCH + 0xF30, 0]);
    // A viewport covering the target, then a clear and a draw.
    let viewport = SCRATCH + 0xF40;
    fixture.write_u32(viewport, 0);
    fixture.write_u32(viewport + 4, 0);
    fixture.write_u32(viewport + 8, 64);
    fixture.write_u32(viewport + 12, 64);
    fixture.write_u32(viewport + 16, 0);
    fixture.write_u32(viewport + 20, 0x3F80_0000);
    fixture.call("ID3D11_0101::Slot044", &[context, 1, viewport]);
    let colour = SCRATCH + 0xF60;
    fixture.write_u32(colour, 0);
    fixture.write_u32(colour + 4, 0);
    fixture.write_u32(colour + 8, 0x3F80_0000);
    fixture.write_u32(colour + 12, 0x3F80_0000);
    assert_eq!(
        fixture.call("ID3D11_0101::Slot050", &[context, view, colour]),
        0
    );
    assert_eq!(
        fixture.call("ID3D11_0101::Slot013", &[context, 3, 0]),
        0,
        "Draw must succeed"
    );
    // The replay compiled one pipeline for the draw.
    if crate::gpu::gpu_device_created() {
        let renderer = fixture
            .state
            .d3d11()
            .take_renderer()
            .expect("the GPU replay exists after a draw");
        assert!(
            renderer.pipeline_count() >= 1,
            "the draw compiled a render pipeline"
        );
        fixture.state.d3d11().restore_renderer(renderer);
    }
    // A compute dispatch on the same context.
    let compute = test_blob::compute_shader();
    let compute_address = SCRATCH + 0x1000;
    fixture
        .engine
        .mem_write(compute_address, &compute)
        .expect("write the compute bytecode");
    let status = fixture.call(
        "ID3D11_0100::Slot018",
        &[
            device,
            compute_address,
            compute.len() as u64,
            0,
            SCRATCH + 0x48,
        ],
    );
    assert_eq!(status, S_OK, "CreateComputeShader must succeed");
    let compute_shader = fixture.read_u64(SCRATCH + 0x48);
    assert_eq!(
        fixture.call("ID3D11_0101::Slot069", &[context, compute_shader]),
        0
    );
    // The `dcl_thread_group 8, 8, 1` size survives translation.
    let threads = fixture
        .state
        .d3d11()
        .shader(compute_shader)
        .and_then(|record| record.threads_per_group);
    assert_eq!(threads, Some((8, 8, 1)));
    assert_eq!(fixture.call("ID3D11_0101::Slot041", &[context, 2, 2, 1]), 0);
}

/// A read through a buffer view needs both the view and the length table: with
/// either missing it answers zeros.
#[test]
fn a_compute_shader_reads_a_structured_buffer_through_a_resource_view() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    // D3D11_BUFFER_DESC: size, usage, bind, CPU access, misc, stride.
    let buffer = |fixture: &mut Fixture, words: [u32; 6], initial: u64| {
        let desc = SCRATCH + 0x200;
        for (word, at) in words.into_iter().zip((desc..).step_by(4)) {
            fixture.write_u32(at, word);
        }
        let status = fixture.call(
            "ID3D11_0100::Slot003",
            &[device, desc, initial, SCRATCH + 0x18],
        );
        assert_eq!(status, S_OK, "CreateBuffer must succeed");
        fixture.read_u64(SCRATCH + 0x18)
    };
    for word in 0..16_u32 {
        fixture.write_u32(SCRATCH + 0x300 + u64::from(word) * 4, 100 + word);
    }
    fixture.write_u64(SCRATCH + 0x400, SCRATCH + 0x300);
    const MISC_STRUCTURED: u32 = 0x40;
    let source = buffer(
        &mut fixture,
        [64, 0, 0x08, 0, MISC_STRUCTURED, 32],
        SCRATCH + 0x400,
    );
    let target = buffer(&mut fixture, [16, 0, 0x80, 0, MISC_STRUCTURED, 16], 0);
    let staging = buffer(&mut fixture, [16, 3, 0, 0x2_0000, 0, 0], 0);
    let views = SCRATCH + 0x500;
    for (slot, resource, out) in [
        ("ID3D11_0100::Slot007", source, views),
        ("ID3D11_0100::Slot008", target, views + 8),
    ] {
        assert_eq!(fixture.call(slot, &[device, resource, 0, out]), S_OK);
    }
    let shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot018",
        &test_blob::structured_copy_shader(),
        SCRATCH + 0x1000,
        SCRATCH + 0x48,
    );
    fixture.call("ID3D11_0101::Slot069", &[context, shader]);
    fixture.call("ID3D11_0101::Slot067", &[context, 0, 1, views]);
    fixture.call("ID3D11_0101::Slot068", &[context, 0, 1, views + 8, 0]);
    fixture.call("ID3D11_0101::Slot041", &[context, 1, 1, 1]);
    if !crate::gpu::gpu_device_created() {
        return;
    }
    fixture.call("ID3D11_0101::Slot047", &[context, staging, target]);
    let mapped = SCRATCH + 0x600;
    let status = fixture.call("ID3D11_0101::Slot014", &[context, staging, 0, 1, 0, mapped]);
    assert_eq!(status, S_OK, "Map must succeed");
    let data = fixture.read_u64(mapped);
    let words: Vec<u32> = fixture
        .read_bytes(data, 16)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes(*word))
        .collect();
    assert_eq!(words, [112, 113, 114, 115]);
}

#[test]
fn a_deferred_context_records_until_execute_command_list() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(32, 32);
    fixture.call("ID3D11_0100::Slot009", &[device, target, 0, SCRATCH + 0x28]);
    let view = fixture.read_u64(SCRATCH + 0x28);
    // CreateDeferredContext(0, out).
    let status = fixture.call("ID3D11_0100::Slot027", &[device, 0, SCRATCH + 0x50]);
    assert_eq!(status, S_OK, "CreateDeferredContext must succeed");
    let deferred = fixture.read_u64(SCRATCH + 0x50);
    let colour = SCRATCH + 0x60;
    fixture.write_u32(colour, 0);
    fixture.write_u32(colour + 4, 0x3F80_0000);
    fixture.write_u32(colour + 8, 0);
    fixture.write_u32(colour + 12, 0x3F80_0000);
    // Clear on the deferred context: recorded, not submitted.
    assert_eq!(
        fixture.call("ID3D11_0101::Slot050", &[deferred, view, colour]),
        0
    );
    let recorded = fixture
        .state
        .d3d11()
        .context(deferred)
        .map(|record| record.recorded.len());
    assert_eq!(recorded, Some(1), "the clear was recorded, not submitted");
    assert!(
        fixture.state.d3d11().take_renderer().is_none(),
        "a deferred clear reaches no GPU"
    );
    // FinishCommandList(RestoreDeferredContextState, out).
    assert_eq!(
        fixture.call("ID3D11_0101::Slot114", &[deferred, 0, SCRATCH + 0x58]),
        0
    );
    let list = fixture.read_u64(SCRATCH + 0x58);
    assert_ne!(list, 0, "a command list object is handed out");
    assert!(
        fixture
            .state
            .d3d11()
            .command_list(list)
            .is_some_and(|commands| commands.len() == 1),
        "the list holds the recorded clear"
    );
    // ExecuteCommandList on the immediate context submits it.
    assert_eq!(fixture.call("ID3D11_0101::Slot058", &[context, list, 1]), 0);
    if crate::gpu::gpu_device_created() {
        assert!(
            fixture.state.d3d11().take_renderer().is_some(),
            "executing the list reached the GPU replay"
        );
    }
}

#[test]
fn check_format_support_answers_the_formats_the_factories_accept() {
    let mut fixture = Fixture::new();
    let (device, _) = fixture.create_device();
    let status = fixture.call(
        "ID3D11_0100::Slot029",
        &[device, u64::from(FORMAT_R8G8B8A8_UNORM), SCRATCH + 0x20],
    );
    assert_eq!(status, S_OK);
    let support = {
        let mut bytes = [0_u8; 4];
        fixture
            .engine
            .mem_read(SCRATCH + 0x20, &mut bytes)
            .expect("read the support flags");
        u32::from_le_bytes(bytes)
    };
    assert!(support & 0x20 != 0, "the format is a render target");
    // A format WIE does not model is an invalid argument, not a lie.
    let status = fixture.call("ID3D11_0100::Slot029", &[device, 0xDEAD, SCRATCH + 0x20]);
    assert_eq!(status, E_INVALIDARG);
}

/// Write a shader's bytecode into the fixture's scratch space and create the
/// object for `slot`, returning `(object, bytecode address, length)`.
fn create_shader(
    fixture: &mut Fixture,
    slot: &str,
    bytecode: &[u8],
    address: u64,
    out: u64,
) -> u64 {
    fixture
        .engine
        .mem_write(address, bytecode)
        .expect("write the shader bytecode");
    let device = fixture.read_u64(SCRATCH);
    let status = fixture.call(slot, &[device, address, bytecode.len() as u64, 0, out]);
    assert_eq!(status, S_OK, "Create*Shader must succeed");
    fixture.read_u64(out)
}

/// A one-element input layout: `POSITION`, `R32G32B32_FLOAT`, slot 0, offset 0.
fn create_position_layout(fixture: &mut Fixture, vertex: &[u8], vertex_address: u64) -> u64 {
    let device = fixture.read_u64(SCRATCH);
    let elements = SCRATCH + 0xE00;
    let semantic = SCRATCH + 0xE80;
    fixture
        .engine
        .mem_write(semantic, b"POSITION\0")
        .expect("write the semantic");
    fixture.write_u64(elements, semantic);
    fixture.write_u32(elements + 8, 0);
    fixture.write_u32(elements + 12, FORMAT_R32G32B32_FLOAT);
    fixture.write_u32(elements + 16, 0);
    fixture.write_u32(elements + 20, 0);
    fixture.write_u32(elements + 24, 0);
    fixture.write_u32(elements + 28, 0);
    let status = fixture.call(
        "ID3D11_0100::Slot011",
        &[
            device,
            elements,
            1,
            vertex_address,
            vertex.len() as u64,
            SCRATCH + 0x2000,
        ],
    );
    assert_eq!(status, S_OK, "CreateInputLayout must succeed");
    fixture.read_u64(SCRATCH + 0x2000)
}

#[test]
fn a_geometry_shader_lowers_into_a_compute_pre_pass() {
    use crate::gpu::shader::dxbc;
    use crate::gpu::shader::{TranslateOptions, geometry};

    let vertex =
        dxbc::decode(&test_blob::flat_vertex_shader()).expect("the vertex fixture decodes");
    let geometry =
        dxbc::decode(&test_blob::geometry_shader()).expect("the geometry fixture decodes");
    let layout = geometry.geometry.expect("the primitive streams decoded");
    assert_eq!(layout.max_output_vertices, 4, "`dcl_maxout 4`");
    assert_eq!(
        layout.output,
        crate::gpu::shader::ir::OutputTopology::TriangleStrip
    );
    assert_eq!(layout.input, crate::gpu::shader::ir::InputPrimitive::Point);
    assert_eq!(layout.input_vertices, 1, "`dcl_input v[1][0]`");
    assert!(
        matches!(
            geometry.body.last(),
            Some(crate::gpu::shader::ir::IrStmt::Return)
        ),
        "the four `emit`s and the `ret` decoded"
    );
    assert_eq!(
        geometry
            .body
            .iter()
            .filter(|statement| matches!(statement, crate::gpu::shader::ir::IrStmt::Emit))
            .count(),
        4,
        "one `emit` per corner"
    );

    let plan = geometry::plan(&vertex, &geometry, 4096, &TranslateOptions::default())
        .expect("the pair lowers");
    assert_eq!(plan.vertex_rows, 1, "one row per vertex input register");
    assert_eq!(plan.vertex_output_rows, 1);
    assert_eq!(plan.output_rows, 1, "one row per output register");
    assert_eq!(plan.position_row, Some(0));
    assert!(
        plan.vertex.msl_source.contains("kernel"),
        "the vertex stage became a compute kernel"
    );
    assert!(
        plan.geometry.msl_source.contains("kernel"),
        "the geometry stage became a compute kernel"
    );
    assert!(
        plan.passthrough.msl_source.contains("vertex"),
        "the emitted rows are drawn by a pass-through vertex stage"
    );
    // The row buffers are `u#` registers above the constant buffers.
    let input = plan.input_slot().expect("the input rows have a slot");
    let output = plan.output_slot().expect("the emitted rows have a slot");
    let indices = plan.index_slot().expect("the index list has a slot");
    assert!(input >= crate::gpu::shader::CBV_BUFFER_BASE);
    assert!(output > input, "the buffers follow each other");
    assert!(indices > output);
}

/// A geometry shader that only chooses the corner of a flat value is told from
/// one that does something, and both lower.
#[test]
fn a_geometry_shader_that_chooses_a_corner_is_recognised() {
    use crate::gpu::shader::{ShaderStage, TranslateOptions, dxbc, geometry};

    let decode = |scaled| {
        dxbc::decode(&test_blob::flat_corner_geometry_shader(scaled)).expect("the shader decodes")
    };
    let choosing = decode(false);
    // The vertex shader that goes with it has the same registers.
    let mut vertex = choosing.clone();
    vertex.stage = ShaderStage::Vertex;
    vertex.geometry = None;
    vertex.body.clear();
    vertex.inputs.clear();
    assert_eq!(
        geometry::provoking_corners(&vertex, &choosing, None),
        Some([2, 1]),
        "the corners of even and odd triangles"
    );
    let scaling = decode(true);
    assert_eq!(geometry::provoking_corners(&vertex, &scaling, None), None);
    for module in [&choosing, &scaling] {
        let plan = geometry::plan(&vertex, module, 4096, &TranslateOptions::default());
        assert!(plan.is_ok(), "the pre-pass takes it: {:?}", plan.err());
    }

    // Without the vertex shader's half, the pixel shader has nothing to read.
    vertex.outputs.pop();
    assert_eq!(geometry::provoking_corners(&vertex, &choosing, None), None);
}

#[test]
fn a_geometry_shader_without_a_primitive_is_refused_by_name() {
    use crate::gpu::shader::dxbc;
    use crate::gpu::shader::{TranslateOptions, geometry};

    let vertex =
        dxbc::decode(&test_blob::flat_vertex_shader()).expect("the vertex fixture decodes");
    let geometry = dxbc::decode(&test_blob::geometry_shader_without_primitive())
        .expect("the fixture still decodes");
    assert!(
        geometry.geometry.is_none(),
        "a shader that declares neither primitive stream has no layout"
    );
    let error = geometry::plan(&vertex, &geometry, 4096, &TranslateOptions::default())
        .expect_err("the pair is refused");
    assert!(
        format!("{error}").contains("dcl_inputprimitive"),
        "the refusal names what is missing: {error}"
    );
}

#[test]
fn a_geometry_shader_expands_a_point_into_a_quad() {
    assert_a_point_becomes_a_quad(false);
}

/// The indexed form names its vertices through an index buffer instead of
/// walking the vertex stream in order.
#[test]
fn a_geometry_shader_expands_an_indexed_point_into_a_quad() {
    assert_a_point_becomes_a_quad(true);
}

/// Draw one point through the fixture's geometry shader and check the quad it
/// expands into covers the middle of the target.
fn assert_a_point_becomes_a_quad(indexed: bool) {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(64, 64);
    let status = fixture.call("ID3D11_0100::Slot009", &[device, target, 0, SCRATCH + 0x28]);
    assert_eq!(status, S_OK, "CreateRenderTargetView must succeed");
    let view = fixture.read_u64(SCRATCH + 0x28);

    let vertex = test_blob::flat_vertex_shader();
    let pixel = test_blob::solid_pixel_shader();
    let geometry = test_blob::geometry_shader();
    let vertex_address = SCRATCH + 0x3000;
    let pixel_address = SCRATCH + 0x3200;
    let geometry_address = SCRATCH + 0x3400;
    let vertex_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot012",
        &vertex,
        vertex_address,
        SCRATCH + 0x30,
    );
    let pixel_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot015",
        &pixel,
        pixel_address,
        SCRATCH + 0x38,
    );
    let geometry_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot013",
        &geometry,
        geometry_address,
        SCRATCH + 0x48,
    );
    assert!(
        fixture
            .state
            .d3d11()
            .shader(geometry_shader)
            .is_some_and(|record| record.module.is_some()),
        "the geometry module is kept for the pre-pass"
    );

    let layout = create_position_layout(&mut fixture, &vertex, vertex_address);
    // One point, as three floats: `R32G32B32_FLOAT` leaves w at D3D's default.
    let mut points = Vec::new();
    for value in [0.25_f32, 0.25, 0.0] {
        points.extend_from_slice(&value.to_le_bytes());
    }
    let vertex_buffer = fixture.create_buffer(12, 0, Some(&points));

    fixture.call("ID3D11_0101::Slot017", &[context, layout]);
    let strides = SCRATCH + 0xF00;
    let offsets = SCRATCH + 0xF08;
    fixture.write_u32(strides, 12);
    fixture.write_u32(offsets, 0);
    let buffers = SCRATCH + 0xF10;
    fixture.write_u64(buffers, vertex_buffer);
    fixture.call(
        "ID3D11_0101::Slot018",
        &[context, 0, 1, buffers, strides, offsets],
    );
    // `D3D11_PRIMITIVE_TOPOLOGY_POINTLIST`.
    fixture.call("ID3D11_0101::Slot024", &[context, 1]);
    fixture.call("ID3D11_0101::Slot011", &[context, vertex_shader]);
    fixture.call("ID3D11_0101::Slot009", &[context, pixel_shader]);
    fixture.call("ID3D11_0101::Slot023", &[context, geometry_shader]);
    fixture.write_u64(SCRATCH + 0xF30, view);
    fixture.call("ID3D11_0101::Slot033", &[context, 1, SCRATCH + 0xF30, 0]);
    let colour = SCRATCH + 0xF60;
    fixture.write_u32(colour, 0);
    fixture.write_u32(colour + 4, 0);
    fixture.write_u32(colour + 8, 0);
    fixture.write_u32(colour + 12, 0x3F80_0000);
    assert_eq!(
        fixture.call("ID3D11_0101::Slot050", &[context, view, colour]),
        0
    );
    let status = if indexed {
        let index = 0_u32.to_le_bytes();
        let index_buffer = fixture.create_buffer(4, 0, Some(&index));
        fixture.call(
            "ID3D11_0101::Slot019",
            &[context, index_buffer, u64::from(FORMAT_R32_UINT), 0],
        );
        // `DrawIndexed(1, 0, 0)`: the one vertex, by its index.
        fixture.call("ID3D11_0101::Slot012", &[context, 1, 0, 0])
    } else {
        fixture.call("ID3D11_0101::Slot013", &[context, 1, 0])
    };
    assert_eq!(status, 0, "Draw must succeed");

    if !crate::gpu::gpu_device_created() {
        return;
    }
    let renderer = fixture
        .state
        .d3d11()
        .take_renderer()
        .expect("the GPU replay exists after a draw");
    assert!(
        !renderer.geometry_plans.is_empty(),
        "the draw lowered the vertex/geometry pair"
    );
    assert!(
        renderer.prepasses.iter().any(Option::is_some),
        "the draw built its pre-pass"
    );
    let mut pixels = vec![0_u8; 64 * 64 * 4];
    let texture = &renderer
        .textures
        .get(&target)
        .expect("the target's texture");
    texture
        .get_bytes(0, 0, 0, 64, 64, &mut pixels, 64 * 4)
        .expect("read the target back");
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let start = (y * 64 + x) * 4;
        pixels[start..start + 4].try_into().unwrap_or([0; 4])
    };
    assert_eq!(
        pixel(32, 32),
        [255, 0, 0, 255],
        "the geometry shader's quad covered the middle of the target"
    );
    assert_eq!(
        pixel(0, 0),
        [0, 0, 0, 255],
        "the quad did not cover the cleared corner"
    );
    fixture.state.d3d11().restore_renderer(renderer);
}

#[test]
fn the_export_census_and_the_slot_table_agree() {
    let expected: &[&str] = &[
        "d3d11createdevice",
        "d3d11createdeviceandswapchain",
        "d3d11corecreatedevice",
        "d3d11corecreatelayereddevice",
        "d3d11coregetlayereddevicesize",
        "d3d11coreregisterlayers",
        "d3d11on12createdevice",
        "createdirect3d11devicefromdxgidevice",
        "createdirect3d11surfacefromdxgisurface",
    ];
    assert_eq!(EXPORTS, expected);
    for (iface, slots) in IFACE_SLOTS {
        assert!(*slots >= 3, "every vtable answers the three IUnknown slots");
        assert!(
            (crate::fake_va::EXT_COM_D3D11_BASE..=0x01FF).contains(iface),
            "interface {iface:#06x} rides the D3D11 extended-COM block"
        );
        // The router must know the interface and name it.
        assert!(crate::fake_va::ext_com_method_name(*iface, 3).is_some());
    }
    assert_eq!(parse_slot("ID3D11_0100::Slot003"), Some((IFACE_DEVICE, 3)));
    assert_eq!(parse_slot("ID3D11_9999::Slot003"), Some((0x9999, 3)));
    assert_eq!(parse_slot("createdevice"), None);
}

#[test]
fn an_object_answers_its_own_interface_id() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let iid = SCRATCH + 0x80;

    // COM requires it, and ANGLE validates a device pointer with it: a refusal
    // is reported as "Invalid D3D device passed into EGLDeviceEXT".
    fixture
        .engine
        .mem_write(iid, &IID_ID3D11_DEVICE)
        .expect("write IID_ID3D11Device");
    let status = fixture.call("ID3D11_0100::Slot000", &[device, iid, SCRATCH + 0x88]);
    assert_eq!(status, S_OK, "a device answers IID_ID3D11Device");
    assert_eq!(fixture.read_u64(SCRATCH + 0x88), device);

    fixture
        .engine
        .mem_write(iid, &IID_ID3D11_DEVICE_CONTEXT)
        .expect("write IID_ID3D11DeviceContext");
    let status = fixture.call("ID3D11_0101::Slot000", &[context, iid, SCRATCH + 0x90]);
    assert_eq!(status, S_OK, "a context answers IID_ID3D11DeviceContext");
    assert_eq!(fixture.read_u64(SCRATCH + 0x90), context);

    // `…Context1` is answered because the vtable covers the methods it adds; a
    // version whose vtable WIE does not size stays refused.
    fixture
        .engine
        .mem_write(iid, &IID_ID3D11_DEVICE_CONTEXT1)
        .expect("write IID_ID3D11DeviceContext1");
    let status = fixture.call("ID3D11_0101::Slot000", &[context, iid, SCRATCH + 0x98]);
    assert_eq!(status, S_OK, "a context answers IID_ID3D11DeviceContext1");
    fixture
        .engine
        .mem_write(iid, &[0x5A_u8; 16])
        .expect("write an unknown IID");
    let status = fixture.call("ID3D11_0101::Slot000", &[context, iid, SCRATCH + 0xA0]);
    assert_eq!(
        status, E_NOINTERFACE,
        "an interface WIE cannot name is refused"
    );
}

#[test]
fn a_device_answers_id3d11device1_and_hands_out_its_context1() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let iid = SCRATCH + 0x80;

    // ANGLE's `Device11` and Chromium's DirectComposition path both ask for
    // `…Device1`; the vtable must be sized for the seven methods it adds, or
    // the guest would call past it.
    assert!(
        super::iface_slots(IFACE_DEVICE).unwrap_or(0) >= 50,
        "the device vtable must reach OpenSharedResourceByName"
    );
    fixture
        .engine
        .mem_write(iid, &IID_ID3D11_DEVICE1)
        .expect("write IID_ID3D11Device1");
    let status = fixture.call("ID3D11_0100::Slot000", &[device, iid, SCRATCH + 0x88]);
    assert_eq!(status, S_OK, "a device answers IID_ID3D11Device1");
    assert_eq!(fixture.read_u64(SCRATCH + 0x88), device);

    // 43: GetImmediateContext1 answers the one immediate context.
    let status = fixture.call("ID3D11_0100::Slot043", &[device, SCRATCH + 0x90]);
    assert_eq!(status, S_OK, "GetImmediateContext1 succeeds");
    assert_eq!(fixture.read_u64(SCRATCH + 0x90), context);

    // 44: CreateDeferredContext1 allocates a recording context, like slot 27.
    let status = fixture.call("ID3D11_0100::Slot044", &[device, 0, SCRATCH + 0x98]);
    assert_eq!(status, S_OK, "CreateDeferredContext1 succeeds");
    assert_ne!(
        fixture.read_u64(SCRATCH + 0x98),
        0,
        "a deferred context1 is handed out"
    );

    // 48/49: the shared-resource pair has no transport behind it, which is the
    // answer slot 28 gives too.
    for slot in ["ID3D11_0100::Slot048", "ID3D11_0100::Slot049"] {
        let status = fixture.call(slot, &[device, 0x1234, iid, SCRATCH + 0xA0]);
        assert_eq!(
            status, DXGI_ERROR_UNSUPPORTED,
            "{slot} refuses a shared open"
        );
    }
}

#[test]
fn the_context_answers_the_whole_device_context1_vtable() {
    use super::state::ResourceKind;

    let mut fixture = Fixture::new();
    let (_, context) = fixture.create_device();
    assert!(
        super::iface_slots(IFACE_DEVICE_CONTEXT).unwrap_or(0) >= 122,
        "the context vtable must reach the last ID3D11DeviceContext1 method"
    );

    // ANGLE's device-context1 upload path calls UpdateSubresource1 (116) before
    // `eglInitialize` returns, and DiscardResource (117) right after it.
    let buffer = fixture.create_buffer(64, 0x08, None);
    let source = SCRATCH + 0x1400;
    for index in 0..16 {
        fixture.write_u32(source + index * 4, 0x0102_0304 * (index as u32 + 1));
    }
    let status = fixture.call(
        "ID3D11_0101::Slot116",
        &[context, buffer, 0, 0, source, 0, 0, 0],
    );
    assert_eq!(
        status, S_OK,
        "UpdateSubresource1 is answered, not E_NOTIMPL"
    );
    let bytes = fixture
        .state
        .d3d11()
        .resource(buffer)
        .map(|record| record.bytes.clone())
        .expect("the buffer record");
    assert_eq!(bytes.len(), 64);
    assert_eq!(
        &bytes[..4],
        &0x0102_0304_u32.to_le_bytes(),
        "UpdateSubresource1 wrote through to the CPU mirror"
    );

    let status = fixture.call("ID3D11_0101::Slot117", &[context, buffer]);
    assert_eq!(status, S_OK, "DiscardResource is a hint, not an error");
    assert_eq!(
        fixture
            .state
            .d3d11()
            .resource(buffer)
            .map(|record| record.kind),
        Some(ResourceKind::Buffer),
        "a discard keeps the resource and its contents"
    );
}

#[test]
fn a_context_clear_view_clears_the_whole_view_only() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(4, 4);
    let status = fixture.call(
        "ID3D11_0100::Slot009",
        &[device, target, 0, SCRATCH + 0x200],
    );
    assert_eq!(status, S_OK, "CreateRenderTargetView");
    let view = fixture.read_u64(SCRATCH + 0x200);

    let color = SCRATCH + 0x300;
    for (index, value) in [0.25_f32, 0.5, 0.75, 1.0].iter().enumerate() {
        fixture.write_u32(color + (index as u64) * 4, value.to_bits());
    }
    // A rectangle request is refused rather than widened: clearing the whole
    // view would destroy pixels the guest asked to keep.
    let status = fixture.call(
        "ID3D11_0101::Slot132",
        &[context, view, color, SCRATCH + 0x380, 1],
    );
    assert_eq!(status, E_NOTIMPL, "a partial ClearView is refused");
    let status = fixture.call("ID3D11_0101::Slot132", &[context, view, color, 0, 0]);
    assert_eq!(status, S_OK, "ClearView clears the whole view");
}

#[test]
fn a_device_query_interfaces_idxgidevice() {
    let mut fixture = Fixture::new();
    let (device, _) = fixture.create_device();
    let iid = SCRATCH + 0x80;
    fixture
        .engine
        .mem_write(iid, &super::device::IID_IDXGI_DEVICE)
        .expect("write IID_IDXGIDevice");
    let status = fixture.call("ID3D11_0100::Slot000", &[device, iid, SCRATCH + 0x88]);
    assert_eq!(status, S_OK, "a device answers QueryInterface(IDXGIDevice)");
    let dxgi_device = fixture.read_u64(SCRATCH + 0x88);
    assert_ne!(dxgi_device, 0);
    // Its GetAdapter hands out an adapter object.
    let status = fixture.call("ID3D11_0119::Slot007", &[dxgi_device, SCRATCH + 0x90]);
    assert_eq!(status, S_OK);
    assert_ne!(fixture.read_u64(SCRATCH + 0x90), 0);
    // An IID the module cannot name is refused rather than faked.
    fixture
        .engine
        .mem_write(iid, &[0x5A_u8; 16])
        .expect("write an unknown IID");
    let status = fixture.call("ID3D11_0100::Slot000", &[device, iid, SCRATCH + 0x98]);
    assert_eq!(status, E_NOINTERFACE);
    assert_eq!(fixture.read_u64(SCRATCH + 0x98), 0);
}

/// A multisample 2D texture: `samples` samples per texel, one mip, one slice.
fn create_multisample_texture(fixture: &mut Fixture, width: u32, height: u32, samples: u32) -> u64 {
    let device = fixture.read_u64(SCRATCH);
    let desc = SCRATCH + 0x1200;
    fixture.write_u32(desc, width);
    fixture.write_u32(desc + 4, height);
    fixture.write_u32(desc + 8, 1);
    fixture.write_u32(desc + 12, 1);
    fixture.write_u32(desc + 16, FORMAT_R8G8B8A8_UNORM);
    fixture.write_u32(desc + 20, samples);
    fixture.write_u32(desc + 24, 0);
    fixture.write_u32(desc + 28, USAGE_DEFAULT);
    fixture.write_u32(desc + 32, 0x20);
    fixture.write_u32(desc + 36, 0);
    fixture.write_u32(desc + 40, 0);
    fixture.call("ID3D11_0100::Slot005", &[device, desc, 0, SCRATCH + 0x18])
}

#[test]
fn a_multisample_texture_keeps_every_sample_and_resolves_by_averaging() {
    use super::state::ResourceKind;

    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();

    // CreateTexture2D with SampleDesc.Count = 4: a real multisample texture.
    let status = create_multisample_texture(&mut fixture, 2, 1, 4);
    assert_eq!(status, S_OK, "a multisample texture is created");
    let source = fixture.read_u64(SCRATCH + 0x18);
    let record = fixture
        .state
        .d3d11()
        .resource(source)
        .expect("the texture record");
    assert_eq!(record.sample_count, 4);
    assert_eq!(record.kind, ResourceKind::Texture2D);
    assert_eq!(
        record.row_pitch(0),
        2 * 4 * 4,
        "a multisample row holds every sample of every texel"
    );
    assert_eq!(
        record.bytes.len(),
        2 * 4 * 4,
        "two texels, four samples each"
    );
    // GetDesc reports the sample count the guest asked for.
    let status = fixture.call("ID3D11_0104::Slot010", &[source, SCRATCH + 0x1400]);
    assert_eq!(status, S_OK);
    let mut desc = [0_u8; 4];
    fixture
        .engine
        .mem_read(SCRATCH + 0x1400 + 20, &mut desc)
        .expect("read the sample count");
    assert_eq!(u32::from_le_bytes(desc), 4);

    // Samples the guest never asks for are refused: D3D11 allows 2, 4 and 8.
    assert_eq!(
        create_multisample_texture(&mut fixture, 2, 1, 3),
        E_INVALIDARG,
        "three samples is not a multisample count"
    );

    // A single-sample destination of the same shape.
    let status = create_multisample_texture(&mut fixture, 2, 1, 1);
    assert_eq!(status, S_OK);
    let destination = fixture.read_u64(SCRATCH + 0x18);

    // Two texels of four 8-bit RGBA samples each, written into the source's
    // mirror: (0,0,0,255), (255,255,255,255), (0,0,0,255), (255,255,255,255)
    // resolves to (128,128,128,255).
    let mut samples = Vec::new();
    for texel in 0..2 {
        for sample in 0..4 {
            if (texel + sample) % 2 == 0 {
                samples.extend_from_slice(&[0, 0, 0, 255]);
            } else {
                samples.extend_from_slice(&[255, 255, 255, 255]);
            }
        }
    }
    let block = SCRATCH + 0x1600;
    fixture
        .engine
        .mem_write(block, &samples)
        .expect("write the samples");
    // UpdateSubresource(source, 0, pDstBox, block, row pitch, 0).
    let status = fixture.call(
        "ID3D11_0101::Slot048",
        &[context, source, 0, 0, block, (2 * 4 * 4) as u64, 0],
    );
    assert_eq!(status, S_OK, "UpdateSubresource");
    assert_eq!(
        fixture
            .state
            .d3d11()
            .resource(source)
            .map(|record| record.bytes.clone()),
        Some(samples),
        "the mirror holds one texel's samples contiguously"
    );

    // ResolveSubresource(destination, 0, source, 0, R8G8B8A8_UNORM).
    let status = fixture.call(
        "ID3D11_0101::Slot057",
        &[
            context,
            destination,
            0,
            source,
            0,
            u64::from(FORMAT_R8G8B8A8_UNORM),
        ],
    );
    assert_eq!(status, S_OK, "ResolveSubresource");
    let resolved = fixture
        .state
        .d3d11()
        .resource(destination)
        .map(|record| record.bytes.clone())
        .expect("the destination record");
    assert_eq!(
        resolved,
        vec![128, 128, 128, 255, 128, 128, 128, 255],
        "the resolve averages each texel's samples"
    );

    // A resolve between two single-sample textures is not a copy.
    let status = create_multisample_texture(&mut fixture, 2, 1, 1);
    assert_eq!(status, S_OK);
    let second = fixture.read_u64(SCRATCH + 0x18);
    assert_eq!(
        fixture.call(
            "ID3D11_0101::Slot057",
            &[
                context,
                second,
                0,
                destination,
                0,
                u64::from(FORMAT_R8G8B8A8_UNORM)
            ]
        ),
        E_INVALIDARG,
        "the source of a resolve must be multisampled"
    );
    // …and the destination must not be.
    assert_eq!(
        fixture.call(
            "ID3D11_0101::Slot057",
            &[
                context,
                source,
                0,
                source,
                0,
                u64::from(FORMAT_R8G8B8A8_UNORM)
            ]
        ),
        E_INVALIDARG,
        "the destination of a resolve must be single-sample"
    );
    let _ = device;
}

#[test]
fn a_hull_and_domain_shader_decode_and_lower_to_compute_pre_pass() {
    use crate::gpu::shader::{TranslateOptions, dxbc, hull};

    let vertex =
        dxbc::decode(&test_blob::flat_vertex_shader()).expect("the vertex fixture decodes");
    let hs = dxbc::decode(&test_blob::tri_hull_shader(2.0, 2.0, true))
        .expect("the hull fixture decodes");
    let ds = dxbc::decode(&test_blob::tri_domain_shader()).expect("the domain fixture decodes");

    let layout = hs.hull.as_ref().expect("hull layout decoded");
    assert_eq!(layout.input_control_points, 3);
    assert_eq!(layout.output_control_points, 3);
    assert_eq!(layout.fork_phases.len(), 2);
    assert!(!layout.control_point_phase.is_empty());
    assert_eq!(hs.patch_constants.len(), 4);

    let rows = hull::rows(&vertex, &hs, &ds).expect("row sizing succeeds");
    let options = TranslateOptions::default();
    let prefix = hull::prefix(&vertex, &hs, &rows, 4096, &options).expect("hull prefix lowers");
    assert!(prefix.control_point.is_some());
    assert_eq!(prefix.forks.len(), 2);
    assert_eq!(prefix.edge_factors.len(), 3);
    assert_eq!(prefix.inside_factors.len(), 1);

    let domain = hull::domain_stage(&prefix, &ds, 4096, &options).expect("domain stage lowers");
    assert!(domain.shader.msl_source.contains("kernel"));
    assert!(domain.passthrough.msl_source.contains("vertex"));
}

#[test]
fn a_hull_and_domain_shader_tessellate_a_triangle_patch_passthrough() {
    assert_a_triangle_patch_tessellates(2.0, 2.0, false, [255, 0, 0, 255]);
}

#[test]
fn a_hull_and_domain_shader_tessellate_a_triangle_patch_with_cp_phase() {
    assert_a_triangle_patch_tessellates(2.0, 2.0, true, [255, 0, 0, 255]);
}

#[test]
fn a_zero_tess_factor_culls_the_patch_and_draws_nothing() {
    assert_a_triangle_patch_tessellates(0.0, 0.0, false, [0, 0, 0, 255]);
}

fn assert_a_triangle_patch_tessellates(
    edge_factor: f32,
    inside_factor: f32,
    with_control_point_phase: bool,
    expected_center: [u8; 4],
) {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(64, 64);
    let status = fixture.call("ID3D11_0100::Slot009", &[device, target, 0, SCRATCH + 0x28]);
    assert_eq!(status, S_OK, "CreateRenderTargetView must succeed");
    let view = fixture.read_u64(SCRATCH + 0x28);

    let vertex = test_blob::flat_vertex_shader();
    let pixel = test_blob::solid_pixel_shader();
    let hull_blob =
        test_blob::tri_hull_shader(edge_factor, inside_factor, with_control_point_phase);
    let domain_blob = test_blob::tri_domain_shader();
    let vertex_address = SCRATCH + 0x3000;
    let pixel_address = SCRATCH + 0x3200;
    let hull_address = SCRATCH + 0x3400;
    let domain_address = SCRATCH + 0x3800;

    let vertex_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot012",
        &vertex,
        vertex_address,
        SCRATCH + 0x30,
    );
    let pixel_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot015",
        &pixel,
        pixel_address,
        SCRATCH + 0x38,
    );
    let hull_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot016",
        &hull_blob,
        hull_address,
        SCRATCH + 0x48,
    );
    let domain_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot017",
        &domain_blob,
        domain_address,
        SCRATCH + 0x50,
    );

    let layout = create_position_layout(&mut fixture, &vertex, vertex_address);
    // One CW triangle patch covering the centre of the target.
    let mut verts = Vec::new();
    for [x, y, z] in [[-0.5_f32, -0.5, 0.0], [0.0, 0.5, 0.0], [0.5, -0.5, 0.0]] {
        for value in [x, y, z] {
            verts.extend_from_slice(&value.to_le_bytes());
        }
    }
    let vertex_buffer = fixture.create_buffer(36, 0, Some(&verts));

    fixture.call("ID3D11_0101::Slot017", &[context, layout]);
    let strides = SCRATCH + 0xF00;
    let offsets = SCRATCH + 0xF08;
    fixture.write_u32(strides, 12);
    fixture.write_u32(offsets, 0);
    let buffers = SCRATCH + 0xF10;
    fixture.write_u64(buffers, vertex_buffer);
    fixture.call(
        "ID3D11_0101::Slot018",
        &[context, 0, 1, buffers, strides, offsets],
    );
    // `D3D11_PRIMITIVE_TOPOLOGY_3_CONTROL_POINT_PATCHLIST` = 35.
    fixture.call("ID3D11_0101::Slot024", &[context, 35]);
    fixture.call("ID3D11_0101::Slot011", &[context, vertex_shader]);
    fixture.call("ID3D11_0101::Slot009", &[context, pixel_shader]);
    fixture.call("ID3D11_0101::Slot060", &[context, hull_shader, 0, 0]);
    fixture.call("ID3D11_0101::Slot064", &[context, domain_shader, 0, 0]);
    fixture.write_u64(SCRATCH + 0xF30, view);
    fixture.call("ID3D11_0101::Slot033", &[context, 1, SCRATCH + 0xF30, 0]);
    let colour = SCRATCH + 0xF60;
    fixture.write_u32(colour, 0);
    fixture.write_u32(colour + 4, 0);
    fixture.write_u32(colour + 8, 0);
    fixture.write_u32(colour + 12, 0x3F80_0000);
    assert_eq!(
        fixture.call("ID3D11_0101::Slot050", &[context, view, colour]),
        0
    );
    // `Draw(3, 0)`: one 3-control-point patch.
    let status = fixture.call("ID3D11_0101::Slot013", &[context, 3, 0]);
    assert_eq!(status, 0, "Draw must succeed");

    if !crate::gpu::gpu_device_created() {
        return;
    }
    let renderer = fixture
        .state
        .d3d11()
        .take_renderer()
        .expect("the GPU replay exists after a draw");
    assert!(
        renderer.tessellation_refusals.is_empty(),
        "no tessellation refusals: {:?}",
        renderer.tessellation_refusals
    );
    assert!(
        !renderer.tessellation_plans.is_empty(),
        "the draw lowered the hull prefix (refusals: {:?})",
        renderer.tessellation_refusals
    );
    let mut pixels = vec![0_u8; 64 * 64 * 4];
    let texture = &renderer
        .textures
        .get(&target)
        .expect("the target's texture");
    texture
        .get_bytes(0, 0, 0, 64, 64, &mut pixels, 64 * 4)
        .expect("read the target back");
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let start = (y * 64 + x) * 4;
        pixels[start..start + 4].try_into().unwrap_or([0; 4])
    };
    assert_eq!(
        pixel(32, 32),
        expected_center,
        "centre pixel matches tessellated patch expectation"
    );
    assert_eq!(
        pixel(0, 0),
        [0, 0, 0, 255],
        "corner stays at the clear colour"
    );
}

/// `CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS)` succeeds and reports
/// `ConstantBufferOffsetting`, the capability Qt's RHI smoke test requires.
#[test]
fn d3d11_options_report_constant_buffer_offsetting() {
    let mut fixture = Fixture::new();
    let (device, _) = fixture.create_device();
    let data = SCRATCH + 0xA00;
    fixture
        .engine
        .mem_write(data, &[0xAA_u8; 56])
        .expect("poison the output struct");
    // CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS = 5, data, 56).
    let status = fixture.call("ID3D11_0100::Slot033", &[device, 5, data, 56]);
    assert_eq!(status, S_OK);
    let options = fixture.read_bytes(data, 56);
    let flags: Vec<u32> = options
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes(chunk.try_into().expect("4 bytes")))
        .collect();
    // Only the eighth BOOL, ConstantBufferOffsetting, is set.
    let mut expected = [0_u32; 14];
    expected[7] = 1;
    assert_eq!(flags, expected);
    let status = fixture.call("ID3D11_0100::Slot033", &[device, 5, data, 52]);
    assert_eq!(status, E_INVALIDARG, "a short struct is refused");
}

/// `VSSetConstantBuffers1` records each window's start as a byte offset, and
/// the plain `VSSetConstantBuffers` clears it again.
#[test]
fn set_constant_buffers1_records_byte_offsets() {
    let mut fixture = Fixture::new();
    let (_, context) = fixture.create_device();
    let buffers = SCRATCH + 0xB00;
    let first = SCRATCH + 0xB40;
    let counts = SCRATCH + 0xB80;
    fixture.write_u64(buffers, 0x1111);
    fixture.write_u64(buffers + 8, 0x2222);
    fixture.write_u32(first, 16);
    fixture.write_u32(first + 4, 32);
    fixture.write_u32(counts, 16);
    fixture.write_u32(counts + 4, 16);
    // VSSetConstantBuffers1(StartSlot 1, NumBuffers 2, pp, pFirst, pNum).
    fixture.call(
        "ID3D11_0101::Slot119",
        &[context, 1, 2, buffers, first, counts],
    );
    let bindings = &fixture
        .state
        .d3d11()
        .context(context)
        .expect("context")
        .bindings;
    assert_eq!(bindings.constant_buffers[0], [0, 0x1111, 0x2222]);
    assert_eq!(bindings.constant_offsets[0], [0, 256, 512]);
    // VSSetConstantBuffers(StartSlot 2, NumBuffers 1, pp): slot 2 binds whole.
    fixture.call("ID3D11_0101::Slot007", &[context, 2, 1, buffers]);
    let bindings = &fixture
        .state
        .d3d11()
        .context(context)
        .expect("context")
        .bindings;
    assert_eq!(bindings.constant_offsets[0], [0, 256, 0]);
}

/// `CheckFeatureSupport(D3D11_FEATURE_THREADING)` fills both 4-byte BOOLs and
/// refuses the old 4-byte size.
#[test]
fn threading_feature_writes_its_eight_byte_struct() {
    let mut fixture = Fixture::new();
    let (device, _) = fixture.create_device();
    let data = SCRATCH + 0xA80;
    fixture
        .engine
        .mem_write(data, &[0xAA_u8; 8])
        .expect("poison the output struct");
    let status = fixture.call("ID3D11_0100::Slot033", &[device, 0, data, 8]);
    assert_eq!(status, S_OK);
    assert_eq!(fixture.read_bytes(data, 8), [0_u8; 8]);
    let status = fixture.call("ID3D11_0100::Slot033", &[device, 0, data, 4]);
    assert_eq!(status, E_INVALIDARG);
}

/// `DXGI_FORMAT_R32G32B32A32_FLOAT`.
const FORMAT_R32G32B32A32_FLOAT: u32 = 2;
/// `DXGI_FORMAT_R32G32_FLOAT`.
const FORMAT_R32G32_FLOAT: u32 = 16;

/// A two-element `TEXCOORD` input layout, bound with a matching vertex buffer,
/// then a draw through the Qt-Quick-style shader pair. `element` is one
/// attribute's byte size: the two elements sit back to back in slot 0.
/// One `D3D11_INPUT_ELEMENT_DESC` the harness writes for a `TEXCOORD` input.
struct TexcoordElement {
    format: u32,
    slot: u32,
    offset: u32,
}

/// Draw three vertices through the texcoord shader with the layout `elements`
/// declares and one vertex buffer per `strides` entry, bound in slot order.
fn draw_texcoord_layout(elements: &[TexcoordElement], strides: &[u32]) -> Fixture {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(64, 64);
    let status = fixture.call("ID3D11_0100::Slot009", &[device, target, 0, SCRATCH + 0x28]);
    assert_eq!(status, S_OK, "CreateRenderTargetView must succeed");
    let view = fixture.read_u64(SCRATCH + 0x28);
    let vertex = test_blob::texcoord_vertex_shader();
    let vertex_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot012",
        &vertex,
        SCRATCH + 0xA00,
        SCRATCH + 0x30,
    );
    let pixel = test_blob::pixel_shader();
    let pixel_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot015",
        &pixel,
        SCRATCH + 0xC00,
        SCRATCH + 0x38,
    );
    // Diagnostic: did the vertex blob translate at all?
    let record = fixture.state.d3d11().shader(vertex_shader);
    let program_ok = record
        .map(|record| record.program.is_some())
        .unwrap_or(false);
    assert!(program_ok, "the vertex blob must translate to a program");
    let descriptors = SCRATCH + 0xE00;
    let semantic = SCRATCH + 0xE80;
    fixture
        .engine
        .mem_write(semantic, b"TEXCOORD\0")
        .expect("write the semantic");
    let element_size = 32_u64;
    for (index, element) in elements.iter().enumerate() {
        let descriptor = descriptors + u64::try_from(index).unwrap_or(0) * element_size;
        fixture.write_u64(descriptor, semantic);
        fixture.write_u32(descriptor + 8, u32::try_from(index).unwrap_or(0));
        fixture.write_u32(descriptor + 12, element.format);
        fixture.write_u32(descriptor + 16, element.slot);
        fixture.write_u32(descriptor + 20, element.offset);
        fixture.write_u32(descriptor + 24, 0);
        fixture.write_u32(descriptor + 28, 0);
    }
    let status = fixture.call(
        "ID3D11_0100::Slot011",
        &[
            device,
            descriptors,
            u64::try_from(elements.len()).unwrap_or(0),
            SCRATCH + 0xA00,
            vertex.len() as u64,
            SCRATCH + 0x40,
        ],
    );
    assert_eq!(status, S_OK, "CreateInputLayout must succeed");
    let layout = fixture.read_u64(SCRATCH + 0x40);
    // Three vertices per buffer, every component `0.5`. The strides, offsets
    // and buffer-pointer arrays sit above the regions `create_buffer` writes
    // and below the view pointer.
    let mut handles = Vec::new();
    for stride in strides {
        let vertex_bytes = (*stride).saturating_mul(3);
        let values = vec![0.5_f32; usize::try_from(vertex_bytes / 4).unwrap_or(0)];
        let mut bytes = Vec::new();
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let buffer = fixture.create_buffer(vertex_bytes, 0, Some(&bytes));
        handles.push(buffer);
    }
    let strides_list = SCRATCH + 0xF00;
    let offsets_list = SCRATCH + 0xF10;
    let buffer_list = SCRATCH + 0xF20;
    for (slot, stride) in strides.iter().enumerate() {
        let slot = u64::try_from(slot).unwrap_or(0);
        fixture.write_u32(strides_list + slot * 4, *stride);
        fixture.write_u32(offsets_list + slot * 4, 0);
        if let Some(buffer) = handles.get(usize::try_from(slot).unwrap_or(0)) {
            fixture.write_u64(buffer_list + slot * 8, *buffer);
        }
    }
    fixture.call("ID3D11_0101::Slot017", &[context, layout]);
    fixture.call(
        "ID3D11_0101::Slot018",
        &[
            context,
            0,
            u64::try_from(strides.len()).unwrap_or(0),
            buffer_list,
            strides_list,
            offsets_list,
        ],
    );
    fixture.call("ID3D11_0101::Slot024", &[context, 4]);
    fixture.call("ID3D11_0101::Slot011", &[context, vertex_shader]);
    fixture.call("ID3D11_0101::Slot009", &[context, pixel_shader]);
    fixture.write_u64(SCRATCH + 0xF30, view);
    fixture.call("ID3D11_0101::Slot033", &[context, 1, SCRATCH + 0xF30, 0]);
    let viewport = SCRATCH + 0xF40;
    fixture.write_u32(viewport, 0);
    fixture.write_u32(viewport + 4, 0);
    fixture.write_u32(viewport + 8, 64);
    fixture.write_u32(viewport + 12, 64);
    fixture.write_u32(viewport + 16, 0);
    fixture.write_u32(viewport + 20, 0x3F80_0000);
    fixture.call("ID3D11_0101::Slot044", &[context, 1, viewport]);
    let status = fixture.call("ID3D11_0101::Slot013", &[context, 3, 0]);
    assert_eq!(status, 0, "Draw must succeed");
    // A refused pipeline creation is only logged on the submission path; replay
    // the same draw through the renderer so the refusal surfaces as a value.
    if crate::gpu::gpu_device_created() {
        let mut renderer = fixture
            .state
            .d3d11()
            .take_renderer()
            .expect("the GPU replay exists after a draw");
        let bindings = fixture
            .state
            .d3d11()
            .context(context)
            .expect("the context")
            .bindings
            .clone();
        let args = super::state::DrawArgs {
            vertex_count: 3,
            vertex_start: 0,
            start_index: 0,
            index_count: 3,
            instance_count: 1,
            first_instance: 0,
            indexed: false,
        };
        let command = super::state::Command::Draw {
            bindings: Box::new(bindings),
            args,
        };
        let outcome = renderer.submit(&[command], fixture.state.d3d11());
        if let Err(error) = &outcome {
            panic!("the draw's submission failed: {error}");
        }
        assert_eq!(
            renderer.pipeline_count(),
            1,
            "the draw compiled a render pipeline"
        );
        fixture.state.d3d11().restore_renderer(renderer);
    }
    fixture
}

fn draw_two_texcoord_elements(format: u32, element: u32) -> Fixture {
    draw_texcoord_layout(
        &[
            TexcoordElement {
                format,
                slot: 0,
                offset: 0,
            },
            TexcoordElement {
                format,
                slot: 0,
                offset: element,
            },
        ],
        &[element * 2],
    )
}

/// A `float4` shader input may be fed by an `R32G32B32A32_FLOAT` element: the
/// pipeline carries the attribute the shader reads.
#[test]
fn a_float4_texcoord_layout_feeds_the_vertex_shader() {
    draw_two_texcoord_elements(FORMAT_R32G32B32A32_FLOAT, 16);
}

/// Qt names every vertex input `TEXCOORD<n>` and feeds it from an
/// `R32G32_FLOAT` element: Metal fills the missing components with 0,0,1, but
/// the pipeline must still declare the attribute, so an unmapped `DXGI_FORMAT`
/// may not cost the whole vertex descriptor.
#[test]
fn a_float2_texcoord_layout_feeds_a_float4_shader_input() {
    draw_two_texcoord_elements(FORMAT_R32G32_FLOAT, 8);
}

/// A vertex buffer bound on a slot no input element uses has no fetch, so the
/// Metal vertex descriptor may not keep a layout for it: Metal aborts a
/// descriptor whose buffer layout carries a stride no attribute points at.
/// Audacity binds a stride-4 second stream its layout never fetches from.
#[test]
fn a_buffer_bound_on_an_unused_slot_keeps_the_pipeline_compiling() {
    draw_texcoord_layout(
        &[
            TexcoordElement {
                format: FORMAT_R32G32B32A32_FLOAT,
                slot: 0,
                offset: 0,
            },
            TexcoordElement {
                format: FORMAT_R32G32B32A32_FLOAT,
                slot: 0,
                offset: 16,
            },
        ],
        // Slot 1 is bound with the stride-4 single `uint` Audacity binds, and
        // no element names it.
        &[32, 4],
    );
}

/// A two-slot layout fetches each attribute from its own `InputSlot`:
/// `TEXCOORD0` from the slot-0 buffer, `TEXCOORD1` from the slot-1 buffer.
#[test]
fn a_two_slot_layout_fetches_each_attribute_from_its_own_slot() {
    draw_texcoord_layout(
        &[
            TexcoordElement {
                format: FORMAT_R32G32B32A32_FLOAT,
                slot: 0,
                offset: 0,
            },
            TexcoordElement {
                format: FORMAT_R32G32B32A32_FLOAT,
                slot: 1,
                offset: 0,
            },
        ],
        &[16, 16],
    );
}

/// A `float`-typed shader input fed by an `R32_UINT` element is legal D3D11:
/// the fetched integer converts numerically to float (`5` reaches the shader
/// as `5.0`). The Metal descriptor declares `UInt` because the layout alone
/// decides, so the vertex shader is re-lowered to declare the fetch's type
/// and convert in-shader.
#[test]
fn a_float_input_fed_by_a_uint_element_still_compiles_a_pipeline() {
    let mut fixture = draw_texcoord_layout(
        &[
            TexcoordElement {
                // `DXGI_FORMAT_R32_UINT`, which `formats::vertex_format` maps.
                format: 42,
                slot: 0,
                offset: 0,
            },
            TexcoordElement {
                format: FORMAT_R32G32B32A32_FLOAT,
                slot: 0,
                offset: 16,
            },
        ],
        &[32],
    );
    if !crate::gpu::gpu_device_created() {
        return;
    }
    let renderer = fixture
        .state
        .d3d11()
        .take_renderer()
        .expect("the GPU replay exists after a draw");
    assert_eq!(
        renderer.vertex_variants.len(),
        1,
        "the uint-fed draw re-lowered its vertex shader for its layout"
    );
    fixture.state.d3d11().restore_renderer(renderer);
}

/// Every float/uint vertex format a Qt 6 RHI layout declares maps to a Metal
/// vertex format, so an unmapped member of the family can never again drop a
/// whole descriptor.
#[test]
fn the_float_vertex_formats_qt_uses_all_map_to_metal() {
    use super::formats::vertex_format;
    // R32G32B32A32_FLOAT, R32G32B32_FLOAT, R32G32_FLOAT, R32_FLOAT, R32_UINT.
    for format in [2, 6, 16, 41, 42] {
        assert!(
            vertex_format(format).is_some(),
            "DXGI format {format} has no Metal vertex format"
        );
    }
}

/// A draw whose input layout is bound but whose vertex buffers are unbound is
/// D3D11's zero-fetch shape, not a failed submission: the pipeline must declare
/// the `float4` inputs the shader reads, fed from the zero pool, or Metal
/// refuses it and every draw of the frame fails with it.
#[test]
fn a_draw_without_vertex_buffers_still_compiles_a_pipeline() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(64, 64);
    let status = fixture.call("ID3D11_0100::Slot009", &[device, target, 0, SCRATCH + 0x28]);
    assert_eq!(status, S_OK, "CreateRenderTargetView must succeed");
    let view = fixture.read_u64(SCRATCH + 0x28);
    let vertex = test_blob::texcoord_vertex_shader();
    let vertex_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot012",
        &vertex,
        SCRATCH + 0xA00,
        SCRATCH + 0x30,
    );
    let pixel = test_blob::pixel_shader();
    let pixel_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot015",
        &pixel,
        SCRATCH + 0xC00,
        SCRATCH + 0x38,
    );
    // The layout the draw names, with the two `TEXCOORD` elements it declares.
    let elements = SCRATCH + 0xE00;
    let semantic = SCRATCH + 0xE80;
    fixture
        .engine
        .mem_write(semantic, b"TEXCOORD\0")
        .expect("write the semantic");
    for index in 0..2_u64 {
        let element = elements + index * 32;
        fixture.write_u64(element, semantic);
        fixture.write_u32(element + 8, u32::try_from(index).unwrap_or(0));
        fixture.write_u32(element + 12, FORMAT_R32G32B32A32_FLOAT);
        fixture.write_u32(element + 16, 0);
        fixture.write_u32(element + 20, u32::try_from(index * 16).unwrap_or(0));
        fixture.write_u32(element + 24, 0);
        fixture.write_u32(element + 28, 0);
    }
    let status = fixture.call(
        "ID3D11_0100::Slot011",
        &[
            device,
            elements,
            2,
            SCRATCH + 0xA00,
            vertex.len() as u64,
            SCRATCH + 0x40,
        ],
    );
    assert_eq!(status, S_OK, "CreateInputLayout must succeed");
    let layout = fixture.read_u64(SCRATCH + 0x40);
    fixture.call("ID3D11_0101::Slot017", &[context, layout]);
    fixture.call("ID3D11_0101::Slot024", &[context, 4]);
    fixture.call("ID3D11_0101::Slot011", &[context, vertex_shader]);
    fixture.call("ID3D11_0101::Slot009", &[context, pixel_shader]);
    fixture.write_u64(SCRATCH + 0xF30, view);
    fixture.call("ID3D11_0101::Slot033", &[context, 1, SCRATCH + 0xF30, 0]);
    let status = fixture.call("ID3D11_0101::Slot013", &[context, 3, 0]);
    assert_eq!(status, 0, "Draw must succeed");
    if !crate::gpu::gpu_device_created() {
        return;
    }
    let mut renderer = fixture
        .state
        .d3d11()
        .take_renderer()
        .expect("the GPU replay exists after a draw");
    let bindings = fixture
        .state
        .d3d11()
        .context(context)
        .expect("the context")
        .bindings
        .clone();
    let command = super::state::Command::Draw {
        bindings: Box::new(bindings),
        args: super::state::DrawArgs {
            vertex_count: 3,
            vertex_start: 0,
            start_index: 0,
            index_count: 3,
            instance_count: 1,
            first_instance: 0,
            indexed: false,
        },
    };
    let outcome = renderer.submit(&[command], fixture.state.d3d11());
    if let Err(error) = &outcome {
        panic!("the draw's submission failed: {error}");
    }
    assert_eq!(
        renderer.pipeline_count(),
        1,
        "the zero-fetch draw compiled a render pipeline"
    );
    fixture.state.d3d11().restore_renderer(renderer);
}

/// The mirror shape: a vertex buffer bound but no input layout. D3D11 answers
/// such a draw with zero-filled fetches too, so the pipeline carries the
/// shader's inputs the same way and the draw is not refused.
#[test]
fn a_draw_without_an_input_layout_still_compiles_a_pipeline() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    let target = fixture.create_render_target_texture(64, 64);
    let status = fixture.call("ID3D11_0100::Slot009", &[device, target, 0, SCRATCH + 0x28]);
    assert_eq!(status, S_OK, "CreateRenderTargetView must succeed");
    let view = fixture.read_u64(SCRATCH + 0x28);
    let vertex = test_blob::texcoord_vertex_shader();
    let vertex_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot012",
        &vertex,
        SCRATCH + 0xA00,
        SCRATCH + 0x30,
    );
    let pixel = test_blob::pixel_shader();
    let pixel_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot015",
        &pixel,
        SCRATCH + 0xC00,
        SCRATCH + 0x38,
    );
    let stride = 32_u32;
    let vertex_bytes = stride * 3;
    let vertex_buffer =
        fixture.create_buffer(vertex_bytes, 0, Some(&vec![0_u8; vertex_bytes as usize]));
    fixture.write_u64(SCRATCH + 0xF10, vertex_buffer);
    fixture.write_u32(SCRATCH + 0xF00, stride);
    fixture.write_u32(SCRATCH + 0xF08, 0);
    fixture.call(
        "ID3D11_0101::Slot018",
        &[
            context,
            0,
            1,
            SCRATCH + 0xF10,
            SCRATCH + 0xF00,
            SCRATCH + 0xF08,
        ],
    );
    fixture.call("ID3D11_0101::Slot024", &[context, 4]);
    fixture.call("ID3D11_0101::Slot011", &[context, vertex_shader]);
    fixture.call("ID3D11_0101::Slot009", &[context, pixel_shader]);
    fixture.write_u64(SCRATCH + 0xF30, view);
    fixture.call("ID3D11_0101::Slot033", &[context, 1, SCRATCH + 0xF30, 0]);
    let status = fixture.call("ID3D11_0101::Slot013", &[context, 3, 0]);
    assert_eq!(status, 0, "Draw must succeed");
    if !crate::gpu::gpu_device_created() {
        return;
    }
    let mut renderer = fixture
        .state
        .d3d11()
        .take_renderer()
        .expect("the GPU replay exists after a draw");
    let bindings = fixture
        .state
        .d3d11()
        .context(context)
        .expect("the context")
        .bindings
        .clone();
    let command = super::state::Command::Draw {
        bindings: Box::new(bindings),
        args: super::state::DrawArgs {
            vertex_count: 3,
            vertex_start: 0,
            start_index: 0,
            index_count: 3,
            instance_count: 1,
            first_instance: 0,
            indexed: false,
        },
    };
    let outcome = renderer.submit(&[command], fixture.state.d3d11());
    if let Err(error) = &outcome {
        panic!("the draw's submission failed: {error}");
    }
    assert_eq!(
        renderer.pipeline_count(),
        1,
        "the zero-fetch draw compiled a render pipeline"
    );
    fixture.state.d3d11().restore_renderer(renderer);
}

/// A view whose format is a family member of the backbuffer's but not its twin
/// still binds and draws.
///
/// Qt Quick asks its swap chain for `R8G8B8A8_UNORM` and creates the
/// render-target view for `GetBuffer`'s texture with that same format. WIE
/// models every backbuffer's texels as the presenter's `Bgra8Unorm`, so the
/// pipeline has to be compiled against the target's format — a pipeline built
/// for the view's format would bind, and Metal would refuse it against the
/// render pass opened on the backbuffer (`pipeline colour format does not
/// match the render pass`).
#[test]
fn a_view_format_from_the_backbuffer_family_still_binds_a_pipeline() {
    let mut fixture = Fixture::new();
    let (device, context) = fixture.create_device();
    // A host without Metal skips the GPU assertions; the handlers still ran.
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return;
    };
    let target = std::sync::Arc::new(
        crate::gpu::RenderTarget::new(gpu, 64, 64).expect("a swap chain target"),
    );
    // The texture `GetBuffer` hands out: a swap chain backbuffer whose texels
    // are the presenter's `Bgra8Unorm` (`DXGI_FORMAT_B8G8R8A8_UNORM`).
    let texture = 0xC0DE_0001;
    fixture.state.d3d11().insert_resource(
        texture,
        super::state::ResourceRecord {
            format: super::formats::DXGI_B8G8R8A8_UNORM,
            bind: 0x20 | 0x8,
            width: 64,
            height: 64,
            swap_chain: Some(super::state::SwapChainBacking {
                chain: 0xC0DE,
                buffer: 0,
                target,
            }),
            ..super::state::ResourceRecord::new(ResourceKind::Texture2D)
        },
    );
    // The view the guest creates on it names `R8G8B8A8_UNORM` — the same
    // 8-bit-per-channel family, not the same format.
    let desc = SCRATCH + 0x120;
    fixture.write_u32(desc, FORMAT_R8G8B8A8_UNORM);
    fixture.write_u32(desc + 4, 4); // D3D11_RTV_DIMENSION_TEXTURE2D
    fixture.write_u32(desc + 8, 0);
    let status = fixture.call(
        "ID3D11_0100::Slot009",
        &[device, texture, desc, SCRATCH + 0x28],
    );
    assert_eq!(status, S_OK, "CreateRenderTargetView must succeed");
    let view = fixture.read_u64(SCRATCH + 0x28);
    let vertex = test_blob::texcoord_vertex_shader();
    let vertex_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot012",
        &vertex,
        SCRATCH + 0xA00,
        SCRATCH + 0x30,
    );
    let pixel = test_blob::pixel_shader();
    let pixel_shader = create_shader(
        &mut fixture,
        "ID3D11_0100::Slot015",
        &pixel,
        SCRATCH + 0xC00,
        SCRATCH + 0x38,
    );
    fixture.call("ID3D11_0101::Slot011", &[context, vertex_shader]);
    fixture.call("ID3D11_0101::Slot009", &[context, pixel_shader]);
    fixture.write_u64(SCRATCH + 0xF30, view);
    fixture.call("ID3D11_0101::Slot033", &[context, 1, SCRATCH + 0xF30, 0]);
    let status = fixture.call("ID3D11_0101::Slot013", &[context, 3, 0]);
    assert_eq!(status, 0, "Draw must succeed");
    let mut renderer = fixture
        .state
        .d3d11()
        .take_renderer()
        .expect("the GPU replay exists after a draw");
    let bindings = fixture
        .state
        .d3d11()
        .context(context)
        .expect("the context")
        .bindings
        .clone();
    let command = super::state::Command::Draw {
        bindings: Box::new(bindings),
        args: super::state::DrawArgs {
            vertex_count: 3,
            vertex_start: 0,
            start_index: 0,
            index_count: 3,
            instance_count: 1,
            first_instance: 0,
            indexed: false,
        },
    };
    let outcome = renderer.submit(&[command], fixture.state.d3d11());
    if let Err(error) = &outcome {
        panic!("the draw's submission failed: {error}");
    }
    assert_eq!(
        renderer.pipeline_count(),
        1,
        "the draw compiled a render pipeline against the backbuffer's format"
    );
    fixture.state.d3d11().restore_renderer(renderer);
}

/// Map a dynamic buffer, write `contents` at `at`, and unmap it; the block.
fn write_dynamic(fixture: &mut Fixture, buffer: u64, map: u64, at: u64, contents: &[u8]) -> u64 {
    let context = fixture.read_u64(SCRATCH + 16);
    let out = SCRATCH + 0x600;
    let status = fixture.call("ID3D11_0101::Slot014", &[context, buffer, 0, map, 0, out]);
    assert_eq!(status, S_OK, "Map must succeed");
    let block = fixture.read_u64(out);
    fixture
        .engine
        .mem_write(block + at, contents)
        .expect("write through the mapped pointer");
    fixture.call("ID3D11_0101::Slot015", &[context, buffer, 0]);
    block
}

/// A draw copies the bytes it reads out of a mapped dynamic buffer, a map that
/// does not overwrite adds to them, and a copy sees all of them.
#[test]
fn a_dynamic_buffer_gives_each_command_the_bytes_it_reads() {
    const STRIDE: u64 = 32;
    let element = |offset| TexcoordElement {
        format: FORMAT_R32G32B32A32_FLOAT,
        slot: 0,
        offset,
    };
    let mut fixture = draw_texcoord_layout(&[element(0), element(16)], &[32]);
    let context = fixture.read_u64(SCRATCH + 16);
    let buffer = fixture.create_buffer(1 << 10, 1, None);
    fixture
        .state
        .d3d11()
        .resource_mut(buffer)
        .expect("the buffer record")
        .usage = 2;
    let (discard, no_overwrite) = (4, 5);
    let block = write_dynamic(&mut fixture, buffer, discard, 0, &[7; 96]);
    let list = SCRATCH + 0xF00;
    fixture.write_u64(list + 0x20, buffer);
    fixture.write_u32(list, 32);
    fixture.write_u32(list + 0x10, 0);
    fixture.call(
        "ID3D11_0101::Slot018",
        &[context, 0, 1, list + 0x20, list, list + 0x10],
    );
    fixture.call("ID3D11_0101::Slot013", &[context, 3, 0]);
    let copied = |fixture: &mut Fixture| {
        let record = fixture.state.d3d11().resource(buffer);
        record.expect("the buffer record").block.copied.clone()
    };
    let has_gpu = crate::gpu::gpu_device_created();
    if has_gpu {
        assert_eq!(copied(&mut fixture), 0..96, "three vertices are read");
    }
    let again = write_dynamic(&mut fixture, buffer, no_overwrite, STRIDE * 8, &[9; 96]);
    assert_eq!(again, block, "the maps share one block");
    fixture.call("ID3D11_0101::Slot013", &[context, 3, 8]);
    if has_gpu {
        assert_eq!(copied(&mut fixture), 256..352, "vertices 8 to 10 are read");
    }

    let whole = fixture.create_buffer(1 << 10, 0, None);
    fixture.call("ID3D11_0101::Slot047", &[context, whole, buffer]);
    let bytes = &fixture
        .state
        .d3d11()
        .resource(whole)
        .expect("the copy")
        .bytes;
    assert_eq!(bytes[..96], [7; 96], "the discard's bytes are kept");
    assert_eq!(bytes[256..352], [9; 96], "beside the later ones");
}

/// The 11.1 blend state differs from the base one by the logic-op fields:
/// the same state in both forms reads the same, and a logic op is refused.
#[test]
fn a_blend_state_of_11_1_is_read_with_its_own_layout() {
    let mut fixture = Fixture::new();
    let (device, _) = fixture.create_device();
    let (base, extended) = (SCRATCH + 0x200, SCRATCH + 0x400);
    // Enabled: source alpha, inverse source alpha, add; alpha one, zero, add.
    let blend = [1, 5, 6, 1, 2, 1, 1];
    for (at, words) in [
        (base, [&blend[..], &[0xF]].concat()),
        (extended, [&[1, 0], &blend[1..], &[4, 0xF]].concat()),
    ] {
        for (index, word) in (0u64..).zip([0, 0].into_iter().chain(words)) {
            fixture.write_u32(at + index * 4, word);
        }
    }
    let out = SCRATCH + 0x18;
    let status = fixture.call("ID3D11_0100::Slot020", &[device, base, out]);
    assert_eq!(status, 0);
    let expected = fixture.read_u64(out);
    let status = fixture.call("ID3D11_0100::Slot045", &[device, extended, out]);
    assert_eq!(status, 0);
    let made = fixture.read_u64(out);
    let states = fixture.state.d3d11();
    let expected = states.state(expected).map(|state| format!("{state:?}"));
    assert!(expected.is_some());
    assert_eq!(
        states.state(made).map(|state| format!("{state:?}")),
        expected
    );

    fixture.write_u32(extended + 12, 1); // LogicOpEnable
    let status = fixture.call("ID3D11_0100::Slot045", &[device, extended, out]);
    assert_eq!(status, 0x8007_0057);
}
