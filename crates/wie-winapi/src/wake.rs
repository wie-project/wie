//! How a parked thread wakes.
//!
//! Every guest thread owns one [`ThreadInbox`] and sleeps on nothing else.
//! Whoever changes something a thread may wait for sends to its inbox: directly
//! ([`WakeHub::send_to`]), or through the list of threads that wait for the
//! thing ([`WaiterRegistry`]).
//!
//! **A token is a hint, never data.** It says "look again". A park registers,
//! looks, and only then sleeps ([`ThreadInbox::park`]), so a change between the
//! look and the sleep ends the sleep, and a spare token costs one more look.
//! There is no periodic look: a change that sends no token is a bug, which
//! `WIE_PARK_AUDIT=1` finds.
//!
//! [`WaiterRegistry`] is locked only to enter, leave and wake, never across a
//! park.

use foldhash::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one guest thread sleeps on. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct ThreadInbox {
    inner: Arc<InboxInner>,
}

#[derive(Debug, Default)]
struct InboxInner {
    /// Set by a send, taken by the owner: two sends before it looks are one.
    token: Mutex<bool>,
    sent: Condvar,
    /// The owner sleeps and still has its vCPU.
    keeps_vcpu: AtomicBool,
}

/// What a parked thread is told when it asks whether to go on sleeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attend {
    /// Sleep, but look again at this time.
    Until(Option<Instant>),
    /// Stop waiting: the thread or its process has to do something else.
    Leave,
}

/// How a park ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parked<T> {
    /// What the thread waited for.
    Ready(T),
    /// The deadline passed first.
    TimedOut,
    /// [`Attend::Leave`].
    Left,
}

impl ThreadInbox {
    /// An empty inbox.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Tell the owner to look again.
    pub fn send(&self) {
        let mut token = lock(&self.inner.token);
        if !std::mem::replace(&mut *token, true) {
            self.inner.sent.notify_one();
        }
    }

    /// Say whether the owner sleeps with a vCPU that others may need.
    pub fn set_keeps_vcpu(&self, keeps: bool) {
        if self.inner.keeps_vcpu.swap(keeps, Ordering::SeqCst) != keeps {
            let _before = if keeps {
                VCPU_KEEPERS.fetch_add(1, Ordering::SeqCst)
            } else {
                VCPU_KEEPERS.fetch_sub(1, Ordering::SeqCst)
            };
        }
    }

    /// Take the token, if there is one.
    pub fn take(&self) -> bool {
        std::mem::take(&mut *lock(&self.inner.token))
    }

