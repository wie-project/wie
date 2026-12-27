//! Cross-process `DuplicateHandle`: the `describe`/`insert` pair over two
//! `WinApiState`s (which is exactly what two guest processes are here), plus
//! the handler's control-signal and re-entry contract.
//!
//! The executor that sequences the two locks lives in `wie-runtime`
//! (`session/xproc.rs`) and is covered end-to-end by `micro-exes/xproc_dup`; the
//! property these tests pin is the one that can be checked without a runtime:
//! an object described from one session's table and inserted into another's
//! shares the *object* and not the handle, in both directions, for every kind
//! that is supposed to cross.
use super::*;
use wie_cpu::IcedCpu;

use crate::sync_obj::{KernelHandle, KernelObject};
use crate::xproc;

/// Write one Win64 stack argument (`arg(engine, index)`) above the home space.
fn set_arg(engine: &mut IcedCpu, index: usize, value: u64) {
    let address = STACK_TOP + 0x28 + 8 * (index as u64 - 4);
    engine
        .mem_write(address, &value.to_le_bytes())
        .expect("write stack argument");
}

fn read_guest_u64(engine: &mut IcedCpu, address: u64) -> u64 {
    let mut raw = [0_u8; 8];
    engine.mem_read(address, &mut raw).expect("read guest u64");
    u64::from_le_bytes(raw)
}

/// A test engine plus two independent sessions' states — the parent and the
/// child it spawned. They share nothing but the process-wide registries, which
/// is what makes the assertions meaningful.
fn engine_and_two_states() -> (IcedCpu, WinApiState, WinApiState) {
    let mut engine = test_engine();
    engine
        .mem_write(0x2000, &0x2000_u64.to_le_bytes())
        .expect("seed the guest heap bump cursor");
    (engine, default_winapi_state(), default_winapi_state())
}

/// The event object `handle` names in `state`.
fn event_of(state: &WinApiState, handle: u64) -> std::sync::Arc<crate::sync_obj::EventObject> {
    match state.kernel.sync.objects.get(&KernelHandle::from(handle)) {
        Some(KernelObject::Event(event)) => std::sync::Arc::clone(event),
        _ => panic!("handle {handle:#x} is not an event"),
    }
}

#[test]
fn an_event_duplicated_into_a_child_shares_one_signal() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let (parent_handle, _object) = parent.kernel.sync.register_event(true, false);
    let parent_event = event_of(&parent, parent_handle);

    let described = xproc::describe(&mut parent, parent_handle).expect("describe an event");
    assert!(matches!(described, KernelObject::Event(_)));
    let child_handle =
        xproc::insert(&mut child, described.clone(), 0, false).expect("insert into child");

    // Handle values are per-process namespaces, so the child's copy may well
    // carry the same number as the parent's (two fresh fixtures always do).
    // What must be true is that each table maps its own value onto ONE object.
    let child_event = event_of(&child, child_handle);
    assert!(
        std::sync::Arc::ptr_eq(&parent_event, &child_event),
        "both handles name one event object"
    );

    // Signalling through the child's handle is the parent's signal: the whole
    // point of the shared `Arc` (a Mojo peer waits on the other end).
    assert!(!parent_event.is_signaled());
    child_event.set();
    assert!(
        parent_event.is_signaled(),
        "the child's SetEvent must reach the parent's wait"
    );
}

#[test]
fn a_child_can_duplicate_an_event_out_of_its_parent() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let (child_handle, _object) = child.kernel.sync.register_event(true, false);
    let child_event = event_of(&child, child_handle);

    // The reverse direction: the source table is the CHILD's, the target is the
    // parent's. Chromium does this when a renderer hands a handle up to the
    // browser through the broker.
    let described = xproc::describe(&mut child, child_handle).expect("describe in the child");
    let parent_handle =
        xproc::insert(&mut parent, described.clone(), 0, false).expect("insert into parent");

    assert!(std::sync::Arc::ptr_eq(
        &child_event,
        &event_of(&parent, parent_handle)
    ));
}

