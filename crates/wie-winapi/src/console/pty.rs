//! Pseudo consoles (`CreatePseudoConsole`): a console whose terminal is another
//! guest program, reached through two pipes. A terminal such as the one in
//! VSCodium writes keys into one and reads text with VT sequences from the
//! other.
//!
//! On Windows a `conhost.exe` sits between the pipes and the programs of the
//! console. Here [`PseudoConsole`] is that process: one object the sessions of
//! all its programs share, with a host thread that reads the input pipe.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;

use super::{Coord, DEFAULT_INPUT_MODE, ENABLE_PROCESSED_INPUT, InputRecord, input};
use crate::ipc::{PipeDirection, PipeRead};
use crate::kernel32::os_floor::NamedPipeEnd;
use crate::pthread::WakeQueue;
use crate::wake::ThreadInbox;
use crate::win64_args::arg;
use crate::{HandlerContext, KernelObject, WinApiHandlerResult, WinApiState};

/// Output the terminal has not read yet, from which on a writer waits for it.
const OUTPUT_BACKLOG: usize = 1024 * 1024;
/// The longest such wait: the writer holds its process's state lock.
const OUTPUT_WAIT_MS: u32 = 50;
/// How often a wait for input looks for the end of the run, which nobody
/// announces.
const STOP_POLL: Duration = Duration::from_millis(100);

/// `S_OK`, `E_INVALIDARG` and `E_HANDLE`.
pub(super) const S_OK: u64 = 0;
const E_INVALIDARG: u64 = 0x8007_0057;
pub(super) const E_HANDLE: u64 = 0x8007_0006;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One of the two pipe ends of a pseudo console, open until this is dropped.
#[derive(Debug)]
enum Pipe {
    Anonymous(crate::ipc::PipeEnd),
    Named(NamedPipeEnd),
}

impl Pipe {
    /// A handle of our own to what `handle` names: the caller closes its one.
    fn open(state: &WinApiState, handle: u64, direction: PipeDirection) -> Option<Self> {
        match state.kernel.sync.object(handle)? {
            KernelObject::PipeEnd(end) if end.direction == direction => {
                end.pipe.acquire(direction);
                Some(Self::Anonymous(end.clone()))
            }
            KernelObject::NamedPipe(end) => {
                end.acquire();
                Some(Self::Named(*end))
            }
            _ => None,
        }
    }

    /// Moves when the other side did something.
    fn wake_queue(&self) -> Arc<WakeQueue> {
        match self {
            Self::Anonymous(end) => Arc::clone(end.pipe.wake_queue()),
            Self::Named(end) => end.wake_queue(),
        }
    }

    fn read(&self, bytes: &mut [u8]) -> PipeRead {
        match self {
            Self::Anonymous(end) => end.pipe.read(bytes),
            Self::Named(end) => end.host_read(bytes),
        }
    }

    fn write(&self, bytes: &[u8]) {
        match self {
            Self::Anonymous(end) => end.pipe.push(bytes),
            Self::Named(end) => end.host_write(bytes),
        }
    }

