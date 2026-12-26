//! The console stdin buffer's host-side refill.
//!
//! The buffer itself is [`FileIoState::stdin_bytes`](crate::state::FileIoState)
//! — a file-I/O field — but every *reader* of it is a console call: this is the
//! console's input contract, and ADR-0005 stage 1 put the module that owns
//! `DllId::Console` in charge of it.
//!
//! The host can take forever to answer, so it is waited for without the state
//! lock, and only until a Ctrl+C: its handlers run in this process.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::console::ctrl::{self, Watch};
use crate::console::line_edit::{self, Request};
use crate::console::{ENABLE_ECHO_INPUT, PseudoConsole, host_term};
use crate::{HandlerContext, WinApiHandlerResult};

/// Cap for a single host console line fill (safety against huge pastes).
pub(crate) const MAX_HOST_STDIN_LINE: usize = 64 * 1024;

/// How a wait for host input ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HostInput {
    Bytes(Vec<u8>),
    Eof,
    Failed,
    /// Ctrl+C, or the end of the run, came first.
    Interrupted,
}

/// How long an interrupted read lets the Ctrl+C handlers finish first, and how
/// often it looks.
const HANDLER_WAIT: Duration = Duration::from_millis(500);
const HANDLER_POLL: Duration = Duration::from_millis(2);

/// Leave the handler, and run it again after `pause`.
fn look_again(ctx: &mut HandlerContext<'_>, pause: Duration) -> anyhow::Error {
    let queue = std::sync::Arc::new(crate::pthread::WakeQueue::default());
    let observed = queue.observe();
    let until = Instant::now().checked_add(pause);
    crate::kernel32::os_floor::park_until(ctx.state, &queue, observed, until)
}

/// Bytes read from the host past the end of the line that was asked for.
static READ_AHEAD: Mutex<VecDeque<u8>> = Mutex::new(VecDeque::new());

/// Read one line from host stdin (through `\n` or EOF), capped at `max_line`.
///
/// Models Microsoft Learn default console line input (`ENABLE_LINE_INPUT`):
/// `ReadFile` on a console handle does not complete until a carriage return is
/// entered. On Unix hosts we treat `\n` as the line terminator.
fn read_line(max_line: usize, watch: &Watch) -> HostInput {
    host_term::leave_raw();
    let mut ahead = READ_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    let mut chunk = [0_u8; 4096];
    let mut scanned = 0_usize;
    loop {
        let newline = ahead.iter().skip(scanned).position(|&byte| byte == b'\n');
        scanned = match newline {
            Some(at) => scanned.saturating_add(at).saturating_add(1),
            None => ahead.len(),
        };
        if newline.is_some() || scanned >= max_line {
            return HostInput::Bytes(ahead.drain(..scanned.min(max_line)).collect());
        }
        if !host_term::wait_for_stdin(|| watch.fired()) {
            return HostInput::Interrupted;
        }
        match host_term::try_read_stdin(&mut chunk) {
            Ok(0) if ahead.is_empty() => return HostInput::Eof,
            Ok(0) => return HostInput::Bytes(ahead.drain(..).collect()),
            Ok(count) => ahead.extend(chunk.get(..count).unwrap_or(&[])),
            Err(()) => return HostInput::Failed,
        }
    }
}

/// With `ENABLE_LINE_INPUT` cleared, a console read completes on the first
/// keystroke.
fn read_keys(watch: &Watch) -> HostInput {
    /// Enough for several three-byte arrow-key sequences.
    const BURST: usize = 64;
    let mut read_buffer = [0_u8; BURST];
    if !host_term::wait_for_stdin(|| watch.fired()) {
        return HostInput::Interrupted;
    }
    match host_term::read_stdin(&mut read_buffer) {
        0 => HostInput::Eof,
        count => HostInput::Bytes(read_buffer.get(..count).unwrap_or(&[]).to_vec()),
    }
}

/// [`read_keys`] on a pseudo console.
fn read_pty_keys(console: &PseudoConsole, watch: &Watch) -> HostInput {
    if !console.wait(|| watch.fired()) {
        return HostInput::Interrupted;
    }
    let mut bytes = [0_u8; 64];
    let count = console.read(&mut bytes);
    HostInput::Bytes(bytes.get(..count).unwrap_or(&[]).to_vec())
}

