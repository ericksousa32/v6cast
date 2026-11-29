//! Injectable time source.
//!
//! Everything in the runtime that decides by time (frame cadence, keyframe
//! schedule, telemetry and reconnect timers) reads a [`Clock`] instead of
//! calling `Instant::now()`, so tests drive it with a [`ManualClock`] and run
//! without sleeping.
//!
//! Waiting goes through the clock as well: [`Clock::sleep_until`] blocks the
//! calling thread until the clock reaches a deadline. On the system clock that
//! is a plain sleep; on a manual clock the thread wakes when a test advances
//! the time past the deadline. Blocking waits are for the runtime's own
//! threads (capture, pacing, encode); async timers come with the slices that
//! need them.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use v6cast_media::capture::MediaEpoch;

/// A monotonic time source.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;

    /// Blocks the calling thread until the clock reads `deadline` or later.
    /// Returns at once when the deadline has passed.
    fn sleep_until(&self, deadline: Instant);

    /// A media epoch at the current time: create it right before the video
    /// and audio captures start (see `CaptureRequest::epoch`).
    fn epoch_now(&self) -> MediaEpoch {
        MediaEpoch::at(self.now())
    }
}

/// A clock shared between the parts of a session.
pub type SharedClock = Arc<dyn Clock>;

/// The system's monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep_until(&self, deadline: Instant) {
        // sleep() can wake early on some platforms; loop until the deadline.
        loop {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            std::thread::sleep(deadline - now);
        }
    }
}

/// A clock that only moves when told to. Clones share the same time.
#[derive(Debug, Clone)]
pub struct ManualClock {
    state: Arc<ManualState>,
}

/// The shared time, and a condition variable notified whenever it moves.
#[derive(Debug)]
struct ManualState {
    now: Mutex<Instant>,
    moved: Condvar,
    /// Threads inside `sleep_until` that had to wait. Counted under the
    /// lock before the first wait, so once a test sees its sleepers here,
    /// its next `advance` finds them blocked on the condition variable.
    #[cfg(test)]
    sleepers: std::sync::atomic::AtomicUsize,
}

