//! Ctrl+C in the host terminal, as Windows delivers it: every process of the
//! console runs its `SetConsoleCtrlHandler` handlers on a thread of its own,
//! newest first, until one returns TRUE, and ends when none does.
//!
//! All guest processes live in this host process, so the `SIGINT` handler only
//! counts events ([`deliver`]), and each session compares that count with the
//! one it saw last ([`poll`]). Without a process that asked for Ctrl+C the
//! signal keeps its usual meaning: the run ends. It also does when no handler of
//! the first process takes the event.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anyhow::Result;
use wie_cpu::CpuEngine;

use super::PseudoConsole;
use crate::kernel32::process_thread::{GuestEntryArgs, create_guest_callback_thread};
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// `CTRL_C_EVENT`.
const CTRL_C_EVENT: u64 = 0;
/// `CTRL_CLOSE_EVENT`: the terminal is gone, and the process ends whatever its
/// handlers answer.
const CTRL_CLOSE_EVENT: u64 = 2;
/// `STATUS_CONTROL_C_EXIT`, the exit code the default handler ends with.
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

/// Ctrl+C presses so far.
static EVENTS: AtomicU64 = AtomicU64::new(0);
/// The presses some process has picked up.
static TAKEN: AtomicU64 = AtomicU64::new(0);
/// Processes that have a handler or ignore Ctrl+C.
static LISTENERS: AtomicUsize = AtomicUsize::new(0);

/// Hand a Ctrl+C to the guests. `false` when none asked for it, or none has even
/// picked up the last one: a stuck guest must not make the run unstoppable. For
/// the signal handler: atomics, no lock.
pub(crate) fn deliver() -> bool {
    let stuck = EVENTS.load(Ordering::Acquire) != TAKEN.load(Ordering::Acquire);
    if stuck || LISTENERS.load(Ordering::Acquire) == 0 {
        return false;
    }
    EVENTS.fetch_add(1, Ordering::AcqRel);
    true
}

/// Events so far of a pseudo console, or of the host terminal.
fn events(console: Option<&PseudoConsole>) -> u64 {
    console.map_or_else(|| EVENTS.load(Ordering::Acquire), PseudoConsole::events)
}

/// Counts its process in [`LISTENERS`] while it lives.
#[derive(Debug)]
struct Listening;

