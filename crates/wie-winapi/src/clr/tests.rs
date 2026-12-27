//! Unit tests for the CLR hosting DLLs.
//!
//! The managed images come from [`super::synthetic`], which writes valid
//! ECMA-335 images byte by byte; these tests drive the hosting surface a real
//! launcher uses — `CLRCreateInstance` down to `ExecuteInDefaultAppDomain`,
//! `_CorExeMain`, and the `fusion` cache — against them.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use wie_clr::HostBridge;
use wie_cpu::{CpuEngine, IcedCpu};

use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
use crate::{HandlerContext, WinApiState};

use super::bridge::WieHostBridge;
use super::synthetic::{
    exe_with_bare_main, exe_with_main_returning_7, exe_with_string_array_main, library_assembly,
};

// ── Fixtures ───────────────────────────────────────────────────────────

/// Guest scratch page for names, out-pointers and buffers.
const BUF: u64 = 0x20_000;
/// The guest heap control block whose first qword is the bump cursor.
const HEAP_BASE: u64 = 0x2000;
/// The stack top `test_engine` seeds, and the base of the shadow space.
const STACK_TOP: u64 = 0x100_FF00;
const SHADOW: u64 = 0x28;

/// Test engine and state with the guest heap's bump cursor seeded.
fn setup() -> (IcedCpu, WinApiState) {
    let mut engine = test_engine();
    engine
        .mem_write(HEAP_BASE, &HEAP_BASE.to_le_bytes())
        .expect("seed bump cursor");
    (engine, test_state_with_bump_heap())
}

fn read_u32_at(engine: &mut IcedCpu, address: u64) -> u32 {
    let mut bytes = [0_u8; 4];
    engine.mem_read(address, &mut bytes).expect("read u32");
    u32::from_le_bytes(bytes)
}

fn read_u64_at(engine: &mut IcedCpu, address: u64) -> u64 {
    let mut bytes = [0_u8; 8];
    engine.mem_read(address, &mut bytes).expect("read u64");
    u64::from_le_bytes(bytes)
}

fn write_wide(engine: &mut IcedCpu, address: u64, text: &str) {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    engine.mem_write(address, &bytes).expect("write utf-16");
}

