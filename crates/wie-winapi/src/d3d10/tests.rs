//! Tests for the three D3D10 DLLs: the exports exist and report themselves, a
//! device is created over a D3D11 device, resource creation forwards through the
//! façade, and the pieces WIE does not model refuse instead of pretending.

use wie_cpu::{CpuEngine, IcedCpu};

use super::*;
use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};

/// Guest scratch area inside the fixture's mapped pages, above the heap window.
const SCRATCH: u64 = 0x1_0000;
/// The handler-entry `RSP` `crate::test_support` seeds.
const STACK_TOP: u64 = 0x100_FF00;
/// Offset of the first stack-passed argument from `RSP` at handler entry.
const FIRST_STACK_ARG: u64 = 0x28;
/// The guest-heap control block, whose first qword is the bump cursor.
const HEAP_CTRL: u64 = 0x2000;

struct Fixture {
    engine: IcedCpu,
    state: crate::WinApiState,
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
        dispatch_d3d10(
            &mut HandlerContext::new(&mut self.engine, test_environment(), &mut self.state),
            name,
        )
        .expect("dispatch")
        .expect("handler")
        .return_value
    }

    fn write_u32(&mut self, address: u64, value: u32) {
        self.engine
            .mem_write(address, &value.to_le_bytes())
            .expect("write u32");
    }

    fn read_u64(&mut self, address: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        self.engine.mem_read(address, &mut bytes).expect("read u64");
        u64::from_le_bytes(bytes)
    }
}

/// `D3D10CreateDevice(adapter, driver_type, software, flags, sdk_version, out)`.
fn create_device(fixture: &mut Fixture) -> u64 {
    let status = fixture.call("d3d10createdevice", &[0, 1, 0, 0, 29, SCRATCH]);
    assert_eq!(status, S_OK, "D3D10CreateDevice must succeed");
    let device = fixture.read_u64(SCRATCH);
    assert_ne!(device, 0);
    device
}

#[test]
fn the_census_lists_every_export_the_three_dlls_report() {
    let expected: &[&str] = &[
        "d3d10createdevice",
        "d3d10createdeviceandswapchain",
        "d3d10createdevice1",
        "d3d10createdeviceandswapchain1",
        "d3d10corecreatedevice",
        "d3d10createblob",
        "d3d10stateblockmaskenableall",
        "d3d10stateblockmaskdisableall",
        "d3d10stateblockmaskenablecapture",
        "d3d10stateblockmaskdisablecapture",
        "d3d10stateblockmaskcopymasks",
        "d3d10stateblockmaskgetsize",
        "d3d10createstateblock",
        "d3d10createeffectfrommemory",
    ];
    assert_eq!(EXPORTS, expected);
    for name in expected {
        assert!(
            crate::is_winapi_implemented("d3d10.dll", name),
            "d3d10.dll!{name} is reported implemented"
        );
    }
    assert!(crate::is_winapi_library("d3d10_1.dll"));
    assert!(crate::is_winapi_library("d3d10core.dll"));
}

#[test]
fn a_device_is_a_d3d11_device_underneath() {
    let mut fixture = Fixture::new();
    let device = create_device(&mut fixture);
    let record = fixture
        .state
        .d3d10()
        .device(device)
        .expect("the D3D10 device record");
    assert_ne!(record.device, 0, "a D3D11 device backs it");
    assert_ne!(record.context, 0, "with an immediate context");
    assert_eq!(record.feature_level, crate::d3d11::FEATURE_LEVEL_11_0);
    // The D3D11 device is a live object in the D3D11 table.
    assert!(fixture.state.d3d11().is_live(record.device));
    assert!(fixture.state.d3d11().is_live(record.context));
    // `ID3D10Device` answers IUnknown slots.
    let refs = fixture.call("ID3D10_0200::Slot001", &[device]);
    assert_eq!(refs, 2, "AddRef reports the new count");
    let refs = fixture.call("ID3D10_0200::Slot002", &[device]);
    assert_eq!(refs, 1);
}