    /// Bytes written that the other side has not read.
    fn backlog(&self) -> usize {
        match self {
            Self::Anonymous(end) => end.pipe.available(),
            Self::Named(end) => end.host_backlog(),
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        match self {
            Self::Anonymous(end) => end.pipe.close(end.direction),
            Self::Named(end) => end.release(),
        }
    }
}

/// A console with a guest program for a terminal.
#[derive(Debug)]
pub struct PseudoConsole {
    output: Pipe,
    /// Locked across a write, which keeps the output of two programs apart.
    screen: Mutex<Screen>,
    /// Bytes from the terminal that no program has read.
    input: Mutex<VecDeque<u8>>,
    /// Told about every change a wait for input looks at.
    changed: Condvar,
    /// Wakes the thread that reads the input pipe.
    input_pipe: Arc<WakeQueue>,
    /// The input mode, which the programs of a console share.
    input_mode: AtomicU32,
    /// Ctrl+C presses so far, and the close: see [`super::ctrl`].
    events: AtomicU64,
    closed: AtomicBool,
    /// The console ends with its last program, not only when it is closed.
    released: AtomicBool,
    /// Process ids of the programs on this console, the oldest first.
    clients: Mutex<Vec<u32>>,
    /// Lines typed so far, for the line editor.
    history: Mutex<Vec<String>>,
}

impl PartialEq for PseudoConsole {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for PseudoConsole {}

/// The open pseudo consoles, by the `HPCON` the guest has. Process-wide, as a
/// child is started on its parent's.
static OPEN: Mutex<Vec<(u64, Arc<PseudoConsole>)>> = Mutex::new(Vec::new());

/// The next `HPCON`.
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(0x5043_0010);

/// The pseudo console `hpcon` names.
pub(crate) fn find(hpcon: u64) -> Option<Arc<PseudoConsole>> {
    lock(&OPEN)
        .iter()
        .find(|(handle, _)| *handle == hpcon)
        .map(|(_, console)| Arc::clone(console))
}

/// The pseudo console the process `pid` is on.
fn find_by_client(pid: u32) -> Option<Arc<PseudoConsole>> {
    lock(&OPEN)
        .iter()
        .find(|(_, console)| lock(&console.clients).contains(&pid))
        .map(|(_, console)| Arc::clone(console))
}

impl PseudoConsole {
    fn new(size: (u16, u16), input_pipe: Arc<WakeQueue>, output: Pipe) -> Self {
        Self {
            output,
            screen: Mutex::new(Screen::new(size)),
            input: Mutex::default(),
            changed: Condvar::new(),
            input_pipe,
            input_mode: AtomicU32::new(DEFAULT_INPUT_MODE),
            events: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            released: AtomicBool::new(false),
            clients: Mutex::default(),
            history: Mutex::default(),
        }
    }

    /// Take over the terminal's input until its pipe breaks or the console
    /// closes. Runs on a host thread of its own.
    fn read_input_pipe(&self, pipe: &Pipe) {
        let inbox = ThreadInbox::new();
        self.input_pipe.enter_wait(&inbox);
        let mut chunk = [0_u8; 4096];
        while !self.is_closed() {
            match pipe.read(&mut chunk) {
                PipeRead::Data(count) => self.type_bytes(chunk.get(..count).unwrap_or(&[])),
                PipeRead::Empty => {
                    let _told = inbox.wait_until(None);
                }
                PipeRead::Closed => break,
            }
        }
        self.input_pipe.exit_wait(&inbox);
        // Without its terminal the console is over, as on Windows.
        self.close();
    }

    /// Input from the terminal.
    fn type_bytes(&self, bytes: &[u8]) {
        const CTRL_C: u8 = 3;
        let processed = self.input_mode() & ENABLE_PROCESSED_INPUT != 0;
        let mut input = lock(&self.input);
        if processed && bytes.contains(&CTRL_C) {
            // What was typed before it is gone, as the line it belonged to.
            input.clear();
            let after = bytes.iter().rposition(|&byte| byte == CTRL_C);
            let rest = after.and_then(|at| bytes.get(at.saturating_add(1)..));
            input.extend(rest.unwrap_or(&[]));
            self.events.fetch_add(1, Ordering::AcqRel);
        } else {
            input.extend(bytes);
        }
        drop(input);
        self.announce();
    }

    #[cfg(test)]
    pub(super) fn type_for_test(&self, keys: &str) {
        self.type_bytes(keys.as_bytes());
    }

    /// Have every wait look again.
    fn announce(&self) {
        // Under the lock, or a wait between its look and its sleep misses it.
        let input = lock(&self.input);
        self.changed.notify_all();
        drop(input);
        crate::wake::wake_every_session();
    }