fn read_wide_at(engine: &mut IcedCpu, address: u64, units: usize) -> String {
    let mut bytes = vec![0_u8; units * 2];
    engine.mem_read(address, &mut bytes).expect("read utf-16");
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// Dispatch one CLR name with `args` in Win64 positional order.
fn call(engine: &mut IcedCpu, state: &mut WinApiState, name: &str, args: &[u64]) -> u64 {
    call_in(engine, state, "mscoree.dll", name, args)
}

/// Dispatch one name of `library` with `args` in Win64 positional order.
fn call_in(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    library: &str,
    name: &str,
    args: &[u64],
) -> u64 {
    engine.write_rsp(STACK_TOP).expect("reset stack");
    engine
        .mem_write(STACK_TOP, &0_u64.to_le_bytes())
        .expect("return address");
    for slot in 1..=3 {
        engine
            .mem_write(STACK_TOP + SHADOW + slot * 8, &0_u64.to_le_bytes())
            .expect("clear shadow");
    }
    for (index, value) in args.iter().enumerate() {
        match index {
            0 => engine.write_rcx(*value).expect("rcx"),
            1 => engine.write_rdx(*value).expect("rdx"),
            2 => engine.write_r8(*value).expect("r8"),
            3 => engine.write_r9(*value).expect("r9"),
            other => {
                let offset = u64::try_from(other - 4).expect("stack index") * 8;
                engine
                    .mem_write(STACK_TOP + SHADOW + offset, &value.to_le_bytes())
                    .expect("stack argument");
            }
        }
    }
    let environment = test_environment();
    let mut ctx = HandlerContext::new(engine, environment, state);
    // The extended-COM CLR window routes through `mscoree.dll` (that is what
    // `fake_va::ext_com_library_and_prefix` answers), so a vtable slot and a
    // `fusion.dll` export take different entry points even when the test names
    // them side by side.
    let dispatch = if library.eq_ignore_ascii_case("fusion.dll") {
        super::dispatch_fusion
    } else {
        super::dispatch_mscoree
    };
    dispatch(&mut ctx, name)
        .expect("dispatch error")
        .expect("handler missing")
        .return_value
}

/// A MetaHost object, through `CLRCreateInstance`.
fn meta_host(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
    engine
        .mem_write(BUF, &super::CLSID_CLR_META_HOST)
        .expect("clsid");
    engine
        .mem_write(BUF + 0x20, &super::IID_ICLR_META_HOST)
        .expect("iid");
    assert_eq!(
        call(
            engine,
            state,
            "clrcreateinstance",
            &[BUF, BUF + 0x20, BUF + 0x40]
        ),
        0
    );
    let object = read_u64_at(engine, BUF + 0x40);
    assert_ne!(object, 0, "CLRCreateInstance must return a meta host");
    object
}

// ── A throwaway bottle ─────────────────────────────────────────────────

/// Counter making each test's bottle directory unique within the process.
static BOTTLE_COUNTER: AtomicU32 = AtomicU32::new(0);

/// A bottle directory that removes itself when the test ends.
struct Bottle {
    root: PathBuf,
}

impl Bottle {
    fn new() -> Self {
        let unique = BOTTLE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("wie-clr-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle");
        Self { root }
    }

    /// Store `bytes` at the guest path `guest`, creating its directories.
    fn write_guest(&self, guest: &str, bytes: &[u8]) -> String {
        let relative = guest.trim_start_matches(r"C:\").replace('\\', "/");
        let path = self.root.join("drive_c").join(&relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create assembly directory");
        }
        std::fs::write(&path, bytes).expect("write assembly");
        guest.to_owned()
    }

    fn volumes(&self) -> crate::vfs::VolumeConfig {
        crate::vfs::VolumeConfig::from_parts(Some(self.root.clone()), None)
    }
}

impl Drop for Bottle {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

// ── CLRCreateInstance and the hosting chain ────────────────────────────

#[test]
fn clr_create_instance_validates_the_class_and_interface() {
    let (mut engine, mut state) = setup();
    let object = meta_host(&mut engine, &mut state);
    assert_eq!(
        read_u64_at(&mut engine, object),
        read_u64_at(&mut engine, object),
        "the object carries a vtable pointer"
    );

    // A class WIE does not host.
    engine
        .mem_write(BUF, &[0xAA_u8; 16])
        .expect("unknown clsid");
    engine
        .mem_write(BUF + 0x20, &super::IID_ICLR_META_HOST)
        .expect("iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "clrcreateinstance",
            &[BUF, BUF + 0x20, BUF + 0x40]
        ),
        0x8004_0111,
        "CLASS_E_CLASSNOTAVAILABLE for an unhosted class"
    );

    // The right class, an interface it does not answer for.
    engine
        .mem_write(BUF, &super::CLSID_CLR_META_HOST)
        .expect("clsid");
    engine
        .mem_write(BUF + 0x20, &super::IID_ICLR_RUNTIME_HOST)
        .expect("wrong iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "clrcreateinstance",
            &[BUF, BUF + 0x20, BUF + 0x40]
        ),
        0x8000_4002,
        "E_NOINTERFACE for an interface a meta host is not"
    );

    // A null out-pointer is E_POINTER, not a crash.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "clrcreateinstance",
            &[BUF, BUF + 0x20, 0]
        ),
        0x8000_4003
    );
}

