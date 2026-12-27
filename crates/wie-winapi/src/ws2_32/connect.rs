//! A TCP connection attempt that runs on its own host thread.
//!
//! The host's `connect(2)` lasts as long as the network lets it, and a handler
//! runs with the session's WinAPI mutex held: connecting inside the handler
//! stopped every other thread of the guest process for that long. The attempt
//! therefore owns a thread, and the handler returns or parks.

use std::io;
use std::net::TcpStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::pthread::WakeQueue;
use crate::sync_obj::EventObject;

/// One `connect` in flight, shared by its host thread and the socket table.
#[derive(Debug)]
pub(super) struct ConnectAttempt {
    /// The guest thread that waits inside a blocking `connect`; `None` for a
    /// non-blocking one, which completes through `FD_CONNECT` and `SO_ERROR`.
    pub(super) waiter: Option<u32>,
    /// Woken when the attempt settles.
    pub(super) wake: Arc<WakeQueue>,
    progress: Mutex<Progress>,
}

#[derive(Debug, Default)]
struct Progress {
    outcome: Option<io::Result<TcpStream>>,
    /// The `FD_CONNECT` event, which the attempt's own thread signals: the
    /// guest may be parked on it with nobody left to call Winsock.
    event: Option<Arc<EventObject>>,
    signaled: bool,
    /// The calls that wait for the attempt among other sockets.
    told: Vec<Arc<WakeQueue>>,
}

/// A settled attempt, taken out of its [`ConnectAttempt`].
#[derive(Debug)]
pub(super) struct Settled {
    /// What the host answered.
    pub(super) outcome: io::Result<TcpStream>,
    /// Whether the attempt's thread already signalled the event. A second
    /// signal would send the guest to an enumeration with nothing in it.
    pub(super) signaled: bool,
}

impl ConnectAttempt {
    /// Run `connect` on a thread of its own.
    pub(super) fn start(
        waiter: Option<u32>,
        event: Option<Arc<EventObject>>,
        connect: impl FnOnce() -> io::Result<TcpStream> + Send + 'static,
    ) -> io::Result<Arc<Self>> {
        let attempt = Arc::new(Self {
            waiter,
            wake: WakeQueue::new(),
            progress: Mutex::new(Progress {
                event,
                ..Progress::default()
            }),
        });
        let worker = Arc::clone(&attempt);
        // Detached: a closed socket only drops its attempt, and the thread ends
        // with the host's own connect timeout.
        drop(
            std::thread::Builder::new()
                .name("wie-connect".to_owned())
                .spawn(move || worker.settle(connect()))?,
        );
        Ok(attempt)
    }

    fn settle(&self, outcome: io::Result<TcpStream>) {
        let told = {
            let mut progress = self.progress();
            progress.outcome = Some(outcome);
            if let Some(event) = &progress.event {
                event.set();
                progress.signaled = true;
            }
            std::mem::take(&mut progress.told)
        };
        self.wake.wake();
        for queue in told {
            queue.wake();
        }
    }

    /// Wake `queue` when the attempt settles, or now if it has.
    pub(super) fn tell(&self, queue: &Arc<WakeQueue>) {
        let mut progress = self.progress();
        if progress.outcome.is_some() {
            queue.wake();
        } else {
            progress.told.push(Arc::clone(queue));
        }
    }

    /// Replace the event the attempt signals. One that settled before this call
    /// is left to whoever takes the outcome.
    pub(super) fn set_event(&self, event: Option<Arc<EventObject>>) {
        self.progress().event = event;
    }

    /// Take the outcome, if the attempt has settled.
    pub(super) fn take_settled(&self) -> Option<Settled> {
        let mut progress = self.progress();
        let outcome = progress.outcome.take()?;
        Some(Settled {
            outcome,
            signaled: progress.signaled,
        })
    }

    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