#[test]
fn a_semaphore_duplicated_across_sessions_is_one_count() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let (parent_handle, _object) = parent.kernel.sync.register_semaphore(1, 4);

    let described = xproc::describe(&mut parent, parent_handle).expect("describe a semaphore");
    assert!(matches!(described, KernelObject::Semaphore(_)));
    let child_handle = xproc::insert(&mut child, described.clone(), 0, false).expect("insert");

    let parent_object = match parent
        .kernel
        .sync
        .objects
        .get(&KernelHandle::from(parent_handle))
    {
        Some(KernelObject::Semaphore(semaphore)) => std::sync::Arc::clone(semaphore),
        _ => panic!("the source handle is a semaphore"),
    };
    let child_object = match child
        .kernel
        .sync
        .objects
        .get(&KernelHandle::from(child_handle))
    {
        Some(KernelObject::Semaphore(semaphore)) => std::sync::Arc::clone(semaphore),
        _ => panic!("the copy is a semaphore"),
    };
    assert!(std::sync::Arc::ptr_eq(&parent_object, &child_object));
}

#[test]
fn a_section_duplicated_across_sessions_shares_its_bytes() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let name = format!("wie-xproc-section-{}", std::process::id());
    let (section, _created) = crate::ipc::create_named_section(&name, 4096).expect("section");
    let parent_handle = parent.kernel.sync.open_section(
        std::sync::Arc::clone(&section),
        crate::ipc::SECTION_ALL_ACCESS,
    );

    let described = xproc::describe(&mut parent, parent_handle).expect("describe a section");
    assert!(matches!(described, KernelObject::Section(_)));
    let child_handle = xproc::insert(
        &mut child,
        described.clone(),
        crate::ipc::SECTION_ALL_ACCESS,
        false,
    )
    .expect("insert into the child");

    // A view maps a copy, so the section's bytes are the observable: what the
    // child writes must be what the parent's next view reads (Chromium's
    // UnsafeSharedMemoryRegion contract).
    let child_section = child
        .kernel
        .sync
        .section_handle(child_handle)
        .expect("the child names the section")
        .section
        .clone();
    child_section.write_range(8, b"hello from the child");
    let written = b"hello from the child";
    assert_eq!(
        section.read_range(8, u64::try_from(written.len()).expect("length fits")),
        written.to_vec()
    );
}

#[test]
fn a_read_only_section_refuses_a_write_request() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let name = format!("wie-xproc-readonly-{}", std::process::id());
    let (section, _created) = crate::ipc::create_named_section(&name, 1024).expect("section");
    let parent_handle = parent
        .kernel
        .sync
        .open_section(section, crate::ipc::SECTION_READ_ACCESS);

    let described = xproc::describe(&mut parent, parent_handle).expect("describe");
    // `DuplicateHandle` is how a guest probes a section handle's rights: asking
    // for `SECTION_MAP_WRITE` on a read-only section must be refused, and the
    // refusal is `ERROR_ACCESS_DENIED`.
    let refused = xproc::insert(
        &mut child,
        described.clone(),
        crate::ipc::SECTION_MAP_WRITE,
        false,
    );
    assert_eq!(refused, Err(5), "ERROR_ACCESS_DENIED");
    // The same request the handle does grant still works.
    assert!(
        xproc::insert(&mut child, described.clone(), 0, true).is_ok(),
        "same-access duplication of the same handle"
    );
}

#[test]
fn a_process_handle_duplicated_across_sessions_names_one_process() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let pid = 0x1234;
    let (parent_handle, object) = parent.kernel.sync.register_process(pid);

    let described = xproc::describe(&mut parent, parent_handle).expect("describe a process");
    assert!(matches!(described, KernelObject::Process(_)));
    let child_handle = xproc::insert(&mut child, described.clone(), 0, false).expect("insert");

    let child_object = child
        .kernel
        .sync
        .process_by_handle(child_handle)
        .expect("the child holds a process handle");
    assert_eq!(child_object.pid, pid);
    assert!(std::sync::Arc::ptr_eq(&object, &child_object));
}