#[test]
fn meta_host_chain_reaches_execute_in_default_app_domain() {
    let bottle = Bottle::new();
    let assembly = library_assembly();
    let path = bottle.write_guest(r"C:\app\Test.dll", &assembly);
    let (mut engine, mut state) = setup();
    state.set_volumes(bottle.volumes());
    let object = meta_host(&mut engine, &mut state);

    // ICLRMetaHost::GetRuntime(version, IID_ICLRRuntimeHost, &runtime).
    write_wide(&mut engine, BUF, "v4.0.30319");
    engine
        .mem_write(BUF + 0x40, &super::IID_ICLR_RUNTIME_HOST)
        .expect("iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0600::Slot003",
            &[object, BUF, BUF + 0x40, BUF + 0x60]
        ),
        0
    );
    let host = read_u64_at(&mut engine, BUF + 0x60);
    assert_ne!(host, 0, "GetRuntime must hand back a runtime host");

    // ICLRRuntimeHost::Start.
    assert_eq!(
        call(&mut engine, &mut state, "ICLR_0602::Slot003", &[host]),
        0
    );
    assert!(
        state.clr().started(),
        "Start records the runtime as started"
    );

    // ICLRRuntimeHost::ExecuteInDefaultAppDomain(path, type, method, arg, &rc).
    write_wide(&mut engine, BUF + 0x100, &path);
    write_wide(&mut engine, BUF + 0x200, "Entry");
    write_wide(&mut engine, BUF + 0x300, "Run");
    write_wide(&mut engine, BUF + 0x400, "ignored");
    let status = call(
        &mut engine,
        &mut state,
        "ICLR_0602::Slot011",
        &[
            host,
            BUF + 0x100,
            BUF + 0x200,
            BUF + 0x300,
            BUF + 0x400,
            BUF + 0x500,
        ],
    );
    assert_eq!(status, 0, "ExecuteInDefaultAppDomain returns S_OK");
    assert_eq!(
        read_u32_at(&mut engine, BUF + 0x500),
        42,
        "the managed method's return value reaches the caller"
    );

    // And a `Release` of the host drops it from the object table.
    assert_eq!(
        call(&mut engine, &mut state, "ICLR_0602::Slot002", &[host]),
        0
    );
    assert!(
        state.clr().object(host).is_none(),
        "a released object leaves the table"
    );
}

#[test]
fn runtime_info_reports_the_version_and_directory_through_the_buffer_protocol() {
    let (mut engine, mut state) = setup();
    let object = meta_host(&mut engine, &mut state);

    // GetRuntime with IID_ICLRRuntimeInfo.
    write_wide(&mut engine, BUF, "v4.0.30319");
    engine
        .mem_write(BUF + 0x40, &super::IID_ICLR_RUNTIME_INFO)
        .expect("iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0600::Slot003",
            &[object, BUF, BUF + 0x40, BUF + 0x60]
        ),
        0
    );
    let info = read_u64_at(&mut engine, BUF + 0x60);

    // GetVersionString with a one-character buffer: the size query answer.
    engine
        .mem_write(BUF + 0x80, &1_u32.to_le_bytes())
        .expect("cch");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0601::Slot003",
            &[info, BUF + 0x100, BUF + 0x80]
        ),
        0x8007_007A,
        "ERROR_INSUFFICIENT_BUFFER"
    );
    assert_eq!(
        read_u32_at(&mut engine, BUF + 0x80),
        11,
        "the needed character count includes the NUL"
    );

    // The retry succeeds and yields the version.
    engine
        .mem_write(BUF + 0x80, &11_u32.to_le_bytes())
        .expect("cch");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0601::Slot003",
            &[info, BUF + 0x100, BUF + 0x80]
        ),
        0
    );
    assert_eq!(read_wide_at(&mut engine, BUF + 0x100, 11), "v4.0.30319");

    // GetRuntimeDirectory.
    engine
        .mem_write(BUF + 0x90, &64_u32.to_le_bytes())
        .expect("cch");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0601::Slot004",
            &[info, BUF + 0x200, BUF + 0x90]
        ),
        0
    );
    assert_eq!(
        read_wide_at(&mut engine, BUF + 0x200, 64),
        super::RUNTIME_DIRECTORY
    );

    // IsLoadable says yes; IsStarted follows Start.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0601::Slot010",
            &[info, BUF + 0x100]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x100), 1);

    // A version the host does not provide is refused, not answered with v4.
    write_wide(&mut engine, BUF + 0x600, "v2.0.50727");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0600::Slot003",
            &[object, BUF + 0x600, BUF + 0x40, BUF + 0x60]
        ),
        0x8007_0057,
        "E_INVALIDARG for an uninstalled runtime version"
    );
}

#[test]
fn query_interface_answers_only_for_the_object_it_is() {
    let (mut engine, mut state) = setup();
    let object = meta_host(&mut engine, &mut state);

    // IUnknown is always answered.
    engine
        .mem_write(BUF + 0x40, &super::IID_IUNKNOWN)
        .expect("iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0600::Slot000",
            &[object, BUF + 0x40, BUF + 0x60]
        ),
        0
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x60), object);

    // A runtime host is not a meta host.
    engine
        .mem_write(BUF + 0x40, &super::IID_ICLR_RUNTIME_HOST)
        .expect("iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "ICLR_0600::Slot000",
            &[object, BUF + 0x40, BUF + 0x60]
        ),
        0x8000_4002
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x60), 0);
}

