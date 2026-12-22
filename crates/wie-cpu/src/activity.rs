//! What every guest thread is doing right now, for `wie snapshot`.
//!
//! A thread publishes its state in one atomic at each change, always, so a run
//! that was started without any profiling can still be looked at. Naming the
//! API a thread is in and counting calls take a lock, and happen only while a
//! snapshot samples.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use foldhash::HashMap;

use crate::lock::lock_unpoisoned;

/// Why a thread that runs nothing waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Wait {
    CriticalSection,
    Object,
    Objects,
    Port,
    Message,
    Sleep,
    Address,
    ConditionVariable,
}

impl Wait {
    const ALL: [Self; 8] = [
        Self::CriticalSection,
        Self::Object,
        Self::Objects,
        Self::Port,
        Self::Message,
        Self::Sleep,
        Self::Address,
        Self::ConditionVariable,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::CriticalSection => "critical section or SRW lock",
            Self::Object => "one object",
            Self::Objects => "several objects",
            Self::Port => "completion port",
            Self::Message => "window message",
            Self::Sleep => "sleep",
            Self::Address => "address",
            Self::ConditionVariable => "condition variable",
        }
    }
}

/// What a thread is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Activity {
    /// Host code between the other states: faults, exits, dispatch.
    Host,
    Guest,
    Translate,
    /// A WinAPI handler; the number is an index into [`calls`], when a snapshot
    /// was sampling as the call began.
    Handler(Option<u32>),
    /// Waiting for the WinAPI state lock.
    StateLock,
    Wait(Wait),
}

impl Activity {
    fn encode(self) -> u64 {
        let (kind, arg) = match self {
            Self::Host => (0, 0),
            Self::Guest => (1, 0),
            Self::Translate => (2, 0),
            Self::Handler(name) => (3, name.map_or(0, |name| u64::from(name) + 1)),
            Self::StateLock => (4, 0),
            Self::Wait(wait) => (5, wait as u64),
        };
        kind | arg << 8
    }

    fn decode(state: u64) -> Self {
        let arg = state >> 8;
        match state & 0xff {
            1 => Self::Guest,
            2 => Self::Translate,
            3 => Self::Handler(arg.checked_sub(1).and_then(|name| u32::try_from(name).ok())),
            4 => Self::StateLock,
            5 => Self::Wait(
                *Wait::ALL
                    .get(arg as usize)
                    .unwrap_or(&Wait::CriticalSection),
            ),
            _ => Self::Host,
        }
    }
}

/// Totals of one thread since it started.
#[derive(Clone, Copy, Debug, Default)]
pub struct Totals {
    /// Times it entered guest code.
    pub entries: u64,
    /// Units it placed in its code cache, the ones of them another translation
    /// was reused for, and the time all of them took.
    pub units: u64,
    pub reused: u64,
    pub translate_ns: u64,
    /// Bytes of its code cache in use, and of the maps that describe it.
    pub code_bytes: u64,
    pub map_bytes: u64,
}

/// One host thread that runs guest code.
#[derive(Debug)]
pub struct Thread {
    name: String,
    process: AtomicU32,
    state: AtomicU64,
    entries: AtomicU64,
    units: AtomicU64,
    reused: AtomicU64,
    translate_ns: AtomicU64,
    code_bytes: AtomicU64,
    map_bytes: AtomicU64,
}

