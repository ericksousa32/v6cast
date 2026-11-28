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