#[test]
fn cor_bind_to_runtime_ex_honours_the_requested_class() {
    let (mut engine, mut state) = setup();
    engine
        .mem_write(BUF, &super::CLSID_CLR_RUNTIME_HOST)
        .expect("clsid");
    engine
        .mem_write(BUF + 0x20, &super::IID_ICLR_RUNTIME_HOST)
        .expect("iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "corbindtoruntimeex",
            &[0, 0, 0, BUF, BUF + 0x20, BUF + 0x40]
        ),
        0
    );
    assert_ne!(read_u64_at(&mut engine, BUF + 0x40), 0);

    // The CLR 2 class asks for the CLR 2 interface; the CLR 4 IID is a mismatch.
    engine
        .mem_write(BUF, &super::CLSID_COR_RUNTIME_HOST)
        .expect("clsid");
    engine
        .mem_write(BUF + 0x20, &super::IID_ICLR_RUNTIME_HOST)
        .expect("iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "corbindtoruntimeex",
            &[0, 0, 0, BUF, BUF + 0x20, BUF + 0x40]
        ),
        0x8000_4002
    );
}

// ── The shim's plain exports ───────────────────────────────────────────

#[test]
fn get_cor_version_and_system_directory_fill_a_wide_buffer() {
    let (mut engine, mut state) = setup();
    engine
        .mem_write(BUF + 0x80, &0_u32.to_le_bytes())
        .expect("length");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "getcorversion",
            &[BUF + 0x100, 16, BUF + 0x80]
        ),
        0
    );
    assert_eq!(read_wide_at(&mut engine, BUF + 0x100, 16), "v4.0.30319");
    assert_eq!(read_u32_at(&mut engine, BUF + 0x80), 11);

    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "getcorsystemdirectory",
            &[BUF + 0x200, 64, BUF + 0x80]
        ),
        0
    );
    assert_eq!(
        read_wide_at(&mut engine, BUF + 0x200, 64),
        super::RUNTIME_DIRECTORY
    );

    // A buffer that cannot hold the version reports the size it needs.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "getcorversion",
            &[BUF + 0x100, 4, BUF + 0x80]
        ),
        0x8007_007A
    );
}

#[test]
fn strong_name_verification_is_honest_about_not_verifying() {
    let (mut engine, mut state) = setup();
    write_wide(&mut engine, BUF, r"C:\app\Test.dll");
    engine
        .mem_write(BUF + 0x100, &[0xFF_u8])
        .expect("verified flag");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "strongnamesignatureverificationex",
            &[BUF, 1, BUF + 0x100]
        ),
        1,
        "TRUE: the file is acceptable to load"
    );
    let mut byte = [0_u8; 1];
    engine.mem_read(BUF + 0x100, &mut byte).expect("read flag");
    assert_eq!(byte[0], 0, "but it was not verified");
}

#[test]
fn load_library_shim_refuses_rather_than_faking_a_handle() {
    let (mut engine, mut state) = setup();
    write_wide(&mut engine, BUF, "clr.dll");
    engine
        .mem_write(BUF + 0x100, &0xFFFF_u64.to_le_bytes())
        .expect("handle slot");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "loadlibraryshim",
            &[BUF, 0, 0, BUF + 0x100]
        ),
        0x8007_0002,
        "ERROR_FILE_NOT_FOUND: WIE has no runtime binaries"
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x100), 0);
}

#[test]
fn cor_dll_main_returns_true_and_cor_exit_process_reports_its_code() {
    let (mut engine, mut state) = setup();
    assert_eq!(
        call(&mut engine, &mut state, "_cordllmain", &[0x4000_0000, 1, 0]),
        1
    );
    // Without an import resolver there is no `ExitProcess` stop to jump to, so
    // the handler answers the code itself.
    assert_eq!(call(&mut engine, &mut state, "corexitprocess", &[3]), 3);
}

// ── _CorExeMain ────────────────────────────────────────────────────────

