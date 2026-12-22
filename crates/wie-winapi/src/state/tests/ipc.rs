//! Cross-process IPC tests: handle inheritance with `CreatePipe` stdio
//! redirection, named sections, named sync objects, the SCM, and local
//! RPC/COM registration.
//!
//! Every "cross-process" property is exercised with **two** `WinApiState`
//! instances, which is exactly what two guest processes are here: separate
//! engines, separate handle tables, and the one process-wide registry in
//! `crate::ipc` between them. Object names carry the process id so parallel
//! test threads cannot collide in that shared registry.
use super::*;
use wie_cpu::IcedCpu;

/// Write one Win64 stack argument (`arg(engine, index)`) above the home space.
fn set_arg(engine: &mut IcedCpu, index: usize, value: u64) {
    let address = STACK_TOP + 0x28 + 8 * (index as u64 - 4);
    engine
        .mem_write(address, &value.to_le_bytes())
        .expect("write stack argument");
}

fn read_guest_u32(engine: &mut IcedCpu, address: u64) -> u32 {
    let mut raw = [0_u8; 4];
    engine.mem_read(address, &mut raw).expect("read guest u32");
    u32::from_le_bytes(raw)
}

fn read_guest_u64(engine: &mut IcedCpu, address: u64) -> u64 {
    let mut raw = [0_u8; 8];
    engine.mem_read(address, &mut raw).expect("read guest u64");
    u64::from_le_bytes(raw)
}

fn unique(prefix: &str) -> String {
    format!("wie-{prefix}-{}", std::process::id())
}

/// Guest address of the heap control page in the test fixture
/// (`winapi_state_default_with_bump_heap` seeds a heap over [0x2000, 0x10000)
/// and attaches this page).
const HEAP_CTRL_VA: u64 = 0x2000;

/// A test engine and state with the guest heap's bump cursor seeded.
///
/// Handlers that materialize a guest string (the SCM's `QUERY_SERVICE_CONFIG`,
/// RPC's string bindings) go through `GuestHeap::alloc_coherent`, which pulls
/// the bump cursor out of the guest control page. A session initialises that
/// page during startup; a bare test fixture has to seed it, exactly as
/// `dispatch_table::census_tests` does.
fn engine_and_state() -> (IcedCpu, WinApiState) {
    let mut engine = test_engine();
    engine
        .mem_write(HEAP_CTRL_VA, &HEAP_CTRL_VA.to_le_bytes())
        .expect("seed the guest heap bump cursor");
    (engine, default_winapi_state())
}

/// Write a `SECURITY_ATTRIBUTES` with `bInheritHandle = TRUE` at `address`.
fn write_inheritable_security_attributes(engine: &mut IcedCpu, address: u64) {
    engine.mem_write(address, &24_u32.to_le_bytes()).ok();
    engine.mem_write(address + 16, &1_u32.to_le_bytes()).ok();
}