    /// Sleep until a token arrives or `until` passes; whether one arrived.
    pub fn wait_until(&self, until: Option<Instant>) -> bool {
        let mut token = lock(&self.inner.token);
        while !*token {
            token = match until {
                None => self
                    .inner
                    .sent
                    .wait(token)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    self.inner
                        .sent
                        .wait_timeout(token, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
        *token = false;
        true
    }

    /// Sleep until `ready` has an answer, at most until `deadline`. The caller
    /// has registered this inbox with everything that can change the answer.
    ///
    /// `attend` runs before every sleep.
    pub fn park<T>(
        &self,
        deadline: Option<Instant>,
        mut ready: impl FnMut() -> Option<T>,
        mut attend: impl FnMut() -> Attend,
    ) -> Parked<T> {
        let mut unannounced = false;
        loop {
            if let Some(answer) = ready() {
                if unannounced {
                    tracing::error!("a park ended with no wake-up: someone forgot to send one");
                }
                return Parked::Ready(answer);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Parked::TimedOut;
            }
            let next = match attend() {
                Attend::Leave => return Parked::Left,
                Attend::Until(next) => next,
            };
            let until = earliest(deadline, next);
            unannounced = if audits_parks() {
                let look = Instant::now() + AUDIT_PERIOD;
                let sooner = until.is_none_or(|until| look < until);
                !self.wait_until(earliest(until, Some(look))) && sooner
            } else {
                self.wait_until(until);
                false
            };
        }
    }
}

/// The earlier of two optional times.
#[must_use]
pub fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// How often an audited park looks without having been told to.
const AUDIT_PERIOD: Duration = Duration::from_millis(50);

/// `WIE_PARK_AUDIT=1`: every park looks again each [`AUDIT_PERIOD`] and reports
/// an answer nobody announced.
fn audits_parks() -> bool {
    static AUDIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AUDIT.get_or_init(|| std::env::var("WIE_PARK_AUDIT").is_ok_and(|value| value == "1"))
}

/// The inboxes of one session's threads by guest TID, and whether the session
/// is ending. Works without the WinAPI lock.
#[derive(Debug, Clone, Default)]
pub struct WakeHub {
    inner: Arc<HubInner>,
}

#[derive(Debug, Default)]
struct HubInner {
    inboxes: Mutex<HashMap<u32, ThreadInbox>>,
    ending: AtomicBool,
}

/// Every session of this host process that can have parked threads.
static SESSIONS: Mutex<Vec<Weak<HubInner>>> = Mutex::new(Vec::new());

/// How many parked threads kept their vCPU: with none, nobody is looked for.
static VCPU_KEEPERS: AtomicUsize = AtomicUsize::new(0);

/// Make every parked thread of every session look again: a host signal arrived.
pub fn wake_every_session() {
    for hub in sessions() {
        hub.broadcast();
    }
}

/// Guest threads run short of vCPUs: have the parked threads that kept theirs
/// give it back.
pub fn wake_vcpu_keepers() {
    if VCPU_KEEPERS.load(Ordering::SeqCst) == 0 {
        return;
    }
    for hub in sessions() {
        let keepers: Vec<_> = lock(&hub.inner.inboxes)
            .values()
            .filter(|inbox| inbox.inner.keeps_vcpu.load(Ordering::SeqCst))
            .cloned()
            .collect();
        for inbox in keepers {
            inbox.send();
        }
    }
}

fn sessions() -> Vec<WakeHub> {
    lock(&SESSIONS)
        .iter()
        .filter_map(Weak::upgrade)
        .map(|inner| WakeHub { inner })
        .collect()
}

impl WakeHub {
    /// Let [`wake_every_session`] reach this hub.
    pub fn publish(&self) {
        let mut sessions = lock(&SESSIONS);
        sessions.retain(|hub| hub.strong_count() > 0);
        sessions.push(Arc::downgrade(&self.inner));
    }

    /// The inbox of `tid`, made on first use.
    #[must_use]
    pub fn inbox_for(&self, tid: u32) -> ThreadInbox {
        lock(&self.inner.inboxes).entry(tid).or_default().clone()
    }

    /// Forget the inbox of a thread that ended.
    pub fn remove(&self, tid: u32) {
        lock(&self.inner.inboxes).remove(&tid);
    }

    /// Make `tid` look again.
    pub fn send_to(&self, tid: u32) {
        let inbox = lock(&self.inner.inboxes).get(&tid).cloned();
        if let Some(inbox) = inbox {
            inbox.send();
        }
    }

    /// Make every thread look again.
    pub fn broadcast(&self) {
        let inboxes: Vec<_> = lock(&self.inner.inboxes).values().cloned().collect();
        for inbox in inboxes {
            inbox.send();
        }
    }

    /// The process is over: no thread parks from here on.
    pub fn end(&self) {
        self.inner.ending.store(true, Ordering::SeqCst);
        self.broadcast();
    }

    /// Whether [`Self::end`] was called.
    #[must_use]
    pub fn is_ending(&self) -> bool {
        self.inner.ending.load(Ordering::SeqCst)
    }
}

/// What a waiter does with a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interest {
    /// It takes the signal, so one that only one thread may have wakes only it.
    Take,
    /// It only looks, and hears of every signal: a wait for several objects at
    /// once, and the threadpool.
    Watch,
}

/// The threads that wait for one thing, in order of arrival.
#[derive(Debug, Default)]
pub struct WaiterRegistry {
    waiters: Mutex<Vec<(ThreadInbox, Interest)>>,
}

impl WaiterRegistry {
    /// Register; once per inbox and interest, however often it is called.
    pub fn enter(&self, inbox: &ThreadInbox, interest: Interest) {
        let mut waiters = lock(&self.waiters);
        if !waiters
            .iter()
            .any(|(known, how)| known.is(inbox) && *how == interest)
        {
            waiters.push((inbox.clone(), interest));
        }
    }

    /// Undo [`Self::enter`].
    pub fn exit(&self, inbox: &ThreadInbox, interest: Interest) {
        lock(&self.waiters).retain(|(known, how)| !(known.is(inbox) && *how == interest));
    }

    /// Wake every waiter. Each stays registered until it leaves.
    pub fn wake_all(&self) {
        self.wake_some(usize::MAX);
    }

    /// Wake everyone who watches and the first `takers` who take: a signal that
    /// so many threads can have.
    ///
    /// A taker that leaves without the signal has to pass it on.
    pub fn wake_some(&self, takers: usize) {
        let mut left = takers;
        let chosen: Vec<ThreadInbox> = lock(&self.waiters)
            .iter()
            .filter(|(_, interest)| {
                *interest == Interest::Watch || {
                    let chosen = left > 0;
                    left = left.saturating_sub(1);
                    chosen
                }
            })
            .map(|(inbox, _)| inbox.clone())
            .collect();
        for inbox in chosen {
            inbox.send();
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn a_token_ends_a_wait_and_is_used_up() {
        let inbox = ThreadInbox::new();
        let sender = inbox.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || inbox.wait_until(None).then_some(inbox));
        std::thread::sleep(Duration::from_millis(20));
        sender.send();
        let inbox = waiter.join().expect("waiter").expect("a token");
        assert!(started.elapsed() < LONG);
        assert!(!inbox.take(), "the wait took it");
    }

    #[test]
    fn tokens_sent_before_a_look_are_one() {
        let inbox = ThreadInbox::new();
        inbox.send();
        inbox.send();
        assert!(inbox.wait_until(None));
        assert!(!inbox.wait_until(Some(Instant::now() + Duration::from_millis(5))));
    }

    /// The look comes after the registration and before the sleep, so a change
    /// in between is never slept through.
    #[test]
    fn a_park_never_misses_a_change() {
        for _ in 0..2_000 {
            let inbox = ThreadInbox::new();
            let changed = Arc::new(AtomicBool::new(false));
            let peer = {
                let (inbox, changed) = (inbox.clone(), Arc::clone(&changed));
                std::thread::spawn(move || {
                    changed.store(true, Ordering::Release);
                    inbox.send();
                })
            };
            let parked = inbox.park(
                Some(Instant::now() + LONG),
                || changed.load(Ordering::Acquire).then_some(()),
                || Attend::Until(None),
            );
            assert_eq!(parked, Parked::Ready(()));
            peer.join().expect("peer");
        }
    }

    #[test]
    fn a_park_ends_at_its_deadline_or_when_told_to_leave() {
        let inbox = ThreadInbox::new();
        let soon = Some(Instant::now() + Duration::from_millis(10));
        assert_eq!(
            inbox.park(soon, || None::<()>, || Attend::Until(None)),
            Parked::TimedOut
        );
        let mut looks = 0;
        let left = inbox.park(
            None,
            || None::<()>,
            || {
                looks += 1;
                if looks == 3 {
                    Attend::Leave
                } else {
                    Attend::Until(Some(Instant::now() + Duration::from_millis(1)))
                }
            },
        );
        assert_eq!(left, Parked::Left);
    }

    #[test]
    fn a_hub_reaches_one_thread_or_all() {
        let hub = WakeHub::default();
        let (one, other) = (hub.inbox_for(1), hub.inbox_for(2));
        hub.send_to(1);
        assert!(one.take() && !other.take());
        hub.broadcast();
        assert!(one.take() && other.take());
        hub.publish();
        wake_every_session();
        assert!(one.take() && other.take());
        assert!(!hub.is_ending());
        hub.end();
        assert!(hub.is_ending() && one.take() && other.take());
        hub.remove(1);
        hub.send_to(1);
        assert!(!one.take(), "a removed inbox gets nothing");
    }

    #[test]
    fn one_signal_wakes_one_taker_and_every_watcher() {
        let registry = WaiterRegistry::default();
        let [first, second, watcher] = [(); 3].map(|()| ThreadInbox::new());
        registry.enter(&first, Interest::Take);
        registry.enter(&first, Interest::Take);
        registry.enter(&watcher, Interest::Watch);
        registry.enter(&second, Interest::Take);
        registry.wake_some(1);
        assert!(first.take() && watcher.take() && !second.take());
        registry.wake_some(2);
        assert!(first.take() && watcher.take() && second.take());
        registry.exit(&first, Interest::Take);
        registry.wake_some(1);
        assert!(!first.take() && second.take(), "the next in line");
    }
}