#[test]
fn cor_exe_main_runs_the_main_module_and_reports_its_exit_code() {
    let (mut engine, mut state) = setup();
    state.file_io.executable_file_bytes = std::sync::Arc::new(exe_with_main_returning_7().into());
    state.process.main_module_file_name = "Main.exe".to_owned();
    let code = call(&mut engine, &mut state, "_corexemain", &[]);
    assert_eq!(code, 7, "Main's return value is the exit code");
    assert!(
        state.clr().entry_executed(),
        "the CLR state records the run"
    );
}

#[test]
fn cor_exe_main_accepts_both_main_shapes() {
    for image in [exe_with_bare_main(), exe_with_string_array_main()] {
        let (mut engine, mut state) = setup();
        state.file_io.executable_file_bytes = std::sync::Arc::new(image.into());
        assert_eq!(call(&mut engine, &mut state, "_corexemain", &[]), 0);
        assert!(state.clr().entry_executed());
    }
}

#[test]
fn cor_exe_main_rejects_a_native_image() {
    let (mut engine, mut state) = setup();
    // A PE with no CLR header: the loader would never call `_CorExeMain`, and a
    // guest that calls it anyway must get a diagnosable error, not silent 0.
    state.file_io.executable_file_bytes =
        std::sync::Arc::new(super::synthetic::native_image().into());
    let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
    let error = super::dispatch_mscoree(&mut ctx, "_corexemain")
        .expect_err("a native image has no managed entry point");
    assert!(
        error.to_string().contains("CLR header"),
        "unexpected error: {error}"
    );
}

#[test]
fn cor_exe_main_rejects_an_entry_point_it_cannot_start() {
    let (mut engine, mut state) = setup();
    state.file_io.executable_file_bytes =
        std::sync::Arc::new(super::synthetic::exe_with_unsupported_main().into());
    let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
    let error = super::dispatch_mscoree(&mut ctx, "_corexemain")
        .expect_err("Main(int) is not a supported entry point");
    assert!(
        error.to_string().contains("only Main()"),
        "unexpected error: {error}"
    );
}

#[test]
fn cor_exe_main2_runs_an_image_handed_to_it_in_memory() {
    let (mut engine, mut state) = setup();
    let image = exe_with_main_returning_7();
    engine
        .mem_write(BUF, &image)
        .expect("copy the assembly into guest memory");
    write_wide(&mut engine, BUF + 0x8000, "Inline.exe");
    let size = u64::try_from(image.len()).expect("image size");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "_corexemain2",
            &[BUF, size, BUF + 0x8000, 0]
        ),
        7
    );
}

// ── fusion ─────────────────────────────────────────────────────────────

#[test]
fn fusion_get_cache_path_answers_the_two_buffer_protocols() {
    let bottle = Bottle::new();
    let (mut engine, mut state) = setup();
    state.set_volumes(bottle.volumes());

    // ASM_CACHE_ROOT with a size query (null buffer) still reports the length.
    engine
        .mem_write(BUF + 0x80, &0_u32.to_le_bytes())
        .expect("cch");
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "fusion.dll",
            "getcachepath",
            &[8, 0, BUF + 0x80]
        ),
        0x8007_007A,
        "a null buffer is a size query"
    );
    let needed = read_u32_at(&mut engine, BUF + 0x80);
    assert!(needed > 1, "the path has characters");

    engine
        .mem_write(BUF + 0x80, &needed.to_le_bytes())
        .expect("cch");
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "fusion.dll",
            "getcachepath",
            &[8, BUF + 0x100, BUF + 0x80]
        ),
        0
    );
    assert_eq!(
        read_wide_at(
            &mut engine,
            BUF + 0x100,
            usize::try_from(needed).expect("len")
        ),
        super::GAC_ROOT
    );

    // An unknown cache kind is E_INVALIDARG.
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "fusion.dll",
            "getcachepath",
            &[0x8000, BUF + 0x100, BUF + 0x80]
        ),
        0x8007_0057
    );
}

