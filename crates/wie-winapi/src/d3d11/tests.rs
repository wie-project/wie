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
        &[context, buffer, 0, 2, SCRATCH + 0x600],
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
    // update names a sub-rectangle the whole-subresource copy would overwrite,
    // so it is refused and the mirror keeps what it held.
    let box_ptr = SCRATCH + 0x7C0;
    let status = fixture.call(
        "ID3D11_0101::Slot048",
        &[context, buffer, 0, box_ptr, source, 8, 8],
    );
    assert_eq!(status, E_NOTIMPL, "a boxed UpdateSubresource is refused");
    assert_eq!(
        fixture
            .state
            .d3d11()
            .resource(buffer)
            .map(|record| record.bytes.clone()),
        Some(vec![0_u8; 8]),
        "the refused update left the mirror alone"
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
        &[device, address, bytecode.len() as u64, 0, 0, SCRATCH + 0x18],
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
        &[device, address, garbage.len() as u64, 0, 0, SCRATCH + 0x18],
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
            0,
            SCRATCH + 0x30,
        ],
    );
    assert_eq!(status, S_OK);
    let status = fixture.call(
        "ID3D11_0100::Slot015",
        &[
            device,
            pixel_address,
            pixel.len() as u64,
            0,
            0,
            SCRATCH + 0x38,
        ],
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
            0,
            SCRATCH + 0x48,
        ],
    );
    assert_eq!(status, S_OK, "CreateComputeShader must succeed");
    let compute_shader = fixture.read_u64(SCRATCH + 0x48);
    assert_eq!(
        fixture.call("ID3D11_0101::Slot067", &[context, compute_shader]),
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
        fixture.call("ID3D11_0101::Slot106", &[deferred, 0, SCRATCH + 0x58]),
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
    let status = fixture.call(slot, &[device, address, bytecode.len() as u64, 0, 0, out]);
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
        .expect("the target's texture")
        .texture;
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

    // ANGLE's device-context1 upload path calls UpdateSubresource1 (110) before
    // `eglInitialize` returns, and DiscardResource (111) right after it.
    let buffer = fixture.create_buffer(64, 0x08, None);
    let source = SCRATCH + 0x1400;
    for index in 0..16 {
        fixture.write_u32(source + index * 4, 0x0102_0304 * (index as u32 + 1));
    }
    let status = fixture.call(
        "ID3D11_0101::Slot110",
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

    let status = fixture.call("ID3D11_0101::Slot111", &[context, buffer]);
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
        "ID3D11_0101::Slot120",
        &[context, view, color, SCRATCH + 0x380, 1],
    );
    assert_eq!(status, E_NOTIMPL, "a partial ClearView is refused");
    let status = fixture.call("ID3D11_0101::Slot120", &[context, view, color, 0, 0]);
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
    fixture.call("ID3D11_0101::Slot063", &[context, domain_shader, 0, 0]);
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
        .expect("the target's texture")
        .texture;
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
