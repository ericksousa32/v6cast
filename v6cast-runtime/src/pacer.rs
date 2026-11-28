//! Fixed-cadence frame pacing for the host.
//!
//! Desktop compositors deliver a captured frame only when something on the
//! screen changed: a still window sends about one frame every two seconds.
//! The encoder must still run at the target frame rate, so that viewers see a
//! steady stream, keyframes arrive on time and a lost frame is replaced
//! quickly. [`FramePacer`] turns the irregular capture into fixed ticks:
//!
//! * tick `n` is due at `epoch + n / fps`, computed from the tick number, so
//!   rounding never accumulates;
//! * at each tick the newest captured frame is used; with none since the
//!   previous tick, the last frame is repeated (it encodes to a nearly empty
//!   P frame);
//! * frames that arrive faster than the cadence replace each other, and only
//!   the newest reaches the encoder;
//! * when the caller is late (a slow encode), the missed ticks are skipped,
//!   not sent in a burst, and the stream continues on the cadence;
//! * a frame whose size differs from the previous one is flagged, so the
//!   caller can open a new encoder.
//!
//! The timestamp of a tick is its time since the epoch, so the stream's
//! timestamps follow the cadence and share the epoch with the audio.
//!
//! The pacer itself does not wait: the caller sleeps on its
//! [`Clock`](crate::Clock) until [`FramePacer::next_tick_at`] and then calls
//! [`FramePacer::tick`].

use std::time::{Duration, Instant};

use v6cast_media::capture::{CapturedFrame, MediaEpoch};
use v6cast_media::{FrameRate, Resolution, YuvFrame};

/// A frame the pacer can schedule.
pub trait PacedFrame {
    fn resolution(&self) -> Resolution;
}

impl PacedFrame for YuvFrame {
    fn resolution(&self) -> Resolution {
        YuvFrame::resolution(self)
    }
}

impl PacedFrame for CapturedFrame {
    fn resolution(&self) -> Resolution {
        self.frame.resolution()
    }
}

/// One tick of the cadence, with the frame to encode.
#[derive(Debug)]
pub struct Tick<'a, F> {
    /// Tick number since the epoch.
    pub index: u64,
    /// When the tick was due.
    pub at: Instant,
    /// Microseconds from the epoch to the tick; strictly increasing.
    pub timestamp_us: u64,
    pub frame: &'a F,
    /// No new frame arrived since the previous tick: this is the last one again.
    pub repeated: bool,
    /// The frame size changed (or this is the first frame): open a new
    /// encoder for it.
    pub new_size: Option<Resolution>,
    /// Ticks missed since the previous one because the caller was late.
    pub skipped: u64,
}

/// Counters since the pacer started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacerStats {
    /// Ticks that produced a frame.
    pub ticks: u64,
    /// Of those, ticks that repeated the previous frame.
    pub repeated: u64,
    /// Captured frames replaced by a newer one before any tick used them.
    pub dropped_frames: u64,
    /// Ticks missed because the caller was late.
    pub skipped_ticks: u64,
    /// Ticks before the first captured frame (nothing to send).
    pub idle_ticks: u64,
}

/// Fixed-cadence scheduler. See the module docs.
#[derive(Debug)]
pub struct FramePacer<F> {
    epoch: Instant,
    fps: u32,
    /// Number of the next tick that is due.
    next: u64,
    /// Newest frame not yet used by a tick.
    fresh: Option<F>,
    /// Frame of the last tick, repeated while nothing new arrives.
    last: Option<F>,
    last_size: Option<Resolution>,
    stats: PacerStats,
}

impl<F: PacedFrame> FramePacer<F> {
    /// Ticks at `rate`, the first one at the epoch.
    pub fn new(epoch: MediaEpoch, rate: FrameRate) -> Self {
        Self {
            epoch: epoch.instant(),
            fps: u32::from(rate.fps()),
            next: 0,
            fresh: None,
            last: None,
            last_size: None,
            stats: PacerStats::default(),
        }
    }

    /// Hands over a captured frame. A frame that is still waiting for a
    /// tick is replaced and counted as dropped.
    pub fn push(&mut self, frame: F) {
        if self.fresh.replace(frame).is_some() {
            self.stats.dropped_frames += 1;
        }
    }

    /// When the next tick is due.
    pub fn next_tick_at(&self) -> Instant {
        self.tick_at(self.next)
    }

    /// The tick due at `now`, if any. Ticks the caller missed are skipped;
    /// before the first frame, due ticks pass without output.
    pub fn tick(&mut self, now: Instant) -> Option<Tick<'_, F>> {
        if now < self.next_tick_at() {
            return None;
        }
        // The latest tick that is due: index = floor(elapsed * fps).
        let elapsed = now.saturating_duration_since(self.epoch).as_nanos();
        let latest = u64::try_from(elapsed * u128::from(self.fps) / 1_000_000_000)
            .unwrap_or(u64::MAX)
            .max(self.next);
        let index = latest;
        let skipped = index - self.next;
        self.next = index.saturating_add(1);

        let repeated = match self.fresh.take() {
            Some(frame) => {
                self.last = Some(frame);
                false
            }
            None if self.last.is_some() => true,
            None => {
                self.stats.idle_ticks += 1 + skipped;
                return None;
            }
        };
        self.stats.ticks += 1;
        self.stats.repeated += u64::from(repeated);
        self.stats.skipped_ticks += skipped;
        let frame = self.last.as_ref()?;
        let size = frame.resolution();
        let new_size = (self.last_size != Some(size)).then_some(size);
        self.last_size = Some(size);
        Some(Tick {
            index,
            at: self.tick_at(index),
            timestamp_us: self.timestamp_us(index),
            frame,
            repeated,
            new_size,
            skipped,
        })
    }

    pub fn stats(&self) -> PacerStats {
        self.stats
    }

    /// Time between two ticks (rounded; ticks themselves are exact).
    pub fn period(&self) -> Duration {
        Duration::from_nanos(1_000_000_000 / u64::from(self.fps))
    }

    fn tick_at(&self, index: u64) -> Instant {
        let nanos = u128::from(index) * 1_000_000_000 / u128::from(self.fps);
        self.epoch + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    fn timestamp_us(&self, index: u64) -> u64 {
        let micros = u128::from(index) * 1_000_000 / u128::from(self.fps);
        u64::try_from(micros).unwrap_or(u64::MAX)
    }
}