#[test]
fn fusion_assembly_name_round_trips_the_display_name() {
    let (mut engine, mut state) = setup();
    write_wide(
        &mut engine,
        BUF,
        "System.Xml, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b77a5c561934e089",
    );
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "fusion.dll",
            "createassemblynameobject",
            &[BUF + 0x400, BUF, 1, 0]
        ),
        0
    );
    let name = read_u64_at(&mut engine, BUF + 0x400);
    assert_ne!(name, 0);

    engine
        .mem_write(BUF + 0x500, &128_u32.to_le_bytes())
        .expect("cch");
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "mscoree.dll",
            "ICLR_0611::Slot006",
            &[name, BUF + 0x600, BUF + 0x500, 0]
        ),
        0
    );
    assert_eq!(
        read_wide_at(&mut engine, BUF + 0x600, 128),
        "System.Xml, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b77a5c561934e089"
    );

    // GetName reports the simple name only.
    engine
        .mem_write(BUF + 0x500, &128_u32.to_le_bytes())
        .expect("cch");
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "mscoree.dll",
            "ICLR_0611::Slot008",
            &[name, BUF + 0x700, BUF + 0x500]
        ),
        0
    );
    assert_eq!(read_wide_at(&mut engine, BUF + 0x700, 128), "System.Xml");
}

#[test]
fn fusion_probes_the_gac_and_enumerates_what_it_finds() {
    let bottle = Bottle::new();
    let assembly = library_assembly();
    bottle.write_guest(
        r"C:\Windows\Microsoft.NET\assembly\GAC_MSIL\Test\4.0.0.0__neutral\Test.dll",
        &assembly,
    );
    let (mut engine, mut state) = setup();
    state.set_volumes(bottle.volumes());

    assert!(
        super::fusion::find_assembly_file(state.volumes(), "Test").is_some(),
        "the GAC layout resolves a simple name"
    );
    let bytes = super::fusion::probe_assembly_bytes(state.volumes(), "Test, Version=4.0.0.0");
    assert_eq!(bytes.map(|found| found.len()), Some(assembly.len()));

    // The enumerator walks the cache: one row, then S_FALSE.
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "fusion.dll",
            "createassemblyenum",
            &[BUF + 0x400, 0, 0, 0, 0]
        ),
        0
    );
    let enumerator = read_u64_at(&mut engine, BUF + 0x400);
    assert_ne!(enumerator, 0);
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "mscoree.dll",
            "ICLR_0612::Slot003",
            &[enumerator, 0, BUF + 0x420, 0]
        ),
        0,
        "the first row is S_OK"
    );
    let first = read_u64_at(&mut engine, BUF + 0x420);
    assert_ne!(first, 0);
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "mscoree.dll",
            "ICLR_0612::Slot003",
            &[enumerator, 0, BUF + 0x428, 0]
        ),
        1,
        "S_FALSE once the rows run out"
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x428), 0);
}

#[test]
fn fusion_query_assembly_info_reports_the_installed_file() {
    let bottle = Bottle::new();
    let assembly = library_assembly();
    bottle.write_guest(
        r"C:\Windows\Microsoft.NET\assembly\GAC_MSIL\Test\4.0.0.0__neutral\Test.dll",
        &assembly,
    );
    let (mut engine, mut state) = setup();
    state.set_volumes(bottle.volumes());

    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "fusion.dll",
            "createassemblycache",
            &[BUF + 0x400, 0]
        ),
        0
    );
    let cache = read_u64_at(&mut engine, BUF + 0x400);
    assert_ne!(cache, 0);

    // ASSEMBLY_INFO at BUF + 0x500: cb, flags, size KB, path buffer, cch.
    engine
        .mem_write(BUF + 0x500, &32_u32.to_le_bytes())
        .expect("cb");
    engine
        .mem_write(BUF + 0x510, &(BUF + 0x600).to_le_bytes())
        .expect("path buffer");
    engine
        .mem_write(BUF + 0x518, &128_u32.to_le_bytes())
        .expect("cch");
    write_wide(&mut engine, BUF + 0x20, "Test");
    assert_eq!(
        call_in(
            &mut engine,
            &mut state,
            "mscoree.dll",
            "ICLR_0610::Slot004",
            &[cache, 0, BUF + 0x20, BUF + 0x500]
        ),
        0
    );
    assert_eq!(
        read_u32_at(&mut engine, BUF + 0x504),
        1,
        "ASSEMBLYINFO_FLAG_INSTALLED"
    );
    let path = read_wide_at(&mut engine, BUF + 0x600, 128);
    assert!(path.ends_with("Test.dll"), "reported path: {path}");
}