/// `CreatePipe` + `bInheritHandles`: a parent's anonymous pipe survives into a
/// child `WinApiState`, the child's `GetStdHandle` resolves to the inherited
/// handle value, and bytes written by the child arrive in the parent.
#[test]
fn ipc_create_pipe_inherit_stdio_redirection_across_sessions() {
    let (mut engine, mut parent) = engine_and_state();

    // SECURITY_ATTRIBUTES.bInheritHandle = TRUE, nSize = 0x1000.
    let attributes = 0x4000_u64;
    write_inheritable_security_attributes(&mut engine, attributes);
    let read_out = 0x4100_u64;
    let write_out = 0x4108_u64;
    write_regs(
        &mut engine,
        read_out,
        write_out,
        attributes,
        0x1000,
        STACK_TOP,
    );
    let created = kernel32::handle_create_pipe(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreatePipe");
    assert_eq!(created.return_value, 1, "CreatePipe succeeds");
    let read_handle = read_guest_u64(&mut engine, read_out);
    let write_handle = read_guest_u64(&mut engine, write_out);
    assert_ne!(read_handle, 0, "read handle");
    assert_ne!(write_handle, 0, "write handle");
    assert_ne!(read_handle, write_handle, "distinct ends");
    assert!(
        parent.kernel.sync.is_inheritable(read_handle)
            && parent.kernel.sync.is_inheritable(write_handle),
        "SECURITY_ATTRIBUTES.bInheritHandle marks both ends"
    );

    // GetHandleInformation reports HANDLE_FLAG_INHERIT.
    let flags_out = 0x4110_u64;
    write_regs(&mut engine, write_handle, flags_out, 0, 0, STACK_TOP);
    let info = kernel32::handle_get_handle_information(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("GetHandleInformation");
    assert_eq!(info.return_value, 1);
    assert_eq!(read_guest_u32(&mut engine, flags_out), 1, "inherit flag");

    // SetHandleInformation clears it again, and the flag follows.
    write_regs(&mut engine, write_handle, 0x1, 0, 0, STACK_TOP);
    let cleared = kernel32::handle_set_handle_information(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("SetHandleInformation");
    assert_eq!(cleared.return_value, 1);
    assert!(!parent.kernel.sync.is_inheritable(write_handle));
    // Restore it for the inheritance snapshot.
    write_regs(&mut engine, write_handle, 0x1, 0x1, 0, STACK_TOP);
    let restored = kernel32::handle_set_handle_information(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("SetHandleInformation restore");
    assert_eq!(restored.return_value, 1);

    // DuplicateHandle on a pipe end: a second entry over the same ring, marked
    // inheritable by `bInheritHandle`, so a child receives the copy too.
    let duplicate_out = 0x4800_u64;
    write_regs(
        &mut engine,
        u64::MAX,
        write_handle,
        u64::MAX,
        duplicate_out,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, 0);
    set_arg(&mut engine, 5, 1); // bInheritHandle
    set_arg(&mut engine, 6, 0);
    let duplicated = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("DuplicateHandle");
    assert_eq!(duplicated.return_value, 1);
    let duplicate_handle = read_guest_u64(&mut engine, duplicate_out);
    assert_ne!(duplicate_handle, write_handle, "a fresh handle value");
    assert!(
        parent.kernel.sync.is_inheritable(duplicate_handle),
        "bInheritHandle marks the copy"
    );
    let original_end = parent
        .kernel
        .sync
        .pipe_end(write_handle)
        .expect("original end");
    let duplicate_end = parent.kernel.sync.pipe_end(duplicate_handle).expect("copy");
    assert!(
        Arc::ptr_eq(&original_end.pipe, &duplicate_end.pipe),
        "both handles name the same pipe"
    );

    // The parent's `bInheritHandles` snapshot names every inheritable end.
    let inherited = parent.kernel.sync.inherited_handles();
    assert_eq!(
        inherited.len(),
        3,
        "both pipe ends plus the DuplicateHandle copy"
    );
    assert_eq!(inherited[0].handle, read_handle);
    assert_eq!(inherited[1].handle, write_handle);
    assert_eq!(inherited[2].handle, duplicate_handle);

    // A child session gets them under the parent's handle values, with the
    // parent's stdout handle redirected onto the pipe write end.
    let (mut child_engine, mut child) = engine_and_state();
    crate::port::apply_inherited_spawn(
        &mut child,
        &inherited,
        &crate::ipc::SpawnStdio {
            std_handles: Some([read_handle, write_handle, write_handle]),
            crt_files: b"crt descriptors".to_vec(),
            ..crate::ipc::SpawnStdio::default()
        },
    );
    // The CRT's descriptor table reaches the child through `lpReserved2`, at
    // the same address each time.
    let info_va = 0x4A00_u64;
    for _ in 0..2 {
        write_regs(&mut child_engine, info_va, 0, 0, 0, STACK_TOP);
        kernel32::handle_get_startup_info_w(&mut HandlerContext::new(
            &mut child_engine,
            test_environment(),
            &mut child,
        ))
        .expect("GetStartupInfoW");
        let info = crate::guest_memory::read_typed_copy::<crate::guest_layout::StartupInfo>(
            &mut child_engine,
            info_va,
        )
        .expect("STARTUPINFO");
        assert_eq!(info.cb_reserved2, 15);
        assert_eq!(Some(info.lp_reserved2), child.ipc().crt_files_va);
        let mut table = [0_u8; 15];
        child_engine
            .mem_read(info.lp_reserved2, &mut table)
            .expect("lpReserved2");
        assert_eq!(&table, b"crt descriptors");
    }
    assert_eq!(
        child.ipc().std_handle(kernel32::STD_OUTPUT_HANDLE_ID),
        Some(write_handle),
        "STARTF_USESTDHANDLES redirects the child's stdout"
    );

    // GetStdHandle in the child answers the inherited value.
    write_regs(
        &mut child_engine,
        u64::from(kernel32::STD_OUTPUT_HANDLE_ID),
        0,
        0,
        0,
        STACK_TOP,
    );
    let std_out = crate::console::api::handle_get_std_handle(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("GetStdHandle");
    assert_eq!(std_out.return_value, write_handle);

    // The child writes to its stdout; the parent reads the bytes from the pipe.
    let child_text = b"child wrote this";
    let child_buffer = 0x4300_u64;
    let child_written = 0x4310_u64;
    child_engine.mem_write(child_buffer, child_text).ok();
    write_regs(
        &mut child_engine,
        write_handle,
        child_buffer,
        child_text.len() as u64,
        child_written,
        STACK_TOP,
    );
    let child_write = kernel32::handle_write_file(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("child WriteFile");
    assert_eq!(child_write.return_value, 1);
    assert_eq!(
        read_guest_u32(&mut child_engine, child_written),
        child_text.len() as u32
    );

    let parent_buffer = 0x4400_u64;
    let parent_read = 0x4410_u64;
    write_regs(
        &mut engine,
        read_handle,
        parent_buffer,
        64,
        parent_read,
        STACK_TOP,
    );
    let parent_read_result = kernel32::handle_read_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("parent ReadFile");
    assert_eq!(parent_read_result.return_value, 1);
    assert_eq!(
        read_guest_u32(&mut engine, parent_read),
        child_text.len() as u32
    );
    let mut received = vec![0_u8; child_text.len()];
    engine.mem_read(parent_buffer, &mut received).ok();
    assert_eq!(
        received, child_text,
        "the child's stdout reached the parent"
    );

    // Closing the LAST write end turns the parent's read into EOF (ERROR_BROKEN_PIPE).
    // Every copy is a reference — the child's inherited end and the
    // `DuplicateHandle` copy made above keep the write side open on their own,
    // which is what makes a guest's `DuplicateHandle` + `CloseHandle` sequence
    // (Chromium's channel hand-off) leave the peer's copy working.
    // Four write-side references exist by now: the parent's original, the copy
    // `DuplicateHandle` made here, and the same two inherited into the child.
    assert!(child.kernel.sync.release(write_handle).is_some());
    assert!(child.kernel.sync.release(duplicate_handle).is_some());
    assert!(parent.kernel.sync.release(duplicate_handle).is_some());
    assert!(parent.kernel.sync.release(write_handle).is_some());
    write_regs(
        &mut engine,
        read_handle,
        parent_buffer,
        64,
        parent_read,
        STACK_TOP,
    );
    let eof = kernel32::handle_read_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("parent ReadFile EOF");
    assert_eq!(eof.return_value, 0, "ReadFile reports the closed peer");
    assert_eq!(parent.process.last_error, 109, "ERROR_BROKEN_PIPE");
    assert_eq!(read_guest_u32(&mut engine, parent_read), 0, "zero bytes");
}

/// What libuv needs from a stdio pipe: a zero-byte read waits for data without
/// taking any, `PeekNamedPipe` counts the bytes and leaves them, and each end
/// refuses the other end's operation.
#[test]
fn ipc_anonymous_pipe_serves_libuv_style_readers() {
    const BUFFER: u64 = 0x4600;
    const COUNT: u64 = 0x4700;
    let (mut engine, mut state) = engine_and_state();
    write_regs(&mut engine, 0x4500, 0x4508, 0, 0x100, STACK_TOP);
    kernel32::handle_create_pipe(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreatePipe");
    let read_end = read_guest_u64(&mut engine, 0x4500);
    let write_end = read_guest_u64(&mut engine, 0x4508);

    // `None` is a parked call.
    let mut read = |state: &mut WinApiState, handle: u64, length: u64| {
        write_regs(&mut engine, handle, BUFFER, length, COUNT, STACK_TOP);
        set_arg(&mut engine, 4, 0);
        kernel32::handle_read_file(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .ok()
        .map(|result| (result.return_value, read_guest_u32(&mut engine, COUNT)))
    };
    assert_eq!(read(&mut state, read_end, 0), None, "waits for data");
    assert_eq!(read(&mut state, write_end, 4), Some((0, 0)));
    assert_eq!(state.process.last_error, 5, "ERROR_ACCESS_DENIED");

    engine.mem_write(BUFFER, b"ping").expect("payload");
    write_regs(&mut engine, write_end, BUFFER, 4, COUNT, STACK_TOP);
    set_arg(&mut engine, 4, 0);
    kernel32::handle_write_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("WriteFile");

    // PeekNamedPipe(handle, NULL, 0, NULL, &total, NULL).
    write_regs(&mut engine, read_end, 0, 0, 0, STACK_TOP);
    set_arg(&mut engine, 4, COUNT);
    set_arg(&mut engine, 5, 0);
    let peeked = kernel32::os_floor::handle_peek_named_pipe(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("PeekNamedPipe");
    assert_eq!(peeked.return_value, 1);
    assert_eq!(read_guest_u32(&mut engine, COUNT), 4);

    let mut read = |state: &mut WinApiState, length: u64| {
        write_regs(&mut engine, read_end, BUFFER, length, COUNT, STACK_TOP);
        set_arg(&mut engine, 4, 0);
        let result = kernel32::handle_read_file(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .expect("ReadFile with data queued");
        (result.return_value, read_guest_u32(&mut engine, COUNT))
    };
    assert_eq!(read(&mut state, 0), (1, 0), "takes nothing");
    assert_eq!(read(&mut state, 16), (1, 4), "the bytes are still there");
}

/// A `CreatePipe` read with nothing queued parks (the peer must run) instead of
/// returning EOF, and a write to a closed read end reports broken pipe.
#[test]
fn ipc_pipe_parks_when_empty_and_reports_broken_pipe() {
    let (mut engine, mut parent) = engine_and_state();
    let read_out = 0x4500_u64;
    let write_out = 0x4508_u64;
    write_regs(&mut engine, read_out, write_out, 0, 0x100, STACK_TOP);
    let created = kernel32::handle_create_pipe(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreatePipe");
    assert_eq!(created.return_value, 1);
    let read_handle = read_guest_u64(&mut engine, read_out);
    let write_handle = read_guest_u64(&mut engine, write_out);

    // Empty read parks.
    write_regs(&mut engine, read_handle, 0x4600, 16, 0x4610, STACK_TOP);
    let parked = kernel32::handle_read_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ));
    match parked {
        Err(error) => assert!(
            format!("{error}").contains("host park"),
            "an empty pipe read parks the host thread: {error}"
        ),
        Ok(result) => panic!("empty pipe read must park, got {result:?}"),
    }

    // Closing the read end makes the write fail with ERROR_BROKEN_PIPE.
    assert!(parent.kernel.sync.release(read_handle).is_some());
    engine.mem_write(0x4700, b"data").ok();
    write_regs(&mut engine, write_handle, 0x4700, 4, 0x4710, STACK_TOP);
    let broken = kernel32::handle_write_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("WriteFile broken pipe");
    assert_eq!(broken.return_value, 0);
    assert_eq!(parent.process.last_error, 109, "ERROR_BROKEN_PIPE");
}

/// A named file-mapping section is shared: the parent maps it, writes, unmaps;
/// a second session opens it by name and reads the same bytes.
#[test]
fn mapping_named_section_is_shared_between_sessions() {
    let name = unique("section");
    let (mut engine, mut parent) = engine_and_state();

    // CreateFileMappingW(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 64, name)
    let name_va = 0x5000_u64;
    write_guest_utf16(&mut engine, name_va, &name);
    write_regs(&mut engine, u64::MAX, 0, 4, 0, STACK_TOP);
    set_arg(&mut engine, 4, 64);
    set_arg(&mut engine, 5, name_va);
    let created = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreateFileMappingW");
    let mapping = created.return_value;
    assert_ne!(mapping, 0, "named section handle");
    assert_eq!(parent.process.last_error, 0);

    // A second CreateFileMappingW under the same name reports ERROR_ALREADY_EXISTS
    // and the same object.
    write_regs(&mut engine, u64::MAX, 0, 4, 0, STACK_TOP);
    set_arg(&mut engine, 4, 64);
    set_arg(&mut engine, 5, name_va);
    let again = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreateFileMappingW again");
    let second_handle = again.return_value;
    assert_ne!(second_handle, 0, "a second handle to the same section");
    assert_eq!(parent.process.last_error, 183, "ERROR_ALREADY_EXISTS");
    let first_section = parent.kernel.sync.section(mapping).expect("first section");
    let second_section = parent
        .kernel
        .sync
        .section(second_handle)
        .expect("second section");
    assert!(
        Arc::ptr_eq(&first_section, &second_section),
        "one section object behind two handles"
    );

    // The parent maps, writes and unmaps (the write-back point).
    write_regs(&mut engine, mapping, 2, 0, 0, STACK_TOP);
    set_arg(&mut engine, 4, 0);
    let view = kernel32::handle_map_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("MapViewOfFile");
    let view_base = view.return_value;
    assert_ne!(view_base, 0, "view base");
    engine.mem_write(view_base, b"shared-section bytes").ok();
    write_regs(&mut engine, view_base, 0, 0, 0, STACK_TOP);
    let unmapped = kernel32::handle_unmap_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("UnmapViewOfFile");
    assert_eq!(unmapped.return_value, 1);

    // A second session opens the section by name and sees those bytes.
    let (mut child_engine, mut child) = engine_and_state();
    let child_name_va = 0x5200_u64;
    write_guest_utf16(&mut child_engine, child_name_va, &name);
    write_regs(
        &mut child_engine,
        0x000f_0003,
        0,
        child_name_va,
        0,
        STACK_TOP,
    );
    let opened = kernel32::handle_open_file_mapping_w(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("OpenFileMappingW");
    let child_mapping = opened.return_value;
    assert_ne!(child_mapping, 0, "the name is visible in the other session");

    write_regs(&mut child_engine, child_mapping, 2, 0, 0, STACK_TOP);
    set_arg(&mut child_engine, 4, 0);
    let child_view = kernel32::handle_map_view_of_file(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("child MapViewOfFile");
    let child_base = child_view.return_value;
    assert_ne!(child_base, 0);
    let mut read_back = vec![0_u8; 20];
    child_engine.mem_read(child_base, &mut read_back).ok();
    assert_eq!(&read_back, b"shared-section bytes");

    // An unknown name is ERROR_FILE_NOT_FOUND.
    let missing_name = unique("section-missing");
    let missing_va = 0x5300_u64;
    write_guest_utf16(&mut child_engine, missing_va, &missing_name);
    write_regs(&mut child_engine, 0x000f_0003, 0, missing_va, 0, STACK_TOP);
    let missing = kernel32::handle_open_file_mapping_w(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("OpenFileMappingW missing");
    assert_eq!(missing.return_value, 0);
    assert_eq!(child.process.last_error, 2, "ERROR_FILE_NOT_FOUND");
}

/// Named events, mutexes and semaphores are one object across sessions.
#[test]
fn ipc_named_sync_objects_are_shared_between_sessions() {
    let event_name = unique("event");
    let mutex_name = unique("mutex");
    let semaphore_name = unique("semaphore");

    let (mut engine, mut parent) = engine_and_state();
    let (mut child_engine, mut child) = engine_and_state();

    // Parent creates all three by name.
    let event_name_va = 0x6000_u64;
    write_guest_utf16(&mut engine, event_name_va, &event_name);
    write_regs(&mut engine, 0, 1, 0, event_name_va, STACK_TOP);
    let event = kernel32::handle_create_event_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreateEventW");
    let parent_event = event.return_value;
    assert_ne!(parent_event, 0);
    assert_eq!(parent.process.last_error, 0, "first creation is fresh");

    let semaphore_name_va = 0x6100_u64;
    write_guest_utf16(&mut engine, semaphore_name_va, &semaphore_name);
    write_regs(&mut engine, 0, 1, 4, semaphore_name_va, STACK_TOP);
    let semaphore = kernel32::handle_create_semaphore_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreateSemaphoreW");
    let parent_semaphore = semaphore.return_value;
    assert_ne!(parent_semaphore, 0);

    let mutex_name_va = 0x6200_u64;
    write_guest_utf16(&mut engine, mutex_name_va, &mutex_name);
    write_regs(&mut engine, 0, 0, mutex_name_va, 0, STACK_TOP);
    let mutex = kernel32::handle_create_mutex_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreateMutexW");
    let parent_mutex = mutex.return_value;
    assert_ne!(parent_mutex, 0);

    // Child opens the same three names.
    let child_event_name_va = 0x6300_u64;
    write_guest_utf16(&mut child_engine, child_event_name_va, &event_name);
    write_regs(
        &mut child_engine,
        0x0010_0000,
        0,
        child_event_name_va,
        0,
        STACK_TOP,
    );
    let opened_event = kernel32::handle_open_event_w(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("OpenEventW");
    let child_event_handle = opened_event.return_value;
    assert_ne!(child_event_handle, 0, "the event name is shared");

    let child_semaphore_name_va = 0x6400_u64;
    write_guest_utf16(&mut child_engine, child_semaphore_name_va, &semaphore_name);
    write_regs(
        &mut child_engine,
        0x0010_0000,
        0,
        child_semaphore_name_va,
        0,
        STACK_TOP,
    );
    let opened_semaphore = kernel32::handle_open_semaphore_w(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("OpenSemaphoreW");
    assert_ne!(opened_semaphore.return_value, 0);

    let child_mutex_name_va = 0x6500_u64;
    write_guest_utf16(&mut child_engine, child_mutex_name_va, &mutex_name);
    write_regs(
        &mut child_engine,
        0x0010_0000,
        0,
        child_mutex_name_va,
        0,
        STACK_TOP,
    );
    let opened_mutex = kernel32::handle_open_mutex_w(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("OpenMutexW");
    assert_ne!(opened_mutex.return_value, 0);

    // The two handles are the SAME object: `SetEvent` in the parent signals
    // the object the child holds.
    let parent_object = parent
        .kernel
        .sync
        .object(parent_event)
        .cloned()
        .expect("parent event object");
    let child_object = child
        .kernel
        .sync
        .object(child_event_handle)
        .cloned()
        .expect("child event object");
    let (crate::KernelObject::Event(parent_arc), crate::KernelObject::Event(child_arc)) =
        (parent_object, child_object)
    else {
        panic!("both handles must be events");
    };
    assert!(
        Arc::ptr_eq(&parent_arc, &child_arc),
        "one event object behind two handle values"
    );
    assert!(!child_arc.is_signaled());
    write_regs(&mut engine, parent_event, 0, 0, 0, STACK_TOP);
    let signaled = kernel32::handle_set_event(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("SetEvent");
    assert_eq!(signaled.return_value, 1);
    assert!(
        child_arc.is_signaled(),
        "the child observes the parent's SetEvent"
    );

    // An unknown name is ERROR_FILE_NOT_FOUND.
    let unknown_va = 0x6600_u64;
    write_guest_utf16(&mut child_engine, unknown_va, &unique("event-absent"));
    write_regs(&mut child_engine, 0x0010_0000, 0, unknown_va, 0, STACK_TOP);
    let unknown = kernel32::handle_open_event_w(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("OpenEventW unknown");
    assert_eq!(unknown.return_value, 0);
    assert_eq!(child.process.last_error, 2, "ERROR_FILE_NOT_FOUND");
}

/// The SCM lifecycle: create, open, query, start, control, enumerate, delete.
#[test]
fn scm_service_lifecycle_create_start_stop_delete() {
    let service_name = format!("Wie Test Service {}", std::process::id());
    let display_name = "WIE Test Service";
    let binary = r"C:\wie\test-service.exe";

    let (mut engine, mut state) = engine_and_state();

    // OpenSCManagerW(NULL, NULL, SC_MANAGER_ALL_ACCESS)
    write_regs(&mut engine, 0, 0, 0xf003f, 0, STACK_TOP);
    let manager = advapi32::services::handle_open_sc_manager_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("OpenSCManagerW");
    let manager_handle = manager.return_value;
    assert_ne!(manager_handle, 0, "manager handle");

    // CreateServiceW.
    let name_va = 0x7000_u64;
    let display_va = 0x7100_u64;
    let binary_va = 0x7200_u64;
    write_guest_utf16(&mut engine, name_va, &service_name);
    write_guest_utf16(&mut engine, display_va, display_name);
    write_guest_utf16(&mut engine, binary_va, binary);
    write_regs(
        &mut engine,
        manager_handle,
        name_va,
        display_va,
        0xf01ff,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, 0x10); // SERVICE_WIN32_OWN_PROCESS
    set_arg(&mut engine, 5, 3); // SERVICE_DEMAND_START
    set_arg(&mut engine, 6, 1); // SERVICE_ERROR_NORMAL
    set_arg(&mut engine, 7, binary_va);
    let created = advapi32::services::handle_create_service_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateServiceW");
    let service_handle = created.return_value;
    assert_ne!(service_handle, 0, "service handle");
    assert_eq!(state.process.last_error, 0);

    // A second CreateServiceW with the same name is ERROR_SERVICE_EXISTS.
    write_regs(
        &mut engine,
        manager_handle,
        name_va,
        display_va,
        0xf01ff,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, 0x10);
    set_arg(&mut engine, 5, 3);
    set_arg(&mut engine, 6, 1);
    set_arg(&mut engine, 7, binary_va);
    let duplicate = advapi32::services::handle_create_service_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateServiceW duplicate");
    assert_eq!(duplicate.return_value, 0);
    assert_eq!(state.process.last_error, 1073, "ERROR_SERVICE_EXISTS");

    // OpenServiceW finds it.
    write_regs(&mut engine, manager_handle, name_va, 0xf01ff, 0, STACK_TOP);
    let opened = advapi32::services::handle_open_service_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("OpenServiceW");
    let opened_handle = opened.return_value;
    assert_ne!(opened_handle, 0);

    // QueryServiceStatus: STOPPED before the start.
    let status_va = 0x7300_u64;
    write_regs(&mut engine, opened_handle, status_va, 0, 0, STACK_TOP);
    let status = advapi32::services::handle_query_service_status(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("QueryServiceStatus");
    assert_eq!(status.return_value, 1);
    assert_eq!(read_guest_u32(&mut engine, status_va), 0x10, "service type");
    assert_eq!(
        read_guest_u32(&mut engine, status_va + 4),
        advapi32::services::SERVICE_STOPPED,
        "SERVICE_STOPPED"
    );

    // StartServiceW → SERVICE_RUNNING.
    write_regs(&mut engine, opened_handle, 0, 0, 0, STACK_TOP);
    let started = advapi32::services::handle_start_service_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("StartServiceW");
    assert_eq!(started.return_value, 1);
    write_regs(&mut engine, opened_handle, status_va, 0, 0, STACK_TOP);
    let running = advapi32::services::handle_query_service_status(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("QueryServiceStatus running");
    assert_eq!(running.return_value, 1);
    assert_eq!(
        read_guest_u32(&mut engine, status_va + 4),
        advapi32::services::SERVICE_RUNNING,
        "SERVICE_RUNNING"
    );
    assert_eq!(
        read_guest_u32(&mut engine, status_va + 8) & 1,
        1,
        "SERVICE_ACCEPT_STOP is advertised"
    );

    // QueryServiceStatusEx carries the pid as well (36-byte body).
    let ex_buffer = 0x7400_u64;
    let ex_needed = 0x7410_u64;
    write_regs(&mut engine, opened_handle, 0, ex_buffer, 36, STACK_TOP);
    set_arg(&mut engine, 4, ex_needed);
    let extended = advapi32::services::handle_query_service_status_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("QueryServiceStatusEx");
    assert_eq!(extended.return_value, 1);
    assert_eq!(read_guest_u32(&mut engine, ex_needed), 36);
    assert_eq!(
        read_guest_u32(&mut engine, ex_buffer + 4),
        advapi32::services::SERVICE_RUNNING
    );

    // QueryServiceConfigW reports the binary path `CreateServiceW` stored.
    let config_buffer = 0x7450_u64;
    // Well past the 72-byte body: `pcbBytesNeeded` must not land on the
    // `lpBinaryPathName` slot the assertions read.
    let config_needed = 0x74c0_u64;
    write_regs(
        &mut engine,
        opened_handle,
        config_buffer,
        72,
        config_needed,
        STACK_TOP,
    );
    let config = advapi32::services::handle_query_service_config_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("QueryServiceConfigW");
    assert_eq!(config.return_value, 1);
    assert_eq!(read_guest_u32(&mut engine, config_buffer), 0x10, "type");
    assert_eq!(
        read_guest_u32(&mut engine, config_buffer + 4),
        3,
        "demand start"
    );
    let binary_pointer = read_guest_u64(&mut engine, config_buffer + 16);
    assert_ne!(binary_pointer, 0, "lpBinaryPathName was materialized");
    assert_eq!(
        read_guest_utf16_raw(&mut engine, binary_pointer, 64),
        binary,
        "the stored binary path round-trips"
    );

    // ControlService(SERVICE_CONTROL_STOP) → STOPPED.
    write_regs(&mut engine, opened_handle, 1, status_va, 0, STACK_TOP);
    let stopped = advapi32::services::handle_control_service(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("ControlService");
    assert_eq!(stopped.return_value, 1);
    assert_eq!(
        read_guest_u32(&mut engine, status_va + 4),
        advapi32::services::SERVICE_STOPPED
    );

    // A second session sees the same database (the SCM is process-wide).
    let (mut other_engine, mut other) = engine_and_state();
    write_guest_utf16(&mut other_engine, name_va, &service_name);
    write_regs(
        &mut other_engine,
        manager_handle,
        name_va,
        0xf01ff,
        0,
        STACK_TOP,
    );
    let cross_session = advapi32::services::handle_open_service_w(&mut HandlerContext::new(
        &mut other_engine,
        test_environment(),
        &mut other,
    ))
    .expect("OpenServiceW from another session");
    assert_ne!(cross_session.return_value, 0);

    // EnumServicesStatusExW lists it.
    let enum_buffer = 0x7500_u64;
    let enum_needed = 0x7600_u64;
    let enum_returned = 0x7608_u64;
    write_regs(&mut engine, manager_handle, 0, 0, 0, STACK_TOP);
    set_arg(&mut engine, 4, 0x30); // SERVICE_WIN32
    set_arg(&mut engine, 5, 3); // SERVICE_STATE_ALL
    set_arg(&mut engine, 6, enum_buffer);
    set_arg(&mut engine, 7, 52 * 8);
    set_arg(&mut engine, 8, enum_needed);
    set_arg(&mut engine, 9, enum_returned);
    let enumerated = advapi32::services::handle_enum_services_status_ex_w(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    )
    .expect("EnumServicesStatusExW");
    assert_eq!(enumerated.return_value, 1);
    assert!(
        read_guest_u32(&mut engine, enum_returned) >= 1,
        "the created service is enumerated"
    );

    // DeleteService then OpenService fails with ERROR_SERVICE_DOES_NOT_EXIST.
    write_regs(&mut engine, opened_handle, 0, 0, 0, STACK_TOP);
    let deleted = advapi32::services::handle_delete_service(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("DeleteService");
    assert_eq!(deleted.return_value, 1);
    write_regs(&mut engine, manager_handle, name_va, 0xf01ff, 0, STACK_TOP);
    let gone = advapi32::services::handle_open_service_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("OpenServiceW after delete");
    assert_eq!(gone.return_value, 0);
    assert_eq!(
        state.process.last_error, 1060,
        "ERROR_SERVICE_DOES_NOT_EXIST"
    );

    // CloseServiceHandle retires the manager handle.
    write_regs(&mut engine, manager_handle, 0, 0, 0, STACK_TOP);
    let closed = advapi32::services::handle_close_service_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CloseServiceHandle");
    assert_eq!(closed.return_value, 1);
    write_regs(&mut engine, manager_handle, 0, 0, 0, STACK_TOP);
    let closed_again = advapi32::services::handle_close_service_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CloseServiceHandle twice");
    assert_eq!(closed_again.return_value, 0);
    assert_eq!(state.process.last_error, 6, "ERROR_INVALID_HANDLE");
}

/// A guest service: `RegisterServiceCtrlHandlerEx` + `SetServiceStatus` update
/// the record the SCM reports, and `StartServiceCtrlDispatcher` starts the
/// service main on a guest thread and returns once it exits.
#[test]
fn service_ctrl_handler_status_and_dispatcher_run() {
    let service_name = format!("Wie Dispatcher Service {}", std::process::id());
    let (mut engine, mut state) = engine_and_state();

    // Publish the service through the SCM so a status update has a record.
    write_regs(&mut engine, 0, 0, 0xf003f, 0, STACK_TOP);
    let manager = advapi32::services::handle_open_sc_manager_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("OpenSCManagerW");
    let manager_handle = manager.return_value;
    let name_va = 0x8000_u64;
    let binary_va = 0x8100_u64;
    write_guest_utf16(&mut engine, name_va, &service_name);
    write_guest_utf16(&mut engine, binary_va, r"C:\wie\svc.exe");
    write_regs(&mut engine, manager_handle, name_va, 0, 0x20000, STACK_TOP);
    set_arg(&mut engine, 4, 0x10);
    set_arg(&mut engine, 5, 3);
    set_arg(&mut engine, 6, 1);
    set_arg(&mut engine, 7, binary_va);
    let created = advapi32::services::handle_create_service_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateServiceW");
    assert_ne!(created.return_value, 0);

    // RegisterServiceCtrlHandlerExW(name, handler VA, context VA).
    write_regs(&mut engine, name_va, 0x9000, 0x9100, 0, STACK_TOP);
    let status_handle = advapi32::services::handle_register_service_ctrl_handler_ex_w(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    )
    .expect("RegisterServiceCtrlHandlerExW");
    let status_handle_value = status_handle.return_value;
    assert_ne!(status_handle_value, 0, "SERVICE_STATUS_HANDLE");

    // SetServiceStatus(RUNNING) is stored and visible through the SCM.
    let status_va = 0x8200_u64;
    for (index, value) in [0x10_u32, advapi32::services::SERVICE_RUNNING, 1, 0, 0, 0, 0]
        .into_iter()
        .enumerate()
    {
        engine
            .mem_write(status_va + 4 * index as u64, &value.to_le_bytes())
            .ok();
    }
    write_regs(&mut engine, status_handle_value, status_va, 0, 0, STACK_TOP);
    let reported = advapi32::services::handle_set_service_status(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("SetServiceStatus");
    assert_eq!(reported.return_value, 1);

    // A different session queries the status the service reported.
    let (mut other_engine, mut other) = engine_and_state();
    write_guest_utf16(&mut other_engine, name_va, &service_name);
    write_regs(
        &mut other_engine,
        manager_handle,
        name_va,
        0x20000,
        0,
        STACK_TOP,
    );
    let opened = advapi32::services::handle_open_service_w(&mut HandlerContext::new(
        &mut other_engine,
        test_environment(),
        &mut other,
    ))
    .expect("OpenServiceW");
    assert_ne!(opened.return_value, 0);
    let query_va = 0x8300_u64;
    write_regs(
        &mut other_engine,
        opened.return_value,
        query_va,
        0,
        0,
        STACK_TOP,
    );
    let queried = advapi32::services::handle_query_service_status(&mut HandlerContext::new(
        &mut other_engine,
        test_environment(),
        &mut other,
    ))
    .expect("QueryServiceStatus");
    assert_eq!(queried.return_value, 1);
    assert_eq!(
        read_guest_u32(&mut other_engine, query_va + 4),
        advapi32::services::SERVICE_RUNNING,
        "the status the service reported is what the SCM answers"
    );

    // An unknown status handle is rejected.
    write_regs(&mut engine, 0xdead_beef, status_va, 0, 0, STACK_TOP);
    let bad_status = advapi32::services::handle_set_service_status(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("SetServiceStatus unknown handle");
    assert_eq!(bad_status.return_value, 0);
    assert_eq!(state.process.last_error, 6);

    // StartServiceCtrlDispatcherW: the table names the service and a guest
    // `ret` (0xC3) so the service main returns immediately.
    let service_main = 0x8400_u64;
    engine.mem_write(service_main, &[0xC3]).ok();
    let table_va = 0x8500_u64;
    engine
        .mem_write(table_va, &name_va.to_le_bytes())
        .expect("write SERVICE_TABLE_ENTRY name");
    engine
        .mem_write(table_va + 8, &service_main.to_le_bytes())
        .expect("write SERVICE_TABLE_ENTRY proc");
    write_regs(&mut engine, table_va, 0, 0, 0, STACK_TOP);
    let first_entry = advapi32::services::handle_start_service_ctrl_dispatcher_w(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    );
    let Err(error) = first_entry else {
        panic!("the dispatcher must park while the service main runs");
    };
    assert!(
        format!("{error}").contains("host park"),
        "dispatcher parks: {error}"
    );

    // The service main's thread is registered; finishing it lets the re-entry
    // return TRUE (the documented "returns when the last service stopped").
    if let Some(run) = state.services().dispatcher.clone()
        && run.tid != 0
    {
        // The spawn may have failed in a bare fixture (`tid == 0`); when it
        // succeeded, finish the service main's thread so the re-entry sees it
        // stopped.
        for object in state.kernel.sync.objects.values() {
            if let crate::KernelObject::Thread(thread) = object
                && thread.tid == run.tid
            {
                thread.finish(0);
            }
        }
    }
    write_regs(&mut engine, table_va, 0, 0, 0, STACK_TOP);
    let second_entry = advapi32::services::handle_start_service_ctrl_dispatcher_w(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    )
    .expect("StartServiceCtrlDispatcherW re-entry");
    assert_eq!(second_entry.return_value, 1, "dispatcher returns TRUE");
}

/// Local (LRPC) RPC: an endpoint registered by one session is bindable and
/// dispatchable from another, and the string-binding round trip survives.
#[test]
fn rpc_lrpc_endpoint_binding_and_dispatch_status() {
    let endpoint = format!("wie-lrpc-{}", std::process::id());
    let (mut engine, mut server) = engine_and_state();
    let (mut client_engine, mut client) = engine_and_state();

    // RpcServerUseProtseqEpW("ncalrpc", 10, endpoint, NULL)
    let protseq_va = 0x9000_u64;
    let endpoint_va = 0x9100_u64;
    write_guest_utf16(&mut engine, protseq_va, "ncalrpc");
    write_guest_utf16(&mut engine, endpoint_va, &endpoint);
    write_regs(&mut engine, protseq_va, 10, endpoint_va, 0, STACK_TOP);
    let registered = crate::rpcrt4::handle_server_use_protseq_ep_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("RpcServerUseProtseqEpW");
    assert_eq!(registered.return_value, 0, "RPC_S_OK");

    // An unsupported protocol sequence is rejected.
    write_guest_utf16(&mut engine, protseq_va, "ncacn_ip_tcp");
    write_regs(&mut engine, protseq_va, 10, endpoint_va, 0, STACK_TOP);
    let unsupported = crate::rpcrt4::handle_server_use_protseq_ep_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("RpcServerUseProtseqEpW unsupported");
    assert_eq!(
        unsupported.return_value, 1703,
        "RPC_S_PROTSEQ_NOT_SUPPORTED"
    );
    write_guest_utf16(&mut engine, protseq_va, "ncalrpc");

    // RpcStringBindingComposeW(NULL, "ncalrpc", NULL, endpoint, NULL, &binding)
    let out_va = 0x9200_u64;
    write_regs(&mut engine, 0, protseq_va, 0, endpoint_va, STACK_TOP);
    set_arg(&mut engine, 4, 0);
    set_arg(&mut engine, 5, out_va);
    let composed = crate::rpcrt4::handle_string_binding_compose_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("RpcStringBindingComposeW");
    assert_eq!(composed.return_value, 0);
    let binding_string_va = read_guest_u64(&mut engine, out_va);
    assert_ne!(binding_string_va, 0);
    let binding_text = read_guest_utf16_raw(&mut engine, binding_string_va, 64);
    assert_eq!(binding_text, format!("ncalrpc:@{endpoint}"));

    // RpcBindingFromStringBindingW in the CLIENT session: the endpoint the
    // server registered is visible through the shared registry.
    let client_binding_va = 0x9300_u64;
    write_guest_utf16(&mut client_engine, client_binding_va, &binding_text);
    let handle_out = 0x9400_u64;
    write_regs(
        &mut client_engine,
        client_binding_va,
        handle_out,
        0,
        0,
        STACK_TOP,
    );
    let bound = crate::rpcrt4::handle_binding_from_string_binding_w(&mut HandlerContext::new(
        &mut client_engine,
        test_environment(),
        &mut client,
    ))
    .expect("RpcBindingFromStringBindingW");
    assert_eq!(bound.return_value, 0);
    let binding_handle = read_guest_u64(&mut client_engine, handle_out);
    assert_ne!(binding_handle, 0);
    assert!(
        crate::rpcrt4::lock_rpc()
            .dispatch_status(binding_handle)
            .is_some(),
        "no interface registered yet → the call cannot be delivered"
    );

    // RpcServerRegisterIf + RpcServerListen, then the client's call is
    // deliverable (dispatch_status reports no error).
    write_regs(&mut engine, 0x1_0000, 0, 0, 0, STACK_TOP);
    set_arg(&mut engine, 4, 0);
    let interface_registered = crate::rpcrt4::handle_server_register_if(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("RpcServerRegisterIf");
    assert_eq!(interface_registered.return_value, 0);

    write_regs(&mut engine, 1, 10, 1, 0, STACK_TOP);
    let listening = crate::rpcrt4::handle_server_listen(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("RpcServerListen");
    assert_eq!(listening.return_value, 0);
    assert!(
        crate::rpcrt4::lock_rpc()
            .dispatch_status(binding_handle)
            .is_none(),
        "the client's binding now reaches the registered interface"
    );

    // NdrClientCall2 reports delivery status in the client session.
    write_regs(&mut client_engine, 0x1_0000, 0x2_0000, 0, 0, STACK_TOP);
    let call = crate::rpcrt4::handle_ndr_client_call(&mut HandlerContext::new(
        &mut client_engine,
        test_environment(),
        &mut client,
    ))
    .expect("NdrClientCall2");
    assert_eq!(call.return_value, 0, "the call is deliverable");

    // RpcBindingFree clears the handle.
    write_regs(&mut client_engine, handle_out, 0, 0, 0, STACK_TOP);
    let freed = crate::rpcrt4::handle_binding_free(&mut HandlerContext::new(
        &mut client_engine,
        test_environment(),
        &mut client,
    ))
    .expect("RpcBindingFree");
    assert_eq!(freed.return_value, 0);
    assert_eq!(read_guest_u64(&mut client_engine, handle_out), 0);

    // Stop listening: nothing is deliverable any more.
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    let stopped = crate::rpcrt4::handle_mgmt_stop_server_listening(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("RpcMgmtStopServerListening");
    assert_eq!(stopped.return_value, 0);
    write_regs(&mut client_engine, 0, 0, 0, 0, STACK_TOP);
    let unavailable = crate::rpcrt4::handle_ndr_client_call(&mut HandlerContext::new(
        &mut client_engine,
        test_environment(),
        &mut client,
    ))
    .expect("NdrClientCall2 after stop");
    assert_eq!(
        unavailable.return_value,
        u64::from(crate::rpcrt4::RPC_S_SERVER_UNAVAILABLE)
    );
}

/// A class object registered by one session is findable from another
/// (`CoRegisterClassObject` → `CoGetClassObject` → `CoRevokeClassObject`).
#[test]
fn rpc_com_class_object_registration_across_sessions() {
    let (mut engine, mut server) = engine_and_state();
    let (mut client_engine, mut client) = engine_and_state();

    // A CLSID with a distinctive layout: 0x11223344-5566-7788-99aa-bbccddeeff00.
    let class_id_va = 0xA000_u64;
    let guid: [u8; 16] = [
        0x44, 0x33, 0x22, 0x11, 0x66, 0x55, 0x88, 0x77, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
        0x00,
    ];
    engine.mem_write(class_id_va, &guid).ok();
    let cookie_va = 0xA100_u64;
    // CoRegisterClassObject(clsids, factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE, &cookie)
    write_regs(
        &mut engine,
        class_id_va,
        0xB000,
        u64::from(crate::ole32::CLSCTX_LOCAL_SERVER),
        1,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, cookie_va);
    let registered = crate::ole32::handle_co_register_class_object(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("CoRegisterClassObject");
    assert_eq!(registered.return_value, 0, "S_OK");
    let cookie = read_guest_u32(&mut engine, cookie_va);
    assert_ne!(cookie, 0, "registration cookie");

    // The other session resolves the CLSID and gets the same factory pointer.
    client_engine.mem_write(class_id_va, &guid).ok();
    let factory_out = 0xA200_u64;
    write_regs(
        &mut client_engine,
        class_id_va,
        u64::from(crate::ole32::CLSCTX_LOCAL_SERVER),
        0,
        0,
        STACK_TOP,
    );
    set_arg(&mut client_engine, 4, factory_out);
    let fetched = crate::ole32::handle_co_get_class_object(&mut HandlerContext::new(
        &mut client_engine,
        test_environment(),
        &mut client,
    ))
    .expect("CoGetClassObject");
    assert_eq!(fetched.return_value, 0, "S_OK");
    assert_eq!(
        read_guest_u64(&mut client_engine, factory_out),
        0xB000,
        "the client receives the factory the server published"
    );

    // Revoking makes it REGDB_E_CLASSNOTREG for the next client.
    write_regs(&mut engine, u64::from(cookie), 0, 0, 0, STACK_TOP);
    let revoked = crate::ole32::handle_co_revoke_class_object(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("CoRevokeClassObject");
    assert_eq!(revoked.return_value, 0);
    write_regs(
        &mut client_engine,
        class_id_va,
        u64::from(crate::ole32::CLSCTX_LOCAL_SERVER),
        0,
        0,
        STACK_TOP,
    );
    set_arg(&mut client_engine, 4, factory_out);
    let missing = crate::ole32::handle_co_get_class_object(&mut HandlerContext::new(
        &mut client_engine,
        test_environment(),
        &mut client,
    ))
    .expect("CoGetClassObject after revoke");
    assert_eq!(missing.return_value, 0x8004_0154, "REGDB_E_CLASSNOTREG");

    // The cookie validates too: revoking it twice is CO_E_OBJNOTREG.
    write_regs(&mut engine, u64::from(cookie), 0, 0, 0, STACK_TOP);
    let revoked_again = crate::ole32::handle_co_revoke_class_object(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut server,
    ))
    .expect("CoRevokeClassObject twice");
    assert_eq!(revoked_again.return_value, 0x8004_01DF, "CO_E_OBJNOTREG");
}

/// A pagefile-backed section created with no name is process-private, and it
/// must succeed: Chromium creates its shared-memory regions and its
/// `FieldTrialAllocator` this way on every startup, and treats a NULL handle as
/// fatal (`base::TerminateBecauseOutOfMemory`). The handle is the only name it
/// has, so `NtQuerySection` is the one way to ask what it is — and that is what
/// sizes the buffer the caller then maps.
#[test]
fn mapping_anonymous_pagefile_section_is_private_and_queryable() {
    const SECTION_BASIC_INFORMATION: u64 = 0;
    const SECTION_BASIC_SIZE: u32 = 24;
    const SECTION_INFO_VA: u64 = 0x6000;
    const RETURN_LENGTH_VA: u64 = 0x6100;
    const SIZE: u64 = 0x1_0000;

    let (mut engine, mut state) = engine_and_state();
    // CreateFileMappingW(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x10000, NULL)
    write_regs(&mut engine, u64::MAX, 0, 4, 0, STACK_TOP);
    set_arg(&mut engine, 4, SIZE);
    set_arg(&mut engine, 5, 0);
    let created = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW");
    let handle = created.return_value;
    assert_ne!(handle, 0, "an unnamed pagefile section must be created");
    assert_eq!(state.process.last_error, 0);
    let section = state
        .kernel
        .sync
        .section(handle)
        .expect("the section object");
    assert_eq!(section.size(), SIZE);
    assert!(
        crate::ipc::open_named_section("").is_none(),
        "an anonymous section joins no registry entry"
    );

    // The second one is a different section, not the same object again.
    write_regs(&mut engine, u64::MAX, 0, 4, 0, STACK_TOP);
    set_arg(&mut engine, 4, SIZE);
    set_arg(&mut engine, 5, 0);
    let second = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW again");
    assert_ne!(second.return_value, handle);
    assert!(
        !Arc::ptr_eq(
            &state.kernel.sync.section(handle).expect("first section"),
            &state
                .kernel
                .sync
                .section(second.return_value)
                .expect("second section")
        ),
        "each anonymous section is its own object"
    );

    // NtQuerySection(SectionBasicInformation) answers the length the caller
    // created it with, which is what a shared-buffer caller sizes its view by.
    write_regs(
        &mut engine,
        handle,
        SECTION_BASIC_INFORMATION,
        SECTION_INFO_VA,
        u64::from(SECTION_BASIC_SIZE),
        STACK_TOP,
    );
    set_arg(&mut engine, 4, RETURN_LENGTH_VA);
    let queried = crate::ntdll::dispatch_ntdll(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        "NtQuerySection",
    )
    .expect("dispatch NtQuerySection")
    .expect("handled");
    assert_eq!(queried.return_value, 0, "STATUS_SUCCESS");
    let info = {
        let mut buffer = [0_u8; SECTION_BASIC_SIZE as usize];
        engine
            .mem_read(SECTION_INFO_VA, &mut buffer)
            .expect("read info");
        buffer
    };
    assert_eq!(
        u64::from_le_bytes(info[16..24].try_into().expect("Size")),
        SIZE
    );
    assert_eq!(
        u32::from_le_bytes(info[8..12].try_into().expect("SectionAttributes")),
        0x0800_0000,
        "SEC_COMMIT"
    );
    assert_eq!(
        read_guest_u32(&mut engine, RETURN_LENGTH_VA),
        SECTION_BASIC_SIZE
    );
}

/// A section handle's granted access is what `DuplicateHandle` answers, and
/// that answer is the only way a guest can read it back.
///
/// Chromium relies on exactly this: `PlatformSharedMemoryRegion::Take` decides
/// whether a shared-memory handle is a read-only region or a writable one by
/// duplicating it for `SECTION_MAP_WRITE` and expecting `ERROR_ACCESS_DENIED`
/// for the read-only case. A `DuplicateHandle` that always succeeds makes a
/// read-only region look writable, and the FieldTrial child CHECK-fails.
#[test]
fn duplicate_handle_honours_a_section_handles_access() {
    const PAGE_READONLY: u64 = 0x02;
    const PAGE_READWRITE: u64 = 0x04;
    const SECTION_MAP_READ: u32 = 0x04;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const NAME_VA: u64 = 0x5000;
    const DUPLICATE_OUT: u64 = 0x4800;

    let name = unique("read-only-section");
    let (mut engine, mut state) = engine_and_state();
    write_guest_utf16(&mut engine, NAME_VA, &name);
    write_regs(&mut engine, u64::MAX, 0, PAGE_READONLY, 0, STACK_TOP);
    set_arg(&mut engine, 4, 64);
    set_arg(&mut engine, 5, NAME_VA);
    let created = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW");
    let read_only = created.return_value;
    assert_ne!(read_only, 0, "a read-only section still creates a handle");
    assert_eq!(
        state
            .kernel
            .sync
            .section_handle(read_only)
            .expect("handle entry")
            .access,
        crate::ipc::SECTION_READ_ACCESS,
        "PAGE_READONLY grants no writable view"
    );

    // The writable duplicate Chromium asks for: refused, and nothing written.
    engine.mem_write(DUPLICATE_OUT, &0_u64.to_le_bytes()).ok();
    write_regs(
        &mut engine,
        u64::MAX,
        read_only,
        u64::MAX,
        DUPLICATE_OUT,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, u64::from(crate::ipc::SECTION_MAP_WRITE));
    set_arg(&mut engine, 5, 0);
    set_arg(&mut engine, 6, 0);
    let refused = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("DuplicateHandle");
    assert_eq!(refused.return_value, 0, "SECTION_MAP_WRITE is not granted");
    assert_eq!(state.process.last_error, ERROR_ACCESS_DENIED);
    assert_eq!(read_guest_u64(&mut engine, DUPLICATE_OUT), 0);

    // A readable duplicate is granted, and it grants only what it asked for.
    write_regs(
        &mut engine,
        u64::MAX,
        read_only,
        u64::MAX,
        DUPLICATE_OUT,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, u64::from(SECTION_MAP_READ));
    set_arg(&mut engine, 5, 0);
    set_arg(&mut engine, 6, 0);
    let copied = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("DuplicateHandle read");
    assert_eq!(copied.return_value, 1);
    let copy = read_guest_u64(&mut engine, DUPLICATE_OUT);
    assert_ne!(copy, read_only, "a fresh handle value");
    assert_eq!(
        state
            .kernel
            .sync
            .section_handle(copy)
            .expect("copy entry")
            .access,
        SECTION_MAP_READ
    );

    // A writable section grants the writable duplicate, and the copy keeps the
    // access it asked for.
    write_regs(&mut engine, u64::MAX, 0, PAGE_READWRITE, 0, STACK_TOP);
    set_arg(&mut engine, 4, 64);
    set_arg(&mut engine, 5, 0);
    let writable = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW pagefile");
    write_regs(
        &mut engine,
        u64::MAX,
        writable.return_value,
        u64::MAX,
        DUPLICATE_OUT,
        STACK_TOP,
    );
    set_arg(&mut engine, 4, u64::from(crate::ipc::SECTION_MAP_WRITE));
    set_arg(&mut engine, 5, 0);
    set_arg(&mut engine, 6, 0);
    let granted = kernel32::handle_duplicate_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("DuplicateHandle write");
    assert_eq!(granted.return_value, 1);
    assert_eq!(state.process.last_error, 0);
    assert_eq!(
        state
            .kernel
            .sync
            .section_handle(read_guest_u64(&mut engine, DUPLICATE_OUT))
            .expect("writable copy entry")
            .access,
        crate::ipc::SECTION_MAP_WRITE
    );
}

/// A section's bytes are the section's pages: what a parent writes into its view
/// is in the section immediately, with no flush at spawn time.
///
/// A child used to copy the section when it mapped it, so a parent's live view
/// only reached the section at a flush point (the spawn) — Chromium's
/// `FieldTrialAllocator` reads that as "Corruption detected in shared-memory
/// segment" and kills the process when it reads zeros instead. Views are now
/// the same physical pages, so the child reads what the parent wrote while the
/// parent's view is still mapped, and the reverse.
#[test]
fn a_section_view_is_the_sections_live_bytes_in_a_child_session() {
    const FILE_MAP_WRITE: u64 = 0x2;
    const NAME_VA: u64 = 0x5000;
    const HEADER: &[u8] = b"WIE-FT-HEADER";

    let name = unique("live-section");
    let (mut engine, mut parent) = engine_and_state();
    write_guest_utf16(&mut engine, NAME_VA, &name);
    write_regs(&mut engine, u64::MAX, 0, 4, 0, STACK_TOP);
    set_arg(&mut engine, 4, 4096);
    set_arg(&mut engine, 5, NAME_VA);
    let created = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("CreateFileMappingW");
    let mapping = created.return_value;
    assert_ne!(mapping, 0, "named section handle");

    write_regs(&mut engine, mapping, FILE_MAP_WRITE, 0, 0, STACK_TOP);
    set_arg(&mut engine, 4, 4096);
    let mapped = kernel32::handle_map_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut parent,
    ))
    .expect("MapViewOfFile");
    let base = mapped.return_value;
    assert_ne!(base, 0, "a view of the section");
    engine.mem_write(base, HEADER).expect("write the header");

    // Live: the guest's store went into the section's own pages.
    assert_eq!(
        parent
            .kernel
            .sync
            .section(mapping)
            .expect("the section")
            .read_range(0, HEADER.len() as u64),
        HEADER,
        "a view aliases the section, it does not copy it"
    );

    // A second session that inherits the handle reads those bytes through its
    // own view, while the parent's view is still mapped.
    parent.kernel.sync.set_inheritable(mapping, true);
    let inherited = parent.kernel.sync.inherited_handles();
    assert_eq!(inherited.len(), 1, "one inheritable section");
    let (mut child_engine, mut child) = engine_and_state();
    crate::port::apply_inherited_spawn(&mut child, &inherited, &crate::ipc::SpawnStdio::default());
    write_regs(&mut child_engine, mapping, 0x4, 0, 0, STACK_TOP);
    set_arg(&mut child_engine, 4, HEADER.len() as u64);
    let child_view = kernel32::handle_map_view_of_file(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("MapViewOfFile in the child");
    assert_ne!(child_view.return_value, 0, "the child's view");
    let mut seen = vec![0_u8; HEADER.len()];
    child_engine
        .mem_read(child_view.return_value, &mut seen)
        .expect("read the child's view");
    assert_eq!(seen, HEADER, "the child reads the parent's live bytes");

    // Child → parent, still without either side unmapping.
    child_engine
        .mem_write(child_view.return_value, b"WIE-CHILD")
        .expect("child writes its view");
    let mut back = vec![0_u8; 9];
    engine
        .mem_read(base, &mut back)
        .expect("parent reads its view");
    assert_eq!(
        back,
        b"WIE-CHILD".to_vec(),
        "the parent reads the child's store"
    );

    // Unmapping the child's view neither takes the parent's with it nor loses
    // the bytes: the section owns them.
    write_regs(
        &mut child_engine,
        child_view.return_value,
        0,
        0,
        0,
        STACK_TOP,
    );
    kernel32::handle_unmap_view_of_file(&mut HandlerContext::new(
        &mut child_engine,
        test_environment(),
        &mut child,
    ))
    .expect("UnmapViewOfFile in the child");
    engine
        .mem_read(base, &mut back)
        .expect("the parent's view survives");
    assert_eq!(back, b"WIE-CHILD".to_vec());
    assert_eq!(
        parent
            .kernel
            .sync
            .section(mapping)
            .expect("the section")
            .read_range(0, 9),
        b"WIE-CHILD".to_vec(),
        "the section keeps what the child wrote"
    );
}

/// `NtQuerySection` on a handle that is not a section is `STATUS_INVALID_HANDLE`,
/// and on a class WIE does not model it is `STATUS_INVALID_INFO_CLASS` — it
/// never invents a size.
#[test]
fn nt_query_section_rejects_what_it_cannot_answer() {
    let (mut engine, mut state) = engine_and_state();
    write_regs(&mut engine, 0xDEAD, 0, 0x6000, 24, STACK_TOP);
    set_arg(&mut engine, 4, 0);
    let invalid = crate::ntdll::dispatch_ntdll(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        "NtQuerySection",
    )
    .expect("dispatch NtQuerySection")
    .expect("handled");
    assert_eq!(invalid.return_value, 0xC000_0008, "STATUS_INVALID_HANDLE");

    // A real section, but asked for its image information: not an image.
    write_regs(&mut engine, u64::MAX, 0, 4, 0, STACK_TOP);
    set_arg(&mut engine, 4, 0x1000);
    set_arg(&mut engine, 5, 0);
    let created = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW");
    write_regs(&mut engine, created.return_value, 1, 0x6000, 24, STACK_TOP);
    set_arg(&mut engine, 4, 0);
    let wrong_class = crate::ntdll::dispatch_ntdll(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        "NtQuerySection",
    )
    .expect("dispatch NtQuerySection")
    .expect("handled");
    assert_eq!(
        wrong_class.return_value, 0xC000_0003,
        "STATUS_INVALID_INFO_CLASS"
    );
}
