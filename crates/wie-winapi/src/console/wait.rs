//! The console's input handle as something to wait for: signalled while a record
//! waits to be read.

use std::sync::{Arc, Mutex, PoisonError};

use super::{host_term, pump};
use crate::KernelHandle;
use crate::kernel32::FAKE_STDIN_HANDLE;
use crate::sync_obj::EventObject;
use crate::{KernelObject, WinApiState};

/// The event behind the handle, and whether a thread watches the input for it.
#[derive(Debug, Clone)]
pub(crate) struct InputWait {
    event: Arc<EventObject>,
    watched: Arc<Mutex<bool>>,
}

impl WinApiState {
    /// Call before a wait for `handles`: makes the input handle, if it is one of
    /// them, say whether there is input now, and signal when there is.
    pub(crate) fn prepare_console_wait(&mut self, handles: &[u64]) {
        if !handles.contains(&FAKE_STDIN_HANDLE) {
            return;
        }
        let console = self.console();
        pump::ensure_input_ready(console);
        let _added = pump::pump(console, 0);
        let ready = !console.pending_input.is_empty();
        let pty = console.pty.clone();
        let wait = console.input_wait.get_or_insert_with(|| InputWait {
            event: Arc::new(EventObject::new(true, false)),
            watched: Arc::default(),
        });
        let wait = wait.clone();
        let object = KernelObject::Event(Arc::clone(&wait.event));
        let _old = self
            .kernel
            .sync
            .objects
            .insert(KernelHandle::from(FAKE_STDIN_HANDLE), object);
        if ready {
            wait.event.set();
            return;
        }
        let mut watched = wait.watched.lock().unwrap_or_else(PoisonError::into_inner);
        if *watched {
            return;
        }
        wait.event.reset();
        let (event, flag) = (Arc::downgrade(&wait.event), Arc::clone(&wait.watched));
        let watcher = std::thread::Builder::new()
            .name("wie-console-input".into())
            .spawn(move || {
                let gone = || event.strong_count() == 0;
                let _typed = match pty {
                    Some(pty) => pty.wait(gone),
                    // Without a terminal nobody types, now or later.
                    None if !host_term::is_tty() => return,
                    None => host_term::wait_for_stdin(|| gone() || host_term::record_pending()),
                };
                // Under the lock, so that a new wait either sees the watcher or
                // clears a signal it has sent.
                let mut watched = flag.lock().unwrap_or_else(PoisonError::into_inner);
                *watched = false;
                if let Some(event) = event.upgrade() {
                    event.set();
                }
            });
        *watched = watcher.is_ok();
    }
}
