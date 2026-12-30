//! A program's calls against a client on the host.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};

use wie_cpu::{CpuEngine, IcedCpu};

use super::*;
use crate::state::tests::winapi_state_default_with_bump_heap;
use crate::test_support::{test_engine, test_environment};

const OUT: u64 = 0x8000;
const TEXT: u64 = 0x8100;
const OVERLAPPED: u64 = 0x8200;
const BUFFER: u64 = 0x9000;

struct Program {
    engine: IcedCpu,
    state: WinApiState,
    rsp: u64,
}

impl Program {
    fn call(&mut self, handler: crate::soft_dispatch::SoftHandler, args: &[u64]) -> u64 {
        let engine = &mut self.engine;
        engine.write_rsp(self.rsp).expect("rsp");
        for (index, value) in args.iter().enumerate() {
            match index {
                0 => engine.write_rcx(*value).expect("rcx"),
                1 => engine.write_rdx(*value).expect("rdx"),
                2 => engine.write_r8(*value).expect("r8"),
                3 => engine.write_r9(*value).expect("r9"),
                index => {
                    write_u64(engine, self.rsp + 8 + index as u64 * 8, *value).expect("stack");
                }
            }
        }
        let mut ctx = HandlerContext::new(engine, test_environment(), &mut self.state);
        handler(&mut ctx).expect("the call ends").return_value
    }

    fn out(&mut self) -> u64 {
        read_u64(&mut self.engine, OUT).expect("mapped")
    }

    fn write(&mut self, address: u64, bytes: &[u8]) {
        self.engine.mem_write(address, bytes).expect("mapped");
    }

