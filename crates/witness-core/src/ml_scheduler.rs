//! Process-wide admission control for ML inference. Live captions get the
//! next available slot ahead of batch transcription so a background meeting
//! cannot continuously starve the active recording.

use std::sync::{Condvar, Mutex, OnceLock};

#[derive(Default)]
struct State {
    batch: bool,
    live: bool,
    /// Batch model loads in progress; they may overlap `batch`.
    loads: usize,
    live_waiters: usize,
    live_sessions: usize,
}

impl State {
    fn blocks(&self, kind: Kind) -> bool {
        let live_first = self.live || self.live_waiters > 0 || self.live_sessions > 0;
        match kind {
            Kind::Live => self.live || self.batch || self.loads > 0,
            Kind::Batch => self.batch || live_first,
            Kind::Load => live_first,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Live,
    Batch,
    Load,
}

pub struct Scheduler {
    state: Mutex<State>,
    available: Condvar,
}

impl Scheduler {
    fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            available: Condvar::new(),
        }
    }

    fn acquire(&self, kind: Kind) -> Permit<'_> {
        let mut state = self.state.lock().unwrap();
        if kind == Kind::Live {
            state.live_waiters += 1;
        }
        while state.blocks(kind) {
            state = self.available.wait(state).unwrap();
        }
        match kind {
            Kind::Live => {
                state.live_waiters -= 1;
                state.live = true;
            }
            Kind::Batch => state.batch = true,
            Kind::Load => state.loads += 1,
        }
        Permit {
            scheduler: self,
            kind,
        }
    }

    fn begin_live_session(&self) -> LiveSession<'_> {
        let mut state = self.state.lock().unwrap();
        state.live_sessions += 1;
        self.available.notify_all();
        LiveSession { scheduler: self }
    }
}

pub struct Permit<'a> {
    scheduler: &'a Scheduler,
    kind: Kind,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.scheduler.state.lock().unwrap();
        match self.kind {
            Kind::Live => state.live = false,
            Kind::Batch => state.batch = false,
            Kind::Load => state.loads -= 1,
        }
        self.scheduler.available.notify_all();
    }
}

pub struct LiveSession<'a> {
    scheduler: &'a Scheduler,
}

impl Drop for LiveSession<'_> {
    fn drop(&mut self) {
        let mut state = self.scheduler.state.lock().unwrap();
        state.live_sessions -= 1;
        self.scheduler.available.notify_all();
    }
}

fn scheduler() -> &'static Scheduler {
    static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();
    SCHEDULER.get_or_init(Scheduler::new)
}

pub fn batch() -> Permit<'static> {
    scheduler().acquire(Kind::Batch)
}

/// For loading a model a batch job needs later: may overlap batch inference,
/// but like it never runs beside live work.
pub fn batch_load() -> Permit<'static> {
    scheduler().acquire(Kind::Load)
}

pub fn live() -> Permit<'static> {
    scheduler().acquire(Kind::Live)
}

/// Hold for the lifetime of a live-caption worker. Batch jobs pause between
/// inference calls until the active recording releases this guard.
pub fn live_session() -> LiveSession<'static> {
    scheduler().begin_live_session()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn live_waiter_gets_the_next_slot_before_batch() {
        let scheduler = Scheduler::new();
        let first = scheduler.acquire(Kind::Batch);
        let (tx, rx) = mpsc::channel();

        std::thread::scope(|scope| {
            let live_tx = tx.clone();
            let live_scheduler = &scheduler;
            scope.spawn(move || {
                let _permit = live_scheduler.acquire(Kind::Live);
                live_tx.send("live").unwrap();
                std::thread::sleep(Duration::from_millis(20));
            });

            // Wait until the live waiter has registered before adding batch
            // work, making the priority assertion deterministic.
            loop {
                if scheduler.state.lock().unwrap().live_waiters == 1 {
                    break;
                }
                std::thread::yield_now();
            }

            let batch_tx = tx.clone();
            let batch_scheduler = &scheduler;
            scope.spawn(move || {
                let _permit = batch_scheduler.acquire(Kind::Batch);
                batch_tx.send("batch").unwrap();
            });

            drop(first);
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), "live");
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), "batch");
        });
    }

    #[test]
    fn model_loads_overlap_batch_but_not_live_work() {
        let scheduler = Scheduler::new();
        let batch = scheduler.acquire(Kind::Batch);
        let load = scheduler.acquire(Kind::Load); // must not block
        drop(batch);
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let live_scheduler = &scheduler;
            let live_tx = tx.clone();
            scope.spawn(move || {
                let _session = live_scheduler.begin_live_session();
                let permit = live_scheduler.acquire(Kind::Live);
                live_tx.send("live").unwrap();
                std::thread::sleep(Duration::from_millis(30));
                drop(permit);
                live_tx.send("session over").unwrap();
            });
            // Live inference waits for a load that is already running…
            assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
            drop(load);
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), "live");
            // …and a new load waits for the whole live session.
            let load_scheduler = &scheduler;
            scope.spawn(move || {
                let _permit = load_scheduler.acquire(Kind::Load);
                tx.send("load").unwrap();
            });
            let next = || rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(next(), "session over");
            assert_eq!(next(), "load");
        });
    }

    #[test]
    fn live_session_pauses_new_batch_work() {
        let scheduler = Scheduler::new();
        let session = scheduler.begin_live_session();
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let batch_scheduler = &scheduler;
            scope.spawn(move || {
                let _permit = batch_scheduler.acquire(Kind::Batch);
                tx.send(()).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
            drop(session);
            rx.recv_timeout(Duration::from_secs(1)).unwrap();
        });
    }
}