impl Listening {
    fn start() -> Arc<Self> {
        LISTENERS.fetch_add(1, Ordering::AcqRel);
        Arc::new(Self)
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        LISTENERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One event on its way through the handlers.
#[derive(Debug, Clone)]
struct Run {
    event: u64,
    /// The thread that runs a handler now.
    tid: u32,
    /// The handlers that come after it, the next one last.
    left: Vec<u64>,
}

/// The Ctrl+C side of a process.
#[derive(Debug, Clone)]
pub struct CtrlState {
    /// The process has a terminal: `console`, or the host's.
    on_terminal: bool,
    /// Its pseudo console, which counts its own events.
    console: Option<Arc<PseudoConsole>>,
    /// `SetConsoleCtrlHandler(NULL, TRUE)`; children inherit it.
    ignored: bool,
    /// Oldest first.
    handlers: Vec<u64>,
    /// [`Self::events`] as of the last [`poll`].
    seen: u64,
    runs: Vec<Run>,
    listening: Option<Arc<Listening>>,
}

impl Default for CtrlState {
    fn default() -> Self {
        Self {
            on_terminal: false,
            console: None,
            ignored: false,
            handlers: Vec::new(),
            seen: EVENTS.load(Ordering::Acquire),
            runs: Vec::new(),
            listening: None,
        }
    }
}

impl CtrlState {
    /// Connect the process to the terminal, as its start decided.
    pub(crate) fn attach(&mut self, on_terminal: bool, ignored: bool) {
        self.on_terminal = on_terminal;
        self.ignored = ignored;
        self.update_listening();
    }

    /// Connect the process to a pseudo console.
    pub(crate) fn join_pseudo_console(&mut self, console: &Arc<PseudoConsole>) {
        self.on_terminal = true;
        self.seen = console.events();
        if console.is_closed() {
            self.seen = self.seen.wrapping_sub(1);
        }
        self.console = Some(Arc::clone(console));
        self.update_listening();
    }

    pub(crate) fn leave_pseudo_console(&mut self) {
        if self.console.take().is_some() {
            self.on_terminal = false;
            self.seen = self.events();
        }
    }

    pub(crate) fn pseudo_console(&self) -> Option<Arc<PseudoConsole>> {
        self.console.clone()
    }

    /// Events of its console so far.
    fn events(&self) -> u64 {
        events(self.console.as_deref())
    }

    pub(crate) fn on_terminal(&self) -> bool {
        self.on_terminal
    }

    pub(crate) fn ignored(&self) -> bool {
        self.ignored
    }

    /// Whether an event is still with a handler.
    pub(crate) fn is_running(&self) -> bool {
        !self.runs.is_empty()
    }

    /// Whether `tid` runs a handler, so that its end matters to [`poll`].
    pub(crate) fn runs_on(&self, tid: u32) -> bool {
        self.runs.iter().any(|run| run.tid == tid)
    }

    /// What a blocking read of the terminal has to look out for.
    pub(crate) fn watch(&self) -> Watch {
        Watch {
            seen: self.on_terminal.then_some(self.seen),
            console: self.console.clone(),
        }
    }

    fn update_listening(&mut self) {
        let on_host = self.on_terminal && self.console.is_none();
        let listens = on_host && (self.ignored || !self.handlers.is_empty());
        if !listens {
            self.listening = None;
        } else if self.listening.is_none() {
            self.listening = Some(Listening::start());
        }
    }
}

/// See [`CtrlState::watch`].
#[derive(Debug, Clone)]
pub(crate) struct Watch {
    seen: Option<u64>,
    console: Option<Arc<PseudoConsole>>,
}

impl Watch {
    /// A Ctrl+C this process has not handled yet, or the end of the run.
    pub(crate) fn fired(&self) -> bool {
        self.seen
            .is_some_and(|seen| seen != events(self.console.as_deref()))
            || super::session_stop_pending()
    }
}

/// `BOOL SetConsoleCtrlHandler(PHANDLER_ROUTINE HandlerRoutine, BOOL Add)`
pub(crate) fn handle_set_console_ctrl_handler(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handler = ctx.engine.read_rcx()?;
    // A BOOL: the register's upper half is undefined.
    let add = ctx.engine.read_rdx()? & u64::from(u32::MAX) != 0;
    let ctrl = &mut ctx.state.process.ctrl;
    if handler == 0 {
        ctrl.ignored = add;
    } else if add {
        ctrl.handlers.push(handler);
    } else if let Some(index) = ctrl.handlers.iter().rposition(|&known| known == handler) {
        ctrl.handlers.remove(index);
    } else {
        ctx.state
            .set_last_error(crate::kernel32::ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    ctrl.update_listening();
    ctx.finish(1)
}

/// Start the handlers for a Ctrl+C that arrived, and go on with those that have
/// answered. Two compares when there is nothing to do.
pub(crate) fn poll(engine: &mut dyn CpuEngine, state: &mut WinApiState) {
    let ctrl = &mut state.process.ctrl;
    let events = ctrl.events();
    if ctrl.seen == events && ctrl.runs.is_empty() {
        return;
    }
    let closed = match &ctrl.console {
        Some(console) => console.is_closed(),
        None => {
            TAKEN.store(events, Ordering::Release);
            false
        }
    };
    let runs = std::mem::take(&mut ctrl.runs);
    // Presses since the last look count as one.
    if std::mem::replace(&mut ctrl.seen, events) != events
        && ctrl.on_terminal
        && (closed || !ctrl.ignored)
    {
        let handlers = ctrl.handlers.clone();
        let event = if closed {
            CTRL_CLOSE_EVENT
        } else {
            CTRL_C_EVENT
        };
        call_next(engine, state, event, handlers);
    }
    for run in runs {
        match take_answer(state, run.tid) {
            None => state.process.ctrl.runs.push(run),
            Some(0) => call_next(engine, state, run.event, run.left),
            Some(_) if run.event == CTRL_CLOSE_EVENT => default_handler(engine, state),
            Some(_) => {}
        }
    }
}

/// What the handler on `tid` returned, once it has; the thread is forgotten.
fn take_answer(state: &mut WinApiState, tid: u32) -> Option<u32> {
    let sync = &mut state.kernel.sync;
    let thread = sync.objects.values().find_map(|object| match object {
        crate::KernelObject::Thread(thread) if thread.tid == tid => Some(Arc::clone(thread)),
        _ => None,
    });
    // Without its object nobody can tell what it returned.
    let Some(thread) = thread else {
        return Some(1);
    };
    if !thread.is_finished() {
        return None;
    }
    crate::kernel32::os_floor::forget_callback_thread(state, tid);
    Some(thread.exit_code.load(Ordering::Acquire))
}

/// Call the last of `handlers`, or end the process when there is none left.
fn call_next(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    event: u64,
    mut handlers: Vec<u64>,
) {
    let Some(handler) = handlers.pop() else {
        return default_handler(engine, state);
    };
    if let Some(tid) = start_thread(engine, state, handler, event) {
        state.process.ctrl.runs.push(Run {
            event,
            tid,
            left: handlers,
        });
    }
}

/// What Windows does with a Ctrl+C nobody took: `ExitProcess`.
fn default_handler(engine: &mut dyn CpuEngine, state: &mut WinApiState) {
    if state.process.parent_process_id == 0 {
        // The shell that started the run looks for the signal, not for a code.
        super::host_term::end_by_ctrl_c();
        return;
    }
    match crate::dll_lifecycle::host_api(state, "ExitProcess") {
        Ok(exit) => {
            let _tid = start_thread(engine, state, exit, u64::from(STATUS_CONTROL_C_EXIT));
        }
        Err(error) => tracing::warn!(%error, "Ctrl+C: no ExitProcess to call"),
    }
}

/// A new guest thread at `start`, or `None` when there can be no more.
fn start_thread(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    start: u64,
    argument: u64,
) -> Option<u32> {
    let args = GuestEntryArgs {
        rcx: argument,
        ..GuestEntryArgs::default()
    };
    match create_guest_callback_thread(engine, state, start, args) {
        Ok((handle, tid)) if handle != 0 => Some(tid),
        _ => {
            tracing::warn!("Ctrl+C: no thread for the console handler");
            None
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::IcedCpu;

    const FIRST: u64 = 0x1_4000_1000;
    const SECOND: u64 = 0x1_4000_2000;

    /// The event count and the listener count belong to the whole test process.
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn set(engine: &mut IcedCpu, state: &mut WinApiState, handler: u64, add: u64) -> u64 {
        let rsp = engine.read_rsp().expect("rsp");
        engine.write_rcx(handler).expect("rcx");
        engine.write_rdx(add).expect("rdx");
        let mut ctx = HandlerContext::new(engine, test_environment(), state);
        let result = handle_set_console_ctrl_handler(&mut ctx).expect("SetConsoleCtrlHandler");
        engine.write_rsp(rsp).expect("rsp");
        result.return_value
    }

    /// The start addresses queued since the last call, and the last one's TID.
    fn started(state: &mut WinApiState) -> (Vec<u64>, u32) {
        let spawns = state.kernel.sync.take_pending_spawns();
        let tid = spawns.last().map_or(0, |spawn| spawn.tid);
        let starts = spawns.iter().map(|spawn| spawn.start_address).collect();
        (starts, tid)
    }

    #[test]
    fn handlers_run_newest_first_until_one_takes_the_event() {
        let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let (mut engine, mut state) = (test_engine(), test_state_with_bump_heap());
        state.process.ctrl.attach(true, false);
        assert!(!deliver(), "nobody listens yet");
        assert_eq!(set(&mut engine, &mut state, FIRST, 1), 1);
        assert_eq!(set(&mut engine, &mut state, SECOND, 1), 1);

        assert!(deliver());
        assert!(!deliver(), "nobody looked at the first one");
        assert!(state.process.ctrl.watch().fired());
        poll(&mut engine, &mut state);
        assert!(!state.process.ctrl.watch().fired());
        let (starts, tid) = started(&mut state);
        assert_eq!(starts, [SECOND]);

        // Nothing more before it has answered; FALSE passes the event on.
        poll(&mut engine, &mut state);
        assert_eq!(started(&mut state).0, [0_u64; 0]);
        state.finish_thread_object(tid, 0);
        poll(&mut engine, &mut state);
        let (starts, tid) = started(&mut state);
        assert_eq!(starts, [FIRST]);
        // One more FALSE would end this test process: the default handler does.
        state.finish_thread_object(tid, 1);
        poll(&mut engine, &mut state);
        assert_eq!(started(&mut state).0, [0_u64; 0]);
    }

    #[test]
    fn ignored_removed_and_detached_processes_start_nothing() {
        let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let (mut engine, mut state) = (test_engine(), test_state_with_bump_heap());
        state.process.ctrl.attach(true, false);
        assert_eq!(set(&mut engine, &mut state, 0, 1), 1);
        assert!(deliver(), "ignoring it is an answer too");
        poll(&mut engine, &mut state);
        assert_eq!(started(&mut state).0, [0_u64; 0]);
        assert_eq!(set(&mut engine, &mut state, 0, 0), 1);
        assert!(!deliver());

        assert_eq!(set(&mut engine, &mut state, FIRST, 1), 1);
        assert_eq!(set(&mut engine, &mut state, FIRST, 0), 1);
        assert_eq!(set(&mut engine, &mut state, FIRST, 0), 0, "not there");
        assert!(!deliver());

        // A GUI process has handlers but no terminal.
        state.process.ctrl.attach(false, false);
        set(&mut engine, &mut state, FIRST, 1);
        assert!(!deliver());
    }
}