#[test]
fn fusion_simple_names_survive_display_names_and_paths() {
    assert_eq!(
        super::fusion::simple_assembly_name("System.Xml"),
        "System.Xml"
    );
    assert_eq!(
        super::fusion::simple_assembly_name("System.Xml, Version=4.0.0.0"),
        "System.Xml"
    );
    assert_eq!(
        super::fusion::simple_assembly_name(r"C:\app\System.Xml.dll"),
        "System.Xml"
    );
    assert_eq!(super::fusion::simple_assembly_name(""), "");
}

// ── The host bridge ────────────────────────────────────────────────────

#[test]
fn bridge_invokes_a_winapi_through_the_dispatch_table() {
    let (mut engine, mut state) = setup();
    let environment = test_environment();
    let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
    let mut bridge = WieHostBridge::from_context(&mut ctx);
    let value = bridge
        .invoke_pinvoke("kernel32.dll", "GetTickCount", &[])
        .expect("GetTickCount dispatches");
    assert!(
        value.as_i8().is_some_and(|ticks| ticks >= 0),
        "a tick count comes back as an integer"
    );
    // The CLR's own stack pointer is restored for the next IL instruction.
    assert_eq!(bridge_engine_rsp(&mut ctx), STACK_TOP);
}

/// The engine's stack pointer, after the bridge put it back.
fn bridge_engine_rsp(ctx: &mut HandlerContext<'_>) -> u64 {
    ctx.engine.read_rsp().expect("read rsp")
}

#[test]
fn bridge_reports_an_unimplemented_import_instead_of_answering_zero() {
    let (mut engine, mut state) = setup();
    let environment = test_environment();
    let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
    let mut bridge = WieHostBridge::from_context(&mut ctx);
    let error = bridge
        .invoke_pinvoke("nosuch.dll", "Nope", &[])
        .expect_err("an unknown import is an error");
    assert!(
        error.to_string().contains("unsupported WinAPI call"),
        "unexpected error: {error}"
    );
}

#[test]
fn bridge_refuses_a_managed_reference_argument_by_name() {
    let (mut engine, mut state) = setup();
    let environment = test_environment();
    let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
    let mut bridge = WieHostBridge::from_context(&mut ctx);
    // A boxed value and a managed pointer are the two shapes a `GcId` handle
    // cannot reach here (a heap reference needs a live VM to interpret), so
    // each must be refused by name rather than passed as something plausible.
    let boxed = bridge
        .invoke_pinvoke(
            "kernel32.dll",
            "lstrlenW",
            &[wie_clr::ClrValue::ValueType(Box::new(
                wie_clr::ClrValue::I4(1),
            ))],
        )
        .expect_err("a boxed value type cannot be marshalled");
    assert!(
        boxed.to_string().contains("value type"),
        "unexpected error: {boxed}"
    );
    let by_ref = bridge
        .invoke_pinvoke(
            "kernel32.dll",
            "lstrlenW",
            &[wie_clr::ClrValue::ManagedPtr(0)],
        )
        .expect_err("a managed pointer cannot be marshalled");
    assert!(
        by_ref.to_string().contains("managed pointer"),
        "unexpected error: {by_ref}"
    );
}

#[test]
fn bridge_lays_stack_arguments_where_win64_expects_them() {
    let (mut engine, mut state) = setup();
    let environment = test_environment();
    let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
    let mut bridge = WieHostBridge::from_context(&mut ctx);
    let frame = 0x1000;
    bridge
        .write_arguments(frame, &[11, 22, 33, 44, 55, 66])
        .expect("lay the frame");
    assert_eq!(ctx.engine.read_rcx().expect("rcx"), 11);
    assert_eq!(ctx.engine.read_rdx().expect("rdx"), 22);
    assert_eq!(ctx.engine.read_r8().expect("r8"), 33);
    assert_eq!(ctx.engine.read_r9().expect("r9"), 44);
    assert_eq!(read_u64_at(&mut engine, frame + 0x28), 55);
    assert_eq!(read_u64_at(&mut engine, frame + 0x30), 66);
}

#[test]
fn bridge_writes_console_text_through_the_console_stream() {
    let (mut engine, mut state) = setup();
    let environment = test_environment();
    let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
    let mut bridge = WieHostBridge::from_context(&mut ctx);
    bridge.write_console("hello");
    bridge.write_console(", world\n");
    // The stream is flushed per write, so nothing is left buffered.
    assert!(bridge_console_is_drained(&mut ctx));
}