#[test]
fn inherited_copies_are_marked_for_the_targets_own_children() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let (parent_handle, _object) = parent.kernel.sync.register_event(true, false);
    let described = xproc::describe(&mut parent, parent_handle).expect("describe");

    let plain = xproc::insert(&mut child, described.clone(), 0, false).expect("insert");
    assert!(!child.kernel.sync.is_inheritable(plain));
    let inheritable = xproc::insert(&mut child, described.clone(), 0, true).expect("insert");
    assert!(
        child.kernel.sync.is_inheritable(inheritable),
        "bInheritHandle marks the copy in the TARGET session"
    );
}

#[test]
fn duplicate_close_source_removes_the_source_and_keeps_the_copy() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let (parent_handle, _object) = parent.kernel.sync.register_event(true, true);
    let described = xproc::describe(&mut parent, parent_handle).expect("describe");
    let child_handle = xproc::insert(&mut child, described.clone(), 0, false).expect("insert");

    assert!(
        xproc::close_source(&mut parent, parent_handle),
        "the source handle closes"
    );
    assert!(parent.kernel.sync.object(parent_handle).is_none());
    assert!(
        child.kernel.sync.object(child_handle).is_some(),
        "the child's copy survives its source"
    );
}

/// A program that sends a child's output to a file marks the file's handle and
/// starts the child with `bInheritHandles`.
#[test]
fn a_marked_file_is_inherited_under_its_value() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let host = std::env::temp_dir().join(format!("wie-inherit-file-{}", std::process::id()));
    std::fs::write(&host, b"").expect("seed the host file");
    crate::kernel32::mount_host_file(&mut parent, "C:\\out.log", &host).expect("mount");
    let handle = crate::kernel32::open_guest_path(&mut parent, "C:\\out.log").expect("open");
    assert!(parent.kernel.sync.inherited_handles().is_empty());

    parent.kernel.sync.set_inheritable(handle, true);
    let inherited = parent.kernel.sync.inherited_handles();
    crate::port::apply_inherited_spawn(&mut child, &inherited, &crate::ipc::SpawnStdio::default());
    let file = child.kernel.sync.file_mut(handle).expect("inherited file");
    file.write_at(0, b"from the child").expect("write");
    assert_eq!(std::fs::read(&host).expect("read"), b"from the child");
    std::fs::remove_file(&host).expect("clean up");
}

#[test]
fn a_file_crosses_and_stays_shared() {
    let (_engine, mut parent, mut child) = engine_and_two_states();
    let host = std::env::temp_dir().join(format!("wie-xproc-file-{}", std::process::id()));
    std::fs::write(&host, b"old").expect("seed the host file");
    crate::kernel32::mount_host_file(&mut parent, "C:\\shared.bin", &host).expect("mount");
    let source = crate::kernel32::open_guest_path(&mut parent, "C:\\shared.bin").expect("open");

    let described = xproc::describe(&mut parent, source).expect("describe a file");
    let copy = xproc::insert(&mut child, described.clone(), 0, false).expect("insert");

    let written = parent.kernel.sync.file_mut(source).expect("source");
    written.write_at(3, b"er").expect("write");
    let copied = child.kernel.sync.file(copy).expect("open file");
    assert_eq!(copied.handle, copy);
    assert_eq!(copied.contents().expect("read"), b"older");
    assert!(xproc::close_source(&mut parent, source));
    assert!(parent.kernel.sync.file(source).is_none());
    std::fs::remove_file(&host).expect("remove the host file");
}

#[test]
fn object_kinds_that_cannot_cross_report_it_instead_of_a_bogus_handle() {
    let (_engine, mut parent, _child) = engine_and_two_states();
    // A console std handle: one host terminal, not one per session.
    assert_eq!(
        xproc::describe(&mut parent, crate::kernel32::FAKE_STDOUT_HANDLE)
            .expect_err("a std handle cannot cross a session boundary"),
        50,
        "ERROR_NOT_SUPPORTED"
    );
    // A file mapping built from a real file handle is a per-session snapshot,
    // so it cannot be handed to another session either.
    let (mapping_handle, _object) =
        parent
            .kernel
            .sync
            .register_file_mapping("C:\\data.bin".to_owned(), None, 4096);
    assert_eq!(
        xproc::describe(&mut parent, mapping_handle)
            .expect_err("a per-session file mapping cannot cross"),
        50,
        "ERROR_NOT_SUPPORTED"
    );
}

