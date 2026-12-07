//! A frame rate limit for captures whose source sends more frames than the
//! stream uses.
//!
//! Windows sends a frame for every screen update and, with Desktop
//! Duplication, for every pointer move: 200 a second while the mouse moves,
//! against the 30 or 60 the host encodes. Reading each one into memory and
//! converting it costs a CPU core for frames the host then drops. With a
//! limit, the capture keeps only the newest change and converts it when the
//! next send is due.
//!
//! The sends follow a grid (`due`, `due + interval`, ...), so a source that
//! updates at 90 Hz still gives 60 frames a second, not one for every second
//! update. The interval is 15/16 of the frame time (64 fps for 60, 32 for 30):
//! the host's pacer runs on its own ticks, and a capture a little faster than
//! them gives each tick a new frame instead of now and then none.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The limit, shared with the session that changes it.
#[derive(Debug, Clone, Default)]
pub(crate) struct RateLimit(Arc<AtomicU32>);

impl RateLimit {
    /// At most about `fps` frames a second; 0: no limit.
    pub(crate) fn set(&self, fps: u32) {
        self.0.store(fps, Ordering::Relaxed);
    }

    fn interval(&self) -> Option<Duration> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            fps => Some(Duration::from_secs(1) * 15 / (16 * fps)),
        }
    }
}

/// When the next frame may leave the capture.
#[derive(Debug, Default)]
pub(crate) struct Throttle {
    limit: RateLimit,
    due: Option<Instant>,
}

impl Throttle {
    pub(crate) fn new(limit: RateLimit) -> Self {
        Self { limit, due: None }
    }

    /// How long until a frame may be sent; zero when it may be sent now.
    pub(crate) fn wait(&self, now: Instant) -> Duration {
        match (self.limit.interval(), self.due) {
            (Some(_), Some(due)) => due.saturating_duration_since(now),
            _ => Duration::ZERO,
        }
    }

    /// A frame was sent at `now`.
    pub(crate) fn sent(&mut self, now: Instant) {
        let Some(interval) = self.limit.interval() else {
            self.due = None;
            return;
        };
        self.due = Some(match self.due {
            // On time, or late by less than a frame: stay on the grid.
            Some(due) if now >= due && now < due + interval => due + interval,
            // The first frame, a pause, or a new limit: a new grid.
            _ => now + interval,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn without_a_limit_every_frame_may_go() {
        let mut t = Throttle::default();
        let now = Instant::now();
        t.sent(now);
        assert_eq!(t.wait(now), Duration::ZERO);
    }

    #[test]
    fn a_limit_spaces_the_frames_slightly_under_the_frame_time() {
        let limit = RateLimit::default();
        limit.set(60);
        let mut t = Throttle::new(limit);
        let start = Instant::now();
        assert_eq!(
            t.wait(start),
            Duration::ZERO,
            "the first frame goes at once"
        );
        t.sent(start);
        let interval = Duration::from_micros(15_625);
        assert_eq!(t.wait(start), interval);
        assert_eq!(t.wait(start + ms(10)), interval - ms(10));
        assert_eq!(t.wait(start + interval), Duration::ZERO);
    }

    #[test]
    fn a_source_faster_than_the_limit_gives_the_limit() {
        // A 90 Hz screen under a 60 fps limit: a frame is sent at the first
        // update on or after each due time.
        let limit = RateLimit::default();
        limit.set(60);
        let mut t = Throttle::new(limit);
        let start = Instant::now();
        let mut sent = 0;
        for i in 0..900u32 {
            // Ten seconds of updates every 11.1 ms.
            let now = start + Duration::from_secs(10) * i / 900;
            if t.wait(now).is_zero() {
                t.sent(now);
                sent += 1;
            }
        }
        // 64 fps on the grid would be 640; updates every 11.1 ms land up to
        // one update late on it, which costs a few.
        assert!((560..=640).contains(&sent), "{sent} frames in 10 s");
    }

    #[test]
    fn after_a_pause_the_grid_starts_again() {
        let limit = RateLimit::default();
        limit.set(30);
        let mut t = Throttle::new(limit);
        let start = Instant::now();
        t.sent(start);
        // A still screen for a second, then a change: it goes at once, and
        // the next one waits a full interval, not a burst to catch up.
        let later = start + Duration::from_secs(1);
        assert_eq!(t.wait(later), Duration::ZERO);
        t.sent(later);
        assert_eq!(t.wait(later), Duration::from_micros(31_250));
    }

    #[test]
    fn the_limit_can_change_while_running() {
        let limit = RateLimit::default();
        let mut t = Throttle::new(limit.clone());
        let start = Instant::now();
        t.sent(start);
        assert_eq!(t.wait(start), Duration::ZERO);
        limit.set(30);
        t.sent(start);
        assert_eq!(t.wait(start), Duration::from_micros(31_250));
        limit.set(0);
        assert_eq!(t.wait(start), Duration::ZERO, "no limit: no wait");
    }
}