    /// The terminal went away: the programs are told, and end.
    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.events.fetch_add(1, Ordering::AcqRel);
        lock(&OPEN).retain(|(_, console)| !std::ptr::eq(Arc::as_ptr(console), self));
        self.input_pipe.wake();
        self.announce();
    }

    /// Let the console end with its last program.
    pub(super) fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.close_if_done();
    }

    fn close_if_done(&self) {
        if self.released.load(Ordering::Acquire) && lock(&self.clients).is_empty() {
            self.close();
        }
    }

    /// The terminal cleared itself, all but the line the cursor is on.
    pub(super) fn clear(&self) {
        lock(&self.screen).y = 0;
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn events(&self) -> u64 {
        self.events.load(Ordering::Acquire)
    }

    pub(crate) fn input_mode(&self) -> u32 {
        self.input_mode.load(Ordering::Acquire)
    }

    pub(crate) fn set_input_mode(&self, mode: u32) {
        self.input_mode.store(mode, Ordering::Release);
    }

    /// Columns and rows.
    pub(crate) fn size(&self) -> (u16, u16) {
        let screen = lock(&self.screen);
        (screen.columns, screen.rows)
    }

    fn resize(&self, size: (u16, u16)) {
        lock(&self.screen).resize(size);
        self.announce();
    }

    /// Where the next character goes.
    pub(crate) fn cursor(&self) -> Coord {
        let screen = lock(&self.screen);
        let coordinate = |value: u16| i16::try_from(value).unwrap_or(i16::MAX);
        Coord::new(
            coordinate(screen.x.min(screen.columns.saturating_sub(1))),
            coordinate(screen.y),
        )
    }

    /// Send text and VT sequences to the terminal.
    pub(crate) fn write(&self, bytes: &[u8]) {
        for _ in 0..OUTPUT_WAIT_MS {
            if self.output.backlog() < OUTPUT_BACKLOG || self.is_closed() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut screen = lock(&self.screen);
        let bytes = screen.show(bytes);
        self.output.write(&bytes);
    }

    /// Move what has been typed into `buffer`; the count.
    pub(crate) fn read(&self, buffer: &mut [u8]) -> usize {
        let mut input = lock(&self.input);
        let count = buffer.len().min(input.len());
        for (slot, byte) in buffer.iter_mut().zip(input.drain(..count)) {
            *slot = byte;
        }
        count
    }

    /// Whether something has been typed, within `timeout_ms` (negative: ever).
    pub(crate) fn poll(&self, timeout_ms: i32) -> bool {
        let mut input = lock(&self.input);
        if let Ok(timeout) = u64::try_from(timeout_ms) {
            if input.is_empty() && timeout > 0 {
                let wait = self
                    .changed
                    .wait_timeout(input, Duration::from_millis(timeout));
                input = wait.unwrap_or_else(PoisonError::into_inner).0;
            }
            return !input.is_empty();
        }
        drop(input);
        self.wait(|| self.is_closed())
    }

    /// Wait for input. `false` when `stop` came first.
    pub(crate) fn wait(&self, stop: impl Fn() -> bool) -> bool {
        self.wait_for(&stop, |input| (!input.is_empty()).then_some(()))
            .is_some()
    }

    /// Wait for a whole key, or another event the terminal reports.
    pub(crate) fn next_records(&self, stop: &dyn Fn() -> bool) -> Option<Vec<InputRecord>> {
        self.wait_for(stop, |input| {
            let (records, used) = input::decode_first(input.make_contiguous())?;
            input.drain(..used);
            Some(records)
        })
    }

    /// Wait until `take` finds what it wants in the input, or `stop`.
    fn wait_for<T>(
        &self,
        stop: impl Fn() -> bool,
        mut take: impl FnMut(&mut VecDeque<u8>) -> Option<T>,
    ) -> Option<T> {
        let mut input = lock(&self.input);
        loop {
            if stop() {
                return None;
            }
            if let Some(found) = take(&mut input) {
                return Some(found);
            }
            let wait = self.changed.wait_timeout(input, STOP_POLL);
            input = wait.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// The `back`th line typed before now, 1 being the last.
    pub(crate) fn history(&self, back: usize) -> Option<String> {
        let history = lock(&self.history);
        let at = history.len().checked_sub(back)?;
        history.get(at).cloned()
    }

    pub(crate) fn remember(&self, line: &str) {
        /// What Windows keeps by default.
        const KEPT: usize = 50;
        let mut history = lock(&self.history);
        if line.trim().is_empty() || history.last().is_some_and(|last| last == line) {
            return;
        }
        if history.len() >= KEPT {
            history.remove(0);
        }
        history.push(line.to_owned());
    }
}

/// A program on a pseudo console, until it is dropped.
#[derive(Debug)]
pub(crate) struct Client {
    console: Arc<PseudoConsole>,
    pid: u32,
    /// The program shows the alternate screen.
    alternate: AtomicBool,
}

impl Client {
    pub(crate) fn attach(console: Arc<PseudoConsole>, pid: u32) -> Arc<Self> {
        lock(&console.clients).push(pid);
        Arc::new(Self {
            console,
            pid,
            alternate: AtomicBool::new(false),
        })
    }

    pub(crate) fn note_alternate_screen(&self, shown: bool) {
        self.alternate.store(shown, Ordering::Release);
    }
}

impl std::ops::Deref for Client {
    type Target = PseudoConsole;

    fn deref(&self) -> &PseudoConsole {
        &self.console
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.alternate.load(Ordering::Acquire) {
            self.console.write(b"\x1b[?1049l\x1b[?25h\x1b[0m");
        }
        let mut clients = lock(&self.console.clients);
        if let Some(at) = clients.iter().position(|&pid| pid == self.pid) {
            clients.remove(at);
        }
        drop(clients);
        self.console.close_if_done();
    }
}

/// What the terminal shows, as far as `GetConsoleScreenBufferInfo` needs it:
/// the size, and the cursor, which follows from everything written.
#[derive(Debug)]
struct Screen {
    columns: u16,
    rows: u16,
    /// Equal to `columns` after a character in the last one: the terminal wraps
    /// only when the next one comes.
    x: u16,
    y: u16,
    saved: (u16, u16),
    sequence: Sequence,
    /// The parameters of the CSI sequence so far.
    parameters: String,
    after_return: bool,
}

/// How far into a VT sequence the output is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sequence {
    None,
    Escape,
    /// One more character belongs to it (`ESC ( B`).
    EscapeArgument,
    Csi,
    /// An OSC or DCS string, up to BEL or `ESC \`.
    Text,
}

impl Screen {
    fn new((columns, rows): (u16, u16)) -> Self {
        Self {
            columns: columns.max(1),
            rows: rows.max(1),
            x: 0,
            y: 0,
            saved: (0, 0),
            sequence: Sequence::None,
            parameters: String::new(),
            after_return: false,
        }
    }

    /// As a terminal on a Windows console does: rows go at the bottom, and
    /// lines do not flow.
    fn resize(&mut self, (columns, rows): (u16, u16)) {
        self.columns = columns.max(1);
        self.rows = rows.max(1);
        self.x = self.x.min(self.columns);
        self.y = self.y.min(self.rows.saturating_sub(1));
    }

    /// Follow `bytes`, and answer them as the terminal needs them: on a console
    /// a line feed also goes to the first column.
    fn show(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut shown = Vec::with_capacity(bytes.len().saturating_add(16));
        for &byte in bytes {
            if byte == b'\n' && !self.after_return {
                shown.push(b'\r');
            }
            self.after_return = byte == b'\r';
            shown.push(byte);
        }
        // shortcut: a character cut in two by a write counts as two, until
        // someone writes such text and asks for the cursor.
        for character in String::from_utf8_lossy(&shown).chars() {
            self.follow(character);
        }
        shown
    }

    fn follow(&mut self, character: char) {
        match (self.sequence, character) {
            // A sequence may start in the middle of another, and ends it.
            (_, '\x1b') => self.sequence = Sequence::Escape,
            (Sequence::Text, '\x07') => self.sequence = Sequence::None,
            (Sequence::Text, _) => {}
            (Sequence::EscapeArgument, _) => self.sequence = Sequence::None,
            (Sequence::Escape, _) => self.escape(character),
            (Sequence::Csi, '\x20'..='\x3f') => self.parameters.push(character),
            (Sequence::Csi, '\x40'..='\x7e') => {
                self.sequence = Sequence::None;
                self.csi(character);
            }
            (_, '\r') => self.x = 0,
            (_, '\n') => self.line_down(),
            (_, '\x08') => {
                self.x = self.x.min(self.columns.saturating_sub(1)).saturating_sub(1);
            }
            (_, '\t') => {
                let stop = (self.x | 7).saturating_add(1);
                self.x = stop.min(self.columns.saturating_sub(1));
            }
            (_, '\0'..='\x1f' | '\x7f') => {}
            (_, _) => self.advance(cell_width(character)),
        }
    }

    fn advance(&mut self, width: u16) {
        if self.x.saturating_add(width) > self.columns {
            self.x = 0;
            self.line_down();
        }
        self.x = self.x.saturating_add(width).min(self.columns);
    }

    fn line_down(&mut self) {
        self.y = self.y.saturating_add(1).min(self.rows.saturating_sub(1));
    }

    fn escape(&mut self, character: char) {
        self.sequence = Sequence::None;
        match character {
            '[' => {
                self.parameters.clear();
                self.sequence = Sequence::Csi;
            }
            ']' | 'P' | '_' | '^' => self.sequence = Sequence::Text,
            '(' | ')' | '*' | '+' | '#' | ' ' => self.sequence = Sequence::EscapeArgument,
            '7' => self.saved = (self.x, self.y),
            '8' => (self.x, self.y) = self.saved,
            'D' => self.line_down(),
            'E' => {
                self.x = 0;
                self.line_down();
            }
            'M' => self.y = self.y.saturating_sub(1),
            'c' => (self.x, self.y) = (0, 0),
            _ => {}
        }
    }

    fn csi(&mut self, last: char) {
        if let Some(modes) = self.parameters.strip_prefix('?') {
            // The alternate screen comes with a cursor of its own.
            let alternate = modes.split(';').any(|mode| mode == "1049");
            match last {
                'h' if alternate => self.saved = (self.x, self.y),
                'l' if alternate => (self.x, self.y) = self.saved,
                _ => {}
            }
            return;
        }
        let mut parameters = self.parameters.split(';').map(|text| text.parse().ok());
        // Zero and nothing both mean 1.
        let mut next = || parameters.next().flatten().unwrap_or(1_u16).max(1);
        let (right, bottom) = (self.columns.saturating_sub(1), self.rows.saturating_sub(1));
        let column = self.x.min(right);
        match last {
            'A' => self.y = self.y.saturating_sub(next()),
            'B' | 'e' => self.y = self.y.saturating_add(next()).min(bottom),
            'C' | 'a' => self.x = column.saturating_add(next()).min(right),
            'D' => self.x = column.saturating_sub(next()),
            'E' => (self.x, self.y) = (0, self.y.saturating_add(next()).min(bottom)),
            'F' => (self.x, self.y) = (0, self.y.saturating_sub(next())),
            'G' | '`' => self.x = next().saturating_sub(1).min(right),
            'd' => self.y = next().saturating_sub(1).min(bottom),
            'H' | 'f' => {
                self.y = next().saturating_sub(1).min(bottom);
                self.x = next().saturating_sub(1).min(right);
            }
            's' => self.saved = (self.x, self.y),
            'u' => (self.x, self.y) = self.saved,
            _ => {}
        }
    }
}

/// Columns a character takes in a terminal.
///
/// shortcut: the big blocks of wide and combining characters only; use the
/// Unicode tables when the cursor is off after rarer ones.
pub(crate) fn cell_width(character: char) -> u16 {
    match u32::from(character) {
        0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F
        | 0x2E80..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF
        | 0x2_0000..=0x3_FFFD => 2,
        _ => 1,
    }
}

/// A `COORD` as columns and rows, if it is a size.
fn size_from_packed(packed: u64) -> Option<(u16, u16)> {
    let coord = Coord::from_packed(packed);
    let columns = u16::try_from(coord.x).ok().filter(|&count| count > 0)?;
    let rows = u16::try_from(coord.y).ok().filter(|&count| count > 0)?;
    Some((columns, rows))
}

/// `HRESULT CreatePseudoConsole(COORD size, HANDLE hInput, HANDLE hOutput,
/// DWORD dwFlags, HPCON *phPC)`
pub(crate) fn handle_create_pseudo_console(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let size = size_from_packed(ctx.engine.read_rcx()?);
    let input = ctx.engine.read_rdx()?;
    let output = ctx.engine.read_r8()?;
    let result_va = arg(ctx.engine, 4)?;
    let Some(size) = size.filter(|_| result_va != 0) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(input) = Pipe::open(ctx.state, input, PipeDirection::Read) else {
        return ctx.finish(E_HANDLE);
    };
    let Some(output) = Pipe::open(ctx.state, output, PipeDirection::Write) else {
        return ctx.finish(E_HANDLE);
    };
    let console = Arc::new(PseudoConsole::new(size, input.wake_queue(), output));
    let handle = NEXT_HANDLE.fetch_add(0x10, Ordering::Relaxed);
    lock(&OPEN).push((handle, Arc::clone(&console)));
    let reader = std::thread::Builder::new()
        .name("wie-pseudo-console".to_owned())
        .spawn({
            let console = Arc::clone(&console);
            move || console.read_input_pipe(&input)
        });
    if let Err(error) = reader {
        console.close();
        return Err(anyhow::Error::from(error).context("no thread for a pseudo console"));
    }
    ctx.engine.mem_write(result_va, &handle.to_le_bytes())?;
    ctx.finish(S_OK)
}

/// `HRESULT ResizePseudoConsole(HPCON hPC, COORD size)`
pub(crate) fn handle_resize_pseudo_console(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let console = find(ctx.engine.read_rcx()?);
    let Some(size) = size_from_packed(ctx.engine.read_rdx()?) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(console) = console else {
        return ctx.finish(E_HANDLE);
    };
    console.resize(size);
    ctx.finish(S_OK)
}

/// `void ClosePseudoConsole(HPCON hPC)`
pub(crate) fn handle_close_pseudo_console(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    if let Some(console) = find(ctx.engine.read_rcx()?) {
        console.close();
    }
    ctx.finish(0)
}

/// `BOOL AttachConsole(DWORD dwProcessId)`: join the pseudo console of that
/// process. Any other one is the host terminal, which every process has.
pub(crate) fn handle_attach_console(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pid = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "AttachConsole")?;
    if let Some(console) = find_by_client(pid) {
        ctx.state.attach_pseudo_console(console);
    }
    ctx.finish(1)
}

/// `BOOL FreeConsole()`: leave a pseudo console. The host terminal stays, as it
/// is the one WIE runs on.
pub(crate) fn handle_free_console(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.console().pty = None;
    ctx.state.process.ctrl.leave_pseudo_console();
    ctx.finish(1)
}

/// `DWORD GetConsoleProcessList(LPDWORD lpdwProcessList, DWORD dwProcessCount)`
pub(crate) fn handle_get_console_process_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let list_va = ctx.engine.read_rcx()?;
    let capacity = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetConsoleProcessList")?;
    if list_va == 0 || capacity == 0 {
        ctx.state
            .set_last_error(crate::kernel32::ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let own = ctx.state.process.process_id;
    let console = ctx.state.console().pty.clone();
    let clients = console.map_or_else(|| vec![own], |console| lock(&console.clients).clone());
    let count = u32::try_from(clients.len()).unwrap_or(u32::MAX);
    // Too small a list stays as it is; the answer tells the size to come with.
    if count <= capacity {
        let bytes: Vec<u8> = clients.iter().flat_map(|pid| pid.to_le_bytes()).collect();
        ctx.engine.mem_write(list_va, &bytes)?;
    }
    ctx.finish(u64::from(count))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A console of `size`, and the end its terminal reads.
    pub(in crate::console) fn console(
        size: (u16, u16),
    ) -> (PseudoConsole, Arc<crate::ipc::PipeObject>) {
        let pipe = crate::ipc::create_pipe(4096);
        pipe.acquire(PipeDirection::Read);
        pipe.acquire(PipeDirection::Write);
        let end = crate::ipc::PipeEnd {
            pipe: Arc::clone(&pipe),
            direction: PipeDirection::Write,
        };
        let console = PseudoConsole::new(size, Arc::default(), Pipe::Anonymous(end));
        (console, pipe)
    }

    /// Everything the terminal has been sent since the last call.
    pub(in crate::console) fn sent(pipe: &crate::ipc::PipeObject) -> String {
        let mut bytes = [0_u8; 4096];
        match pipe.read(&mut bytes) {
            PipeRead::Data(count) => String::from_utf8_lossy(&bytes[..count]).into_owned(),
            _ => String::new(),
        }
    }

    fn cursor(console: &PseudoConsole) -> (i16, i16) {
        let at = console.cursor();
        (at.x, at.y)
    }

    #[test]
    fn a_line_feed_also_returns_and_the_cursor_is_followed() {
        let (console, terminal) = console((10, 3));
        console.write(b"ab\ncd\r\n");
        assert_eq!(sent(&terminal), "ab\r\ncd\r\n");
        assert_eq!(cursor(&console), (0, 2));
        // The last row scrolls; a full row wraps with the next character only.
        console.write(b"0123456789");
        assert_eq!(cursor(&console), (9, 2));
        console.write(b"x");
        assert_eq!(cursor(&console), (1, 2));
        console.write("\x1b[2;5H\x1b[1C\x1b]0;title\x07\u{4e2d}".as_bytes());
        assert_eq!(cursor(&console), (7, 1));
        console.write(b"\x1b[?1049h\x1b[Hfull\x1b[?1049l");
        assert_eq!(cursor(&console), (7, 1));
        console.resize((5, 1));
        assert_eq!(cursor(&console), (4, 0));
    }

    #[test]
    fn ctrl_c_drops_the_typed_line_unless_the_program_reads_it_raw() {
        let (console, _terminal) = console((80, 25));
        let mut buffer = [0_u8; 8];
        console.type_bytes(b"abc");
        console.type_bytes(b"d\x03e");
        assert_eq!(console.events(), 1);
        assert_eq!(console.read(&mut buffer), 1);
        assert_eq!(buffer[0], b'e');
        console.set_input_mode(console.input_mode() & !ENABLE_PROCESSED_INPUT);
        console.type_bytes(b"\x03");
        assert_eq!(console.events(), 1);
        assert_eq!(console.read(&mut buffer), 1);
        assert!(!console.poll(0));
    }

    #[test]
    fn a_released_console_ends_with_its_last_program() {
        let (console, _terminal) = console((80, 25));
        let console = Arc::new(console);
        let first = Client::attach(Arc::clone(&console), 1);
        let second = Client::attach(Arc::clone(&console), 2);
        console.release();
        drop(first);
        assert!(!console.is_closed());
        drop(second);
        assert!(console.is_closed());
        assert!(!console.wait(|| console.is_closed()));
    }
}