#[test]
fn resource_creation_forwards_to_the_d3d11_device() {
    let mut fixture = Fixture::new();
    let device = create_device(&mut fixture);
    // D3D10_BUFFER_DESC has D3D11_BUFFER_DESC's exact layout.
    let desc = SCRATCH + 0x100;
    fixture.write_u32(desc, 16);
    fixture.write_u32(desc + 4, 0);
    fixture.write_u32(desc + 8, 0);
    fixture.write_u32(desc + 12, 0);
    fixture.write_u32(desc + 16, 0);
    fixture.write_u32(desc + 20, 0);
    // ID3D10Device::CreateBuffer is slot 3, the same slot D3D11 uses.
    let status = fixture.call("ID3D10_0200::Slot003", &[device, desc, 0, SCRATCH + 8]);
    assert_eq!(status, 0, "CreateBuffer forwards through the façade");
    let buffer = fixture.read_u64(SCRATCH + 8);
    assert!(
        fixture.state.d3d11().is_live(buffer),
        "the buffer is a D3D11 object"
    );
}

#[test]
fn a_blob_hands_back_its_bytes_and_size() {
    let mut fixture = Fixture::new();
    let status = fixture.call("d3d10createblob", &[32, SCRATCH]);
    assert_eq!(status, S_OK);
    let blob = fixture.read_u64(SCRATCH);
    assert_ne!(blob, 0);
    // GetBufferPointer returns the guest VA of the bytes, in `rax`.
    let pointer = fixture.call("ID3D10_0202::Slot003", &[blob]);
    assert_ne!(pointer, 0, "GetBufferPointer answers with a guest VA");
    // GetBufferSize.
    let size = fixture.call("ID3D10_0202::Slot004", &[blob]);
    assert_eq!(size, 32);
}

#[test]
fn state_block_masks_are_self_consistent() {
    let mut fixture = Fixture::new();
    let size = fixture.call("d3d10stateblockmaskgetsize", &[]);
    assert_eq!(size, u64::from(STATE_BLOCK_MASK_SIZE));
    let mask = SCRATCH + 0x200;
    assert_eq!(fixture.call("d3d10stateblockmaskdisableall", &[mask]), S_OK);
    let bytes = {
        let mut bytes = vec![0_u8; usize::try_from(size.min(64)).unwrap_or(0)];
        fixture
            .engine
            .mem_read(mask, &mut bytes)
            .expect("read the mask");
        bytes
    };
    assert!(bytes.iter().all(|byte| *byte == 0), "DisableAll zeroes it");
    assert_eq!(fixture.call("d3d10stateblockmaskenableall", &[mask]), S_OK);
    let bytes = {
        let mut bytes = vec![0_u8; usize::try_from(size.min(64)).unwrap_or(0)];
        fixture
            .engine
            .mem_read(mask, &mut bytes)
            .expect("read the mask");
        bytes
    };
    assert!(bytes.iter().all(|byte| *byte == 0xFF), "EnableAll fills it");
}

#[test]
fn the_unmodelled_pieces_report_not_implemented() {
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.call("d3d10createeffectfrommemory", &[0, 0, 0, 0, 0, 0, 0]),
        E_NOTIMPL,
        "there is no FX compiler"
    );
    assert_eq!(
        fixture.call("d3d10createstateblock", &[0, 0, 0]),
        E_NOTIMPL,
        "there is no state-capture engine"
    );
    // A slot outside the forwarded table refuses rather than misreading its args.
    let device = create_device(&mut fixture);
    assert_eq!(
        fixture.call("ID3D10_0200::Slot015", &[device, 0, 0]),
        E_NOTIMPL,
        "D3D10_BLEND_DESC is not forwarded"
    );
}

#[test]
fn parse_slot_reads_the_extended_com_name() {
    assert_eq!(parse_slot("ID3D10_0200::Slot003"), Some((IFACE_DEVICE, 3)));
    assert_eq!(
        parse_slot("ID3D10_0201::Slot000"),
        Some((IFACE_DEVICE_1, 0))
    );
    assert_eq!(parse_slot("createdevice"), None);
    assert_eq!(
        crate::fake_va::ext_com_method_name(IFACE_DEVICE, 3).as_deref(),
        Some("ID3D10_0200::Slot003")
    );
}
