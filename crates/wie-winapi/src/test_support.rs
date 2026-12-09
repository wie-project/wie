//! Shared `#[cfg(test)]` fixtures for the crate's handler unit tests.
//!
//! One definition per fixture shape. Before this module existed, twenty-two
//! `#[cfg(test)]` modules carried their own `test_engine` and eight their own
//! `test_state`; the identical ones were merged here rather than kept in sync
//! by hand.
//!
//! The `WinApiState` fixtures themselves stay in [`crate::state::tests`]
//! (`winapi_state_default` and its heap-seeded variant) — that module is
//! already their shared home and `version.rs` plus the themed files under
//! `state/tests/` build on it. The two functions below are the crate-wide
//! names for those two shapes.
//!
//! Fixtures that genuinely differ stay local to their module: an engine that
//! seeds the guest-heap control block, an engine with read-write (not
//! executable) guest pages, a state with an empty environment, and an
//! environment with a relocated image base.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener};

use wie_cpu::{CpuEngine, IcedCpu};

use crate::WinApiEnvironment;

pub(crate) use crate::state::tests::{
    winapi_state_default as test_state,
    winapi_state_default_with_bump_heap as test_state_with_bump_heap,
};

/// Guest pages: `0x1000..=0x10_0FFF`, read-write-execute.
///
/// `0x10_0000` is far larger than any fixture needs, so the same region also
/// serves the guest buffers the tests write by address.
const GUEST_BASE: u64 = 0x1000;
const GUEST_SIZE: usize = 0x10_0000;

/// The stack window: an executable mapping and the `rsp` handlers return
/// into. `STACK_TOP` is `STACK_VA + STACK_SIZE - 0x100`, leaving room for a
/// dummy return address.
const STACK_VA: u64 = 0x100_0000;
const STACK_SIZE: usize = 0x1_0000;
const STACK_TOP: u64 = 0x100_FF00;

/// The engine for handlers: guest pages plus a stack whose top holds a valid
/// return address.
///
/// Every Win64 handler ends in `return_from_win64_api`, which pops from the
/// stack, so any test that dispatches a handler needs this one.
pub(crate) fn test_engine() -> IcedCpu {
    let mut cpu = test_engine_pages_only();
    cpu.mem_map(STACK_VA, STACK_SIZE, wie_cpu::RwxPerms::ALL)
        .expect("map test stack");
    cpu.mem_write(STACK_TOP, &0_u64.to_le_bytes())
        .expect("write return address");
    cpu.write_rsp(STACK_TOP).ok();
    cpu
}

/// Guest pages only, no stack.
///
/// For tests that reach a handler's argument decoding or a layout helper
/// without dispatching a handler that returns.
pub(crate) fn test_engine_pages_only() -> IcedCpu {
    let mut cpu = IcedCpu::open_x86_64();
    cpu.mem_map(GUEST_BASE, GUEST_SIZE, wie_cpu::RwxPerms::ALL)
        .expect("map test memory");
    cpu
}

/// All-zero environment, for handlers that don't read it.
pub(crate) fn test_environment() -> WinApiEnvironment {
    WinApiEnvironment {
        image_base: 0,
        command_line_a_ptr: 0,
        command_line_w_ptr: 0,
        environment_strings_w_ptr: 0,
        module_file_name_a_ptr: 0,
        module_file_name_w_ptr: 0,
        process_heap_handle: 0,
    }
}

/// The same environment with a non-null `process_heap_handle` — what
/// `GetProcessHeap` answers for a loaded PE, and what the heap and dialog
/// handlers read.
pub(crate) fn test_environment_with_process_heap() -> WinApiEnvironment {
    WinApiEnvironment {
        process_heap_handle: 1,
        ..test_environment()
    }
}

/// A canned HTTP/1.1 server on loopback, for the `wininet`/`winhttp` tests.
///
/// Serves `responses` in order, one per accepted connection, and returns the
/// request head it received for each — so a test can assert on the wire format
/// (the request line, an added `Host:`, an absolute-URI proxy target) as well
/// as on the parsed result. The thread serves exactly `responses.len()`
/// connections and exits: a client that stops early cannot leave it parked.
///
/// The bound port is returned rather than a URL because the caller decides the
/// path it asks for.
#[cfg(test)]
pub(crate) fn local_http_server(
    responses: Vec<Vec<u8>>,
) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind the loopback fixture");
    let port = listener
        .local_addr()
        .expect("fixture local address")
        .port();
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::with_capacity(responses.len());
        for response in responses {
            let Ok((mut stream, _peer)) = listener.accept() else {
                break;
            };
            seen.push(read_request_head(&mut stream));
            // The response and a half-close are best-effort: a client that
            // closed early is the test's business, not the fixture's.
            drop(stream.write_all(&response));
            drop(stream.flush());
            drop(stream.shutdown(Shutdown::Both));
        }
        seen
    });
    (port, handle)
}

/// Read one request head (up to and including `CRLFCRLF`) as text.
#[cfg(test)]
fn read_request_head(stream: &mut impl Read) -> String {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Some(value) = byte.first() {
                    head.push(*value);
                }
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}