/// Wait for host input, put it into the console's buffer, and end the call with
/// `then`. `raw` takes single keys instead of a line, which `request` is about.
///
/// As [`HandlerContext::unlocked`]: only as the last step of a handler.
pub(crate) fn refill(
    ctx: &mut HandlerContext<'_>,
    raw: bool,
    mut request: Request,
    then: fn(&mut HandlerContext<'_>, HostInput) -> Result<WinApiHandlerResult>,
) -> Result<WinApiHandlerResult> {
    if let Some(until) = ctx.state.console().interrupted {
        ctrl::poll(ctx.engine, ctx.state);
        if ctx.state.process.ctrl.is_running() && Instant::now() < until {
            return Err(look_again(ctx, HANDLER_POLL));
        }
        ctx.state.console().interrupted = None;
        return then(ctx, HostInput::Interrupted);
    }
    let watch = ctx.state.process.ctrl.watch();
    let console = ctx.state.console();
    let pty = console.pty.clone();
    request.echo = console.input_mode() & ENABLE_ECHO_INPUT != 0;
    ctx.unlocked(
        move |_engine| match pty {
            Some(pty) if raw => (read_pty_keys(&pty, &watch), 0),
            Some(pty) => match line_edit::read(&pty, &request, &|| watch.fired()) {
                Some(line) => (HostInput::Bytes(line.text.into_bytes()), line.control_keys),
                None => (HostInput::Interrupted, 0),
            },
            None if raw => (read_keys(&watch), 0),
            None => (read_line(MAX_HOST_STDIN_LINE, &watch), 0),
        },
        move |ctx, (input, control_keys)| {
            ctx.state.console().control_keys = control_keys;
            match &input {
                HostInput::Bytes(bytes) => {
                    ctx.state.file_io.stdin_bytes.clone_from(bytes);
                    ctx.state.file_io.stdin_cursor = 0;
                }
                // Now, so that the guest's next read is not cut short by the
                // same Ctrl+C.
                HostInput::Interrupted => {
                    ctrl::poll(ctx.engine, ctx.state);
                    if ctx.state.process.ctrl.is_running() {
                        // A shell's handler ends the line, and its next prompt
                        // comes after that.
                        let until = Instant::now().checked_add(HANDLER_WAIT);
                        ctx.state.console().interrupted = until;
                        return Err(look_again(ctx, HANDLER_POLL));
                    }
                }
                HostInput::Eof | HostInput::Failed => {}
            }
            then(ctx, input)
        },
    )
}

/// Run `then`, which reads records of the console handle in RCX, once the
/// terminal has input or something else a console record
/// tells about; again and again until then.
///
/// As [`HandlerContext::unlocked`]: only as the last step of a handler.
pub(crate) fn wait_for_records(
    ctx: &mut HandlerContext<'_>,
    then: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
) -> Result<WinApiHandlerResult> {
    if ctx.engine.read_rcx()? != crate::kernel32::FAKE_STDIN_HANDLE {
        return then(ctx);
    }
    let console = ctx.state.console();
    super::pump::ensure_input_ready(console);
    let _added = super::pump::pump(console, 0);
    if !console.is_tty() || !console.pending_input.is_empty() {
        return then(ctx);
    }
    ctx.state.flush_console();
    let pty = ctx.state.console().pty.clone();
    let watch = ctx.state.process.ctrl.watch();
    ctx.unlocked(
        move |_engine| match pty {
            Some(pty) => {
                let size = pty.size();
                pty.wait(|| watch.fired() || pty.size() != size) || !watch.fired()
            }
            None => host_term::wait_for_stdin(|| watch.fired() || host_term::record_pending()),
        },
        move |ctx, ready| {
            if ready {
                return then(ctx);
            }
            ctrl::poll(ctx.engine, ctx.state);
            // The threads the poll started need the runtime, and the guest
            // still has no record: leave the handler and run it again.
            Err(look_again(ctx, Duration::ZERO))
        },
    )
}