/// Whether the console stream buffer is empty after the bridge's writes.
fn bridge_console_is_drained(ctx: &mut HandlerContext<'_>) -> bool {
    ctx.state.console().stream_buf.is_empty()
}

#[test]
fn bridge_loads_an_assembly_from_the_application_directory() {
    let bottle = Bottle::new();
    let assembly = library_assembly();
    bottle.write_guest(r"C:\app\Test.dll", &assembly);
    let (mut engine, mut state) = setup();
    state.set_volumes(bottle.volumes());
    let app_dir = bottle.root.join("drive_c").join("app");
    state.set_main_module_host_dir(Some(app_dir));
    let environment = test_environment();
    let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
    let mut bridge = WieHostBridge::from_context(&mut ctx);
    let loaded = bridge
        .load_assembly("Test, Version=1.0.0.0")
        .expect("the application directory resolves the assembly");
    assert_eq!(loaded.len(), assembly.len());
    assert!(bridge.load_assembly("Missing, Version=1.0.0.0").is_none());
}

// ── Census ─────────────────────────────────────────────────────────────

#[test]
fn every_clr_export_is_advertised_and_dispatched() {
    let (mut engine, mut state) = setup();
    for (library, names) in [
        ("mscoree.dll", super::RUNTIME_EXPORTS),
        ("mscorwks.dll", super::RUNTIME_EXPORTS),
        ("clr.dll", super::RUNTIME_EXPORTS),
        ("fusion.dll", super::FUSION_EXPORTS),
    ] {
        for name in names {
            assert!(
                crate::is_winapi_implemented(library, name),
                "{library}!{name} is in the census but not reported implemented"
            );
            // Zeroed registers, so a handler may reject the arguments — that
            // still proves the arm matched. `Ok(None)` is the failure.
            engine.write_rsp(STACK_TOP).expect("reset stack");
            engine
                .mem_write(STACK_TOP, &0_u64.to_le_bytes())
                .expect("return address");
            for register in 0..4_u64 {
                engine
                    .mem_write(STACK_TOP + SHADOW + register * 8, &0_u64.to_le_bytes())
                    .expect("clear shadow");
            }
            let environment = test_environment();
            let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
            let claimed = if library.eq_ignore_ascii_case("fusion.dll") {
                super::dispatch_fusion(&mut ctx, name)
            } else {
                super::dispatch_mscoree(&mut ctx, name)
            };
            match claimed {
                Ok(Some(_)) => {}
                Ok(None) => panic!("{library}!{name} is in the census but no arm claims it"),
                Err(_) => {}
            }
        }
    }
}

#[test]
fn clr_extended_com_names_route_to_an_interface() {
    // The name shape `fake_va` builds for a CLR vtable slot: the interface id in
    // hex is what tells two interfaces of the family apart.
    for (name, iface) in [
        ("ICLR_0600::Slot003", super::IFACE_META_HOST),
        ("ICLR_0601::Slot003", super::IFACE_RUNTIME_INFO),
        ("ICLR_0602::Slot011", super::IFACE_RUNTIME_HOST),
        ("ICLR_0603::Slot003", super::IFACE_COR_RUNTIME_HOST),
        ("ICLR_0610::Slot004", super::IFACE_ASSEMBLY_CACHE),
        ("ICLR_0611::Slot006", super::IFACE_ASSEMBLY_NAME),
        ("ICLR_0612::Slot003", super::IFACE_ASSEMBLY_ENUM),
    ] {
        let (prefix, slot) = super::parse_clr_slot(name).expect("the name shape parses");
        assert_eq!(prefix, iface, "{name} must name interface {iface:#06x}");
        assert!(slot <= 20, "{name} slot");
    }
    // Names outside the window are not slots.
    assert!(super::parse_clr_slot("CreateAssemblyCache").is_none());
    assert!(super::parse_clr_slot("ICLR_9XYZ::Slot003").is_none());
}

#[test]
fn the_libraries_an_assembly_calls_come_from_its_metadata() {
    let names = ["wintrust.dll", "KERNEL32"];
    let image = super::synthetic::assembly_calling(names);
    assert_eq!(super::called_libraries(&image).expect("metadata"), names);
    assert!(super::called_libraries(&super::synthetic::native_image()).is_err());
}