#[test]
fn an_unknown_handle_is_invalid_rather_than_unsupported() {
    let (_engine, mut parent, _child) = engine_and_two_states();
    assert_eq!(
        xproc::describe(&mut parent, 0xDEAD_BEEF).expect_err("no table names this value"),
        6,
        "ERROR_INVALID_HANDLE"
    );
}

/// The handler's first-entry contract: a target in another process records the
/// write-back slot and hands the request to the runtime.
#[test]
fn duplicate_handle_into_a_child_defers_to_the_runtime() {
    let (mut engine, mut parent, mut child) = engine_and_two_states();
    let (event_handle, _object) = parent.kernel.sync.register_event(true, false);
    let (process_handle, _object) = parent.kernel.sync.register_process(0x2345);
    let out_va = 0x4800_u64;
    write_regs(
        &mut engine,
        u64::MAX,
        event_handle,
        process_handle,
        out_va,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, 0);
    set_arg(&mut engine, 5, 0);
    set_arg(&mut engine, 6, 0);

    let caller_tid = parent.active_tid();
    let error = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .err()
    .expect("the handler defers a cross-process copy to the runtime");
    let signal = error
        .downcast::<crate::state::WinApiControlSignal>()
        .expect("a control signal, not a failure");
    match signal {
        crate::state::WinApiControlSignal::CrossProcessDuplicateRequested {
            source_pid,
            source_handle,
            target_pid,
            close_source,
            ..
        } => {
            assert_eq!(source_pid, None, "the source is this process");
            assert_eq!(source_handle, event_handle);
            assert_eq!(target_pid, Some(0x2345));
            assert!(!close_source);
        }
        other => panic!("unexpected signal: {other:?}"),
    }

    // What the runtime does: describe under the parent's lock, insert under the
    // child's, then answer the slot.
    let described = xproc::describe(&mut parent, event_handle).expect("describe");
    let child_handle = xproc::insert(&mut child, described.clone(), 0, false).expect("insert");
    assert!(
        parent
            .window_state()
            .set_cross_duplicate_result(caller_tid, Ok(child_handle)),
        "the pending slot belongs to the calling thread"
    );

    // The re-entry writes the value the TARGET allocated, and TRUE.
    let returned = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("re-entry");
    assert_eq!(returned.return_value, 1);
    assert_eq!(read_guest_u64(&mut engine, out_va), child_handle);
    assert_eq!(parent.process.last_error, 0);
}

/// A target process that already exited is `ERROR_INVALID_HANDLE`: the handles
/// of a dead process cannot be written.
#[test]
fn duplicate_handle_into_an_exited_child_fails() {
    let (mut engine, mut parent, _child) = engine_and_two_states();
    let (event_handle, _object) = parent.kernel.sync.register_event(true, false);
    let (process_handle, process) = parent.kernel.sync.register_process(0x3456);
    process.finish(0);
    write_regs(
        &mut engine,
        u64::MAX,
        event_handle,
        process_handle,
        0x4800,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, 0);
    set_arg(&mut engine, 5, 0);
    set_arg(&mut engine, 6, 0);

    let returned = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("a failed duplication is an answer, not an error");
    assert_eq!(returned.return_value, 0, "FALSE");
    assert_eq!(parent.process.last_error, 6, "ERROR_INVALID_HANDLE");
}

/// A non-zero, non-pseudohandle process handle that names no process is
/// refused rather than read as "this process".
#[test]
fn duplicate_handle_rejects_a_bogus_process_handle() {
    let (mut engine, mut parent, _child) = engine_and_two_states();
    let (event_handle, _object) = parent.kernel.sync.register_event(true, false);
    write_regs(&mut engine, 0x7777, event_handle, 0, 0x4800, STACK_TOP);
    set_arg(&mut engine, 4, 0);
    set_arg(&mut engine, 5, 0);
    set_arg(&mut engine, 6, 0);

    let returned = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("an invalid source process handle is an answer");
    assert_eq!(returned.return_value, 0);
    assert_eq!(parent.process.last_error, 6, "ERROR_INVALID_HANDLE");
}
