//! Injectable time source.
//!
//! Everything in the runtime that decides by time (frame cadence, keyframe
//! schedule, telemetry and reconnect timers) reads a [`Clock`] instead of
//! calling `Instant::now()`, so tests drive it with a [`ManualClock`] and run
//! without sleeping.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use v6cast_media::capture::MediaEpoch;

/// A monotonic time source.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;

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
}

/// A clock that only moves when told to. Clones share the same time.
#[derive(Debug, Clone)]
pub struct ManualClock {
    now: Arc<Mutex<Instant>>,
}

impl ManualClock {
    /// Starts at the current system time and stays there.
    pub fn new() -> Self {
        Self::starting_at(Instant::now())
    }

    pub fn starting_at(start: Instant) -> Self {
        Self {
            now: Arc::new(Mutex::new(start)),
        }
    }

    /// Moves the time forward by `by`. Time never goes back, as with
    /// `Instant`.
    pub fn advance(&self, by: Duration) {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        *now += by;
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_system_clock_is_monotonic() {
        let clock = SystemClock;
        let a = clock.now();
        let b = clock.now();
        assert!(b >= a);
        let shared: SharedClock = Arc::new(SystemClock);
        assert!(shared.now() >= a);
    }
}