    /// Wait for the packet of [`OVERLAPPED`] on `port`: its bytes and error.
    fn packet(&mut self, port: u64) -> (u32, u32) {
        for _ in 0..500 {
            let get = crate::kernel32::os_floor::handle_get_queued_completion_status;
            let _done = self.call(get, &[port, OUT, OUT + 8, OUT + 16, 0]);
            // WAIT_TIMEOUT
            if self.state.process.last_error != 258 {
                assert_eq!(
                    read_u64(&mut self.engine, OUT + 16).expect("mapped"),
                    OVERLAPPED
                );
                let bytes = read_u32(&mut self.engine, OUT).expect("mapped");
                return (bytes, self.state.process.last_error);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("no packet came");
    }
}

/// `HttpListener`'s calls: a queue on a completion port, one URL group with two
/// URLs, a request with a body, and a response in two parts.
#[test]
fn a_listener_answers_a_client() {
    let mut engine = test_engine();
    let rsp = engine.read_rsp().expect("rsp");
    let state = winapi_state_default_with_bump_heap();
    let mut program = Program { engine, state, rsp };

    let create_port = crate::kernel32::os_floor::handle_create_io_completion_port;
    let port = program.call(create_port, &[u64::MAX, 0, 0, 0]);
    assert_eq!(program.call(create_queue, &[2, 0, 0, 0, OUT]), NO_ERROR);
    let queue = program.out();
    assert_eq!(program.call(create_port, &[queue, port, 7, 0]), port);
    assert_eq!(program.call(create_session, &[2, OUT, 0]), NO_ERROR);
    let session = program.out();
    assert_eq!(program.call(create_group, &[session, OUT, 0]), NO_ERROR);
    let group = program.out();
    program.write(OUT, &[1_u64.to_le_bytes(), queue.to_le_bytes()].concat());
    assert_eq!(
        program.call(set_group_property, &[group, 7, OUT, 16]),
        NO_ERROR
    );

    let free = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let number = free.local_addr().expect("address").port();
    drop(free);
    for (context, path) in [(1, "Version"), (2, "Encode")] {
        let url: Vec<u8> = format!("http://127.0.0.1:{number}/{path}/\0")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        program.write(TEXT, &url);
        let add = [group, TEXT, context, 0];
        assert_eq!(program.call(add_url_to_group, &add), NO_ERROR);
        assert_eq!(program.call(add_url_to_group, &add), ERROR_ALREADY_EXISTS);
    }

    // The buffer is too small at first; the id in it finds the request again.
    let small = [queue, 0, 0, BUFFER, 864, OUT, OVERLAPPED];
    assert_eq!(program.call(receive_request, &small), ERROR_IO_PENDING);
    let mut client = TcpStream::connect(("127.0.0.1", number)).expect("the server listens");
    client
        .write_all(b"POST /encode/a?b HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Token: t\r\nContent-Length: 4\r\n\r\nbody")
        .expect("sent");
    let (needed, error) = program.packet(port);
    assert_eq!(error, ERROR_MORE_DATA);
    let id = read_u64(&mut program.engine, BUFFER + 16).expect("mapped");
    let again = [queue, id, 0, BUFFER, u64::from(needed), OUT, OVERLAPPED];
    assert_eq!(program.call(receive_request, &again), ERROR_IO_PENDING);
    assert_eq!(program.packet(port), (needed, 0));
    assert_eq!(
        read_u64(&mut program.engine, BUFFER + 24).expect("mapped"),
        2
    );
    assert_eq!(
        read_u32(&mut program.engine, BUFFER + 36).expect("mapped"),
        6,
        "POST"
    );
    let path = text_at(&mut program.engine, BUFFER + 68, BUFFER + 88).expect("path");
    let path: Vec<u8> = path.into_iter().step_by(2).collect();
    assert_eq!(path, b"/encode/a");
    let header = read_u64(&mut program.engine, BUFFER + 128).expect("mapped");
    let name = text_at(&mut program.engine, header, header + 8).expect("name");
    let value = text_at(&mut program.engine, header + 2, header + 16).expect("value");
    assert_eq!((&name[..], &value[..]), (&b"X-Token"[..], &b"t"[..]));

    let body = [queue, id, 0, TEXT, 100, OUT, 0];
    assert_eq!(program.call(receive_body, &body), NO_ERROR);
    assert_eq!(program.out() as u32, 4);
    assert_eq!(program.call(receive_body, &body), ERROR_HANDLE_EOF);

    program.write(BUFFER, &[0; 1024]);
    program.write(BUFFER + 8, &200_u16.to_le_bytes());
    program.write(BUFFER + 10, &2_u16.to_le_bytes());
    program.write(BUFFER + 16, &TEXT.to_le_bytes());
    // Content-Length: 4
    program.write(TEXT, b"OK4done");
    program.write(BUFFER + 56 + 11 * 16, &1_u16.to_le_bytes());
    program.write(BUFFER + 56 + 11 * 16 + 8, &(TEXT + 2).to_le_bytes());
    let head = [
        queue,
        id,
        SEND_MORE_DATA,
        BUFFER,
        0,
        OUT,
        0,
        0,
        OVERLAPPED,
        0,
    ];
    assert_eq!(program.call(send_response, &head), ERROR_IO_PENDING);
    assert_eq!(program.packet(port).1, 0);
    let chunk = [0, TEXT + 3, 4, 0].map(u64::to_le_bytes).concat();
    program.write(BUFFER, &chunk);
    let rest = [queue, id, 0, 1, BUFFER, OUT, 0, 0, 0, 0];
    assert_eq!(program.call(send_body, &rest), NO_ERROR);
    assert_eq!(program.call(send_body, &rest), ERROR_CONNECTION_INVALID);

    // An unknown path is answered without the program, on the same connection.
    client
        .write_all(b"GET /other HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("sent");
    let mut answer = String::new();
    client.read_to_string(&mut answer).expect("answered");
    assert!(
        answer.starts_with("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n"),
        "{answer}"
    );
    assert!(
        answer.contains("\r\n\r\ndoneHTTP/1.1 404 Not Found\r\n"),
        "{answer}"
    );

    // Closing the queue ends the call that waits, and nobody listens afterwards.
    assert_eq!(program.call(receive_request, &small), ERROR_IO_PENDING);
    assert_eq!(program.call(close_queue, &[queue]), NO_ERROR);
    assert_eq!(program.packet(port), (0, ERROR_OPERATION_ABORTED));
    assert_eq!(program.call(close_session, &[session]), NO_ERROR);
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(TcpStream::connect(("127.0.0.1", number)).is_err());
}