impl ManualState {
    /// The time, also after a panic while it was locked: an `Instant` is
    /// always valid, so a poisoned lock is not an error here.
    fn lock(&self) -> MutexGuard<'_, Instant> {
        self.now.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl ManualClock {
    /// Starts at the current system time and stays there.
    pub fn new() -> Self {
        Self::starting_at(Instant::now())
    }

    pub fn starting_at(start: Instant) -> Self {
        Self {
            state: Arc::new(ManualState {
                now: Mutex::new(start),
                moved: Condvar::new(),
                #[cfg(test)]
                sleepers: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// Threads blocked in `sleep_until` on this clock (test builds only).
    #[cfg(test)]
    pub(crate) fn sleepers(&self) -> usize {
        self.state
            .sleepers
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Moves the time forward by `by`. Time never goes back, as with
    /// `Instant`.
    ///
    /// # Panics
    ///
    /// When the new time does not fit in an `Instant`. The time is left
    /// unchanged and the lock is released before the panic, so the clock and
    /// its sleepers keep working.
    pub fn advance(&self, by: Duration) {
        let mut now = self.state.lock();
        let Some(next) = now.checked_add(by) else {
            let at = *now;
            drop(now);
            panic!("ManualClock::advance({by:?}) overflows Instant (now {at:?})");
        };
        *now = next;
        self.state.moved.notify_all();
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.state.lock()
    }

    /// Waits until [`ManualClock::advance`] moves the time to `deadline` or
    /// later; never returns if nobody does.
    fn sleep_until(&self, deadline: Instant) {
        // Not Condvar::wait_while: on a poisoned lock it returns at the first
        // wakeup without checking the deadline again. Every wakeup here
        // rechecks it, poisoned or not.
        let mut now = self.state.lock();
        if *now >= deadline {
            return;
        }
        #[cfg(test)]
        self.state
            .sleepers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        while *now < deadline {
            now = self
                .state
                .moved
                .wait(now)
                .unwrap_or_else(|e| e.into_inner());
        }
        #[cfg(test)]
        self.state
            .sleepers
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits until `n` threads are blocked in `sleep_until` on `clock`.
    fn wait_for_sleepers(clock: &ManualClock, n: usize) {
        let give_up = Instant::now() + Duration::from_secs(5);
        while clock
            .state
            .sleepers
            .load(std::sync::atomic::Ordering::SeqCst)
            != n
        {
            assert!(Instant::now() < give_up, "{n} sleepers never blocked");
            std::thread::yield_now();
        }
    }

    #[test]
    fn the_manual_clock_moves_only_when_advanced() {
        let start = Instant::now();
        let clock = ManualClock::starting_at(start);
        assert_eq!(clock.now(), start);
        assert_eq!(clock.now(), start, "reading does not move it");
        clock.advance(Duration::from_millis(16));
        clock.advance(Duration::from_micros(667));
        assert_eq!(clock.now(), start + Duration::from_micros(16_667));
        clock.advance(Duration::ZERO);
        assert_eq!(clock.now() - start, Duration::from_micros(16_667));
    }

    #[test]
    fn clones_and_shared_handles_see_the_same_time() {
        let clock = ManualClock::new();
        let start = clock.now();
        let shared: SharedClock = Arc::new(clock.clone());
        let other = clock.clone();
        other.advance(Duration::from_secs(2));
        assert_eq!(shared.now() - start, Duration::from_secs(2));
        assert_eq!(clock.now(), shared.now());
        // Usable from another thread.
        let handle = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || shared.now()
        });
        assert_eq!(handle.join().unwrap(), clock.now());
    }

    #[test]
    fn the_epoch_comes_from_the_clock() {
        let clock = ManualClock::new();
        clock.advance(Duration::from_secs(5));
        assert_eq!(clock.epoch_now().instant(), clock.now());
    }

    #[test]
    fn a_new_manual_clock_starts_at_the_current_time() {
        let before = Instant::now();
        let clock = ManualClock::new();
        let default = ManualClock::default();
        let after = Instant::now();
        for c in [&clock, &default] {
            assert!(before <= c.now() && c.now() <= after);
        }
        // Independent clocks do not share time.
        let start = default.now();
        clock.advance(Duration::from_secs(60));
        assert_eq!(default.now(), start);
    }

    #[test]
    fn an_overflowing_advance_panics_and_leaves_the_clock_alone() {
        let clock = ManualClock::new();
        let start = clock.now();
        let overflow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            clock.advance(Duration::MAX)
        }));
        let message = overflow.expect_err("Instant + Duration::MAX overflows");
        let message = message
            .downcast_ref::<String>()
            .expect("a formatted message");
        assert!(message.contains("overflows Instant"), "{message}");
        assert_eq!(clock.now(), start, "the time did not move");
        assert!(
            !clock.state.now.is_poisoned(),
            "the lock was released first"
        );
        clock.advance(Duration::from_secs(1));
        clock.clone().advance(Duration::from_secs(1));
        assert_eq!(clock.now() - start, Duration::from_secs(2));
    }

    #[test]
    fn concurrent_advances_all_count_and_time_never_goes_back() {
        let clock = ManualClock::new();
        let start = clock.now();
        let (threads, ticks) = (8u32, 2000u32);
        let went_back = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..threads {
                let c = clock.clone();
                s.spawn(move || {
                    for _ in 0..ticks {
                        c.advance(Duration::from_micros(1));
                    }
                });
            }
            s.spawn(|| {
                let mut last = start;
                for _ in 0..20_000 {
                    let now = clock.now();
                    if now < last {
                        went_back.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    last = now;
                }
            });
        });
        assert!(!went_back.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            clock.now() - start,
            Duration::from_micros(u64::from(threads * ticks))
        );
    }

    #[test]
    fn clocks_cross_threads() {
        fn send_sync<T: Send + Sync + ?Sized>() {}
        send_sync::<ManualClock>();
        send_sync::<SystemClock>();
        send_sync::<SharedClock>();
        send_sync::<dyn Clock>();
    }

    #[test]
    fn sleeping_on_the_manual_clock_waits_for_advance() {
        let clock = ManualClock::new();
        let start = clock.now();
        // A deadline that has passed, or is now, returns at once.
        clock.sleep_until(start);
        clock.sleep_until(start - Duration::from_secs(1));

        let (woke_tx, woke_rx) = std::sync::mpsc::channel();
        let sleeper = {
            let clock = clock.clone();
            std::thread::spawn(move || {
                clock.sleep_until(start + Duration::from_secs(1));
                woke_tx.send(clock.now()).unwrap();
            })
        };
        // Not yet: half way there.
        wait_for_sleepers(&clock, 1);
        clock.advance(Duration::from_millis(500));
        assert!(woke_rx.recv_timeout(Duration::from_millis(50)).is_err());
        // Past the deadline: it wakes and sees the new time.
        clock.advance(Duration::from_millis(600));
        let woke_at = woke_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(woke_at - start, Duration::from_millis(1100));
        sleeper.join().unwrap();
    }

    #[test]
    fn one_advance_wakes_every_sleeper_that_is_due() {
        let clock = ManualClock::new();
        let start = clock.now();
        let (tx, rx) = std::sync::mpsc::channel();
        let sleepers: Vec<_> = [100u64, 200, 300]
            .into_iter()
            .map(|ms| {
                let (clock, tx) = (clock.clone(), tx.clone());
                std::thread::spawn(move || {
                    clock.sleep_until(start + Duration::from_millis(ms));
                    tx.send(ms).unwrap();
                })
            })
            .collect();
        // All three wait before the time moves, so the one advance has to
        // wake both that are due.
        wait_for_sleepers(&clock, 3);
        clock.advance(Duration::from_millis(250));
        let mut woke = vec![
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ];
        woke.sort_unstable();
        assert_eq!(woke, vec![100, 200]);
        wait_for_sleepers(&clock, 1);
        assert!(
            rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "300 ms still waits"
        );
        clock.advance(Duration::from_millis(50));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), 300);
        for s in sleepers {
            s.join().unwrap();
        }
    }

    /// Starts a thread that sleeps until `start + 1 s`, moves the time by
    /// 100 ms once it waits, and returns how long after `start` it woke (the
    /// time is then moved on past the deadline so it always ends).
    fn wake_after_a_partial_advance(clock: &ManualClock, start: Instant) -> Duration {
        let (tx, rx) = std::sync::mpsc::channel();
        let sleeper = {
            let clock = clock.clone();
            std::thread::spawn(move || {
                clock.sleep_until(start + Duration::from_secs(1));
                tx.send(clock.now()).unwrap();
            })
        };
        // Once it waits, a partial advance must not release it.
        wait_for_sleepers(clock, 1);
        clock.advance(Duration::from_millis(100));
        let early = rx.recv_timeout(Duration::from_millis(100));
        clock.advance(Duration::from_secs(2));
        let woke_at = early.unwrap_or_else(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap());
        sleeper.join().unwrap();
        woke_at - start
    }

    #[test]
    fn a_sleeper_waits_for_its_deadline_after_an_overflowing_advance() {
        // QA's case: before the fix the overflow poisoned the lock and the
        // first partial advance released the sleeper after 100 ms.
        let clock = ManualClock::new();
        let start = clock.now();
        let overflow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            clock.advance(Duration::MAX)
        }));
        assert!(overflow.is_err());
        clock.sleep_until(start);
        let woke = wake_after_a_partial_advance(&clock, start);
        assert!(
            woke >= Duration::from_secs(1),
            "woke after {woke:?}, before 1 s"
        );
    }

    #[test]
    fn a_poisoned_lock_cannot_release_a_sleeper_early() {
        // Poison the lock directly, as a panic elsewhere could.
        let clock = ManualClock::new();
        let start = clock.now();
        let state = Arc::clone(&clock.state);
        let poisoner = std::thread::spawn(move || {
            let _held = state.now.lock().unwrap();
            panic!("poison the clock");
        });
        assert!(poisoner.join().is_err());
        assert!(clock.state.now.is_poisoned());
        assert_eq!(clock.now(), start);
        let woke = wake_after_a_partial_advance(&clock, start);
        assert!(
            woke >= Duration::from_secs(1),
            "woke after {woke:?}, before 1 s"
        );
    }

    #[test]
    fn the_system_clock_sleeps_until_the_deadline() {
        let clock = SystemClock;
        let start = clock.now();
        clock.sleep_until(start - Duration::from_millis(1));
        clock.sleep_until(start + Duration::from_millis(5));
        assert!(clock.now() - start >= Duration::from_millis(5));
    }

    #[test]
    fn the_system_clock_is_monotonic() {
        let clock = SystemClock;
        let a = clock.now();
        let b = clock.now();
        assert!(b >= a);
        let shared: SharedClock = Arc::new(SystemClock);
        assert!(shared.now() >= a);
    }
}