impl Thread {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The guest process it belongs to; 0 before its first quantum.
    #[must_use]
    pub fn process(&self) -> u32 {
        self.process.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn activity(&self) -> Activity {
        Activity::decode(self.state.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn totals(&self) -> Totals {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Totals {
            entries: get(&self.entries),
            units: get(&self.units),
            reused: get(&self.reused),
            translate_ns: get(&self.translate_ns),
            code_bytes: get(&self.code_bytes),
            map_bytes: get(&self.map_bytes),
        }
    }
}

static THREADS: Mutex<Vec<Weak<Thread>>> = Mutex::new(Vec::new());
static STARTED: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static CURRENT: Arc<Thread> = {
        let thread = Arc::new(Thread {
            name: std::thread::current().name().unwrap_or("?").to_owned(),
            process: AtomicU32::new(0),
            state: AtomicU64::new(0),
            entries: AtomicU64::new(0),
            units: AtomicU64::new(0),
            reused: AtomicU64::new(0),
            translate_ns: AtomicU64::new(0),
            code_bytes: AtomicU64::new(0),
            map_bytes: AtomicU64::new(0),
        });
        let mut threads = lock_unpoisoned(&THREADS);
        threads.retain(|thread| thread.strong_count() > 0);
        threads.push(Arc::downgrade(&thread));
        STARTED.fetch_add(1, Ordering::Release);
        thread
    };
}

/// Threads that published a state so far, ended ones included: when it has not
/// changed, neither has the set [`threads`] returns grown.
#[must_use]
pub fn started() -> usize {
    STARTED.load(Ordering::Acquire)
}

/// Every live thread that published a state.
#[must_use]
pub fn threads() -> Vec<Arc<Thread>> {
    lock_unpoisoned(&THREADS)
        .iter()
        .filter_map(Weak::upgrade)
        .collect()
}

/// Say which guest process the calling thread runs.
pub fn bind(process: u32) {
    // A thread that is being torn down has nothing left to say.
    let _ = CURRENT.try_with(|thread| thread.process.store(process, Ordering::Relaxed));
}

/// Puts the state before [`enter`] back.
#[derive(Debug)]
pub struct Entered(u64);

impl Drop for Entered {
    fn drop(&mut self) {
        let _ = CURRENT.try_with(|thread| thread.state.store(self.0, Ordering::Relaxed));
    }
}

/// Publish what the calling thread does until the result is dropped.
#[must_use]
pub fn enter(activity: Activity) -> Entered {
    let before = CURRENT.try_with(|thread| {
        if activity == Activity::Guest {
            // One writer, so a load and a store are enough.
            let entries = thread.entries.load(Ordering::Relaxed);
            thread.entries.store(entries + 1, Ordering::Relaxed);
        }
        // No read-modify-write either, for the same reason.
        let before = thread.state.load(Ordering::Relaxed);
        thread.state.store(activity.encode(), Ordering::Relaxed);
        before
    });
    Entered(before.unwrap_or(0))
}

/// Count one unit the calling thread placed.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn placed(reused: bool, ns: u64) {
    let _ = CURRENT.try_with(|thread| {
        thread.units.fetch_add(1, Ordering::Relaxed);
        thread
            .reused
            .fetch_add(u64::from(reused), Ordering::Relaxed);
        thread.translate_ns.fetch_add(ns, Ordering::Relaxed);
    });
}

/// Say how much memory the calling thread's code cache takes.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn cache_size(code: usize, maps: usize) {
    let _ = CURRENT.try_with(|thread| {
        thread.code_bytes.store(code as u64, Ordering::Relaxed);
        thread.map_bytes.store(maps as u64, Ordering::Relaxed);
    });
}

#[derive(Default)]
struct Calls {
    ids: HashMap<Box<str>, u32>,
    counts: Vec<(Box<str>, u64)>,
}

static SAMPLING: AtomicBool = AtomicBool::new(false);
static CALLS: Mutex<Option<Calls>> = Mutex::new(None);

/// Name and count API calls until the result is dropped. One at a time.
#[derive(Debug)]
pub struct Sampling(());

impl Sampling {
    #[must_use]
    pub fn begin() -> Self {
        *lock_unpoisoned(&CALLS) = Some(Calls::default());
        SAMPLING.store(true, Ordering::Release);
        Self(())
    }
}

impl Drop for Sampling {
    fn drop(&mut self) {
        SAMPLING.store(false, Ordering::Release);
    }
}

/// [`enter`] for the handler of the API `name`.
#[must_use]
pub fn enter_handler(name: &str) -> Entered {
    let id = SAMPLING
        .load(Ordering::Relaxed)
        .then(|| {
            let mut calls = lock_unpoisoned(&CALLS);
            let Calls { ids, counts } = calls.as_mut()?;
            let id = match ids.get(name) {
                Some(&id) => id,
                None => {
                    let id = u32::try_from(counts.len()).ok()?;
                    ids.insert(name.into(), id);
                    counts.push((name.into(), 0));
                    id
                }
            };
            counts.get_mut(id as usize)?.1 += 1;
            Some(id)
        })
        .flatten();
    enter(Activity::Handler(id))
}

/// Every API called since the last [`Sampling::begin`], and how often.
#[must_use]
pub fn calls() -> Vec<(Box<str>, u64)> {
    lock_unpoisoned(&CALLS)
        .as_ref()
        .map_or_else(Vec::new, |calls| calls.counts.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_activity_survives_its_encoding() {
        let waits = Wait::ALL.map(Activity::Wait);
        let rest = [
            Activity::Host,
            Activity::Guest,
            Activity::Translate,
            Activity::Handler(None),
            Activity::Handler(Some(0)),
            Activity::Handler(Some(u32::MAX)),
            Activity::StateLock,
        ];
        for activity in waits.into_iter().chain(rest) {
            assert_eq!(Activity::decode(activity.encode()), activity);
        }
    }

    #[test]
    fn a_thread_is_listed_with_its_state_until_it_ends() {
        let find = |name: &str| threads().into_iter().find(|thread| thread.name() == name);
        let (entered, wait_entered) = std::sync::mpsc::channel();
        let (go, wait_go) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::Builder::new()
            .name("activity-test".into())
            .spawn(move || {
                bind(7);
                let _lock = enter(Activity::StateLock);
                drop(enter(Activity::Guest));
                entered.send(()).expect("the test listens");
                wait_go.recv().expect("the test answers");
            })
            .expect("spawn");
        wait_entered.recv().expect("the worker runs");
        let thread = find("activity-test").expect("listed");
        assert_eq!(thread.process(), 7);
        assert_eq!(thread.activity(), Activity::StateLock, "restored");
        assert_eq!(thread.totals().entries, 1);
        drop(thread);
        go.send(()).expect("the worker waits");
        worker.join().expect("join");
        assert!(find("activity-test").is_none());
    }
}
