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

    /// Ticks at `rate` on the epoch's timeline, starting with the first tick
    /// at or after `from`. Ticks before `from` are neither sent nor counted
    /// as skipped or idle: use it when the pacer starts after the epoch (the
    /// portal dialog runs after the epoch is taken) or replaces one at
    /// another rate. To keep the timestamps increasing across a rate change,
    /// pass a `from` later than the old pacer's last tick.
    pub fn resume(epoch: MediaEpoch, rate: FrameRate, from: Instant) -> Self {
        let mut pacer = Self::new(epoch, rate);
        let elapsed = from.saturating_duration_since(pacer.epoch).as_nanos();
        let fps = u128::from(pacer.fps);
        // First index whose time is at or after `from`: ceil(elapsed * fps).
        let first = (elapsed * fps).div_ceil(1_000_000_000);
        pacer.next = u64::try_from(first).unwrap_or(u64::MAX);
        pacer
    }

    /// The newest frame it holds (one waiting for a tick, else the last one
    /// sent), to hand to a pacer that replaces this one.
    pub fn into_frame(self) -> Option<F> {
        self.fresh.or(self.last)
    }

    /// When the last tick that produced a frame was due.
    pub fn last_tick_at(&self) -> Option<Instant> {
        (self.stats.ticks > 0).then(|| self.tick_at(self.next.saturating_sub(1)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clock, ManualClock};

    fn frame(w: u32, h: u32) -> YuvFrame {
        YuvFrame::black(Resolution::new(w, h)).unwrap()
    }

    fn pacer(rate: FrameRate) -> (FramePacer<YuvFrame>, Instant) {
        let epoch = MediaEpoch::now();
        (FramePacer::new(epoch, rate), epoch.instant())
    }

    /// Runs the pacer on time for `seconds`, with one frame pushed at the
    /// start; returns (index, timestamp, repeated) of every tick.
    fn still_screen(rate: FrameRate, seconds: u64) -> (Vec<(u64, u64, bool)>, PacerStats) {
        let (mut p, epoch) = pacer(rate);
        p.push(frame(64, 64));
        let end = epoch + Duration::from_secs(seconds);
        let mut ticks = Vec::new();
        while p.next_tick_at() < end {
            let now = p.next_tick_at();
            let t = p.tick(now).expect("a tick is due");
            assert_eq!(t.at, now);
            ticks.push((t.index, t.timestamp_us, t.repeated));
        }
        (ticks, p.stats())
    }

    #[test]
    fn a_still_screen_gets_every_tick_of_the_cadence() {
        for (rate, fps) in [(FrameRate::Fps60, 60), (FrameRate::Fps30, 30)] {
            let (ticks, stats) = still_screen(rate, 10);
            assert_eq!(ticks.len() as u64, 10 * fps, "{fps} fps");
            assert!(!ticks[0].2, "the first tick sends the frame");
            assert!(ticks[1..].iter().all(|t| t.2), "the rest repeat it");
            assert_eq!(stats.ticks, 10 * fps);
            assert_eq!(stats.repeated, 10 * fps - 1);
            assert_eq!((stats.skipped_ticks, stats.dropped_frames), (0, 0));
            for (n, (index, ts, _)) in ticks.iter().enumerate() {
                assert_eq!(*index, n as u64);
                assert_eq!(*ts, n as u64 * 1_000_000 / fps, "{fps} fps tick {n}");
            }
            assert!(ticks.windows(2).all(|w| w[1].1 > w[0].1));
        }
    }

    #[test]
    fn ticks_are_exact_and_do_not_drift() {
        let (p, epoch) = pacer(FrameRate::Fps60);
        assert_eq!(p.tick_at(3), epoch + Duration::from_millis(50));
        assert_eq!(p.tick_at(60 * 3600), epoch + Duration::from_secs(3600));
        assert_eq!(p.timestamp_us(60 * 3600), 3_600_000_000);
        assert_eq!(p.period(), Duration::from_nanos(16_666_666));
        assert_eq!(p.next_tick_at(), epoch, "the first tick is at the epoch");
    }

    #[test]
    fn the_newest_frame_wins_and_the_last_one_repeats() {
        let (mut p, epoch) = pacer(FrameRate::Fps30);
        p.push(frame(64, 64));
        p.push(frame(64, 64));
        p.push(frame(96, 64));
        let t = p.tick(epoch).unwrap();
        assert_eq!(t.frame.resolution(), Resolution::new(96, 64), "the newest");
        assert!(!t.repeated);
        assert_eq!(p.stats().dropped_frames, 2);
        // Nothing new: the same frame again.
        let next = p.next_tick_at();
        let t = p.tick(next).unwrap();
        assert!(t.repeated);
        assert_eq!(t.frame.resolution(), Resolution::new(96, 64));
        // A new frame between ticks is used, not repeated.
        p.push(frame(96, 64));
        let next = p.next_tick_at();
        assert!(!p.tick(next).unwrap().repeated);
        assert_eq!(p.stats().repeated, 1);
    }

    #[test]
    fn nothing_is_due_before_the_next_tick() {
        let (mut p, epoch) = pacer(FrameRate::Fps60);
        p.push(frame(64, 64));
        assert!(p.tick(epoch).is_some());
        let next = p.next_tick_at();
        assert!(p.tick(next - Duration::from_nanos(1)).is_none());
        assert!(p.tick(epoch).is_none(), "a tick is never sent twice");
        assert_eq!(p.tick(next).unwrap().index, 1);
    }

    #[test]
    fn a_late_caller_skips_ticks_instead_of_bursting() {
        let (mut p, epoch) = pacer(FrameRate::Fps60);
        p.push(frame(64, 64));
        assert_eq!(p.tick(epoch).unwrap().index, 0);
        // 100 ms late: ticks 1 to 5 are gone, tick 6 is sent.
        let t = p.tick(epoch + Duration::from_millis(100)).unwrap();
        assert_eq!((t.index, t.skipped, t.timestamp_us), (6, 5, 100_000));
        assert_eq!(t.at, epoch + Duration::from_millis(100));
        assert!(
            p.tick(epoch + Duration::from_millis(100)).is_none(),
            "no burst"
        );
        assert_eq!(p.next_tick_at(), p.tick_at(7));
        assert_eq!(p.stats().skipped_ticks, 5);
    }

    #[test]
    fn ticks_before_the_first_frame_send_nothing() {
        let (mut p, epoch) = pacer(FrameRate::Fps30);
        assert!(p.tick(epoch).is_none());
        let next = p.next_tick_at();
        assert!(p.tick(next).is_none());
        p.push(frame(64, 64));
        let next = p.next_tick_at();
        let t = p.tick(next).unwrap();
        assert_eq!((t.index, t.repeated), (2, false));
        assert_eq!(t.new_size, Some(Resolution::new(64, 64)));
        assert_eq!((p.stats().idle_ticks, p.stats().ticks), (2, 1));
    }

    #[test]
    fn a_late_poll_before_the_first_frame_counts_every_missed_tick_as_idle() {
        let (mut p, epoch) = pacer(FrameRate::Fps60);
        assert!(p.tick(epoch + Duration::from_secs(1)).is_none());
        // Ticks 0 to 60 were all due and had nothing to send: idle, not skipped.
        assert_eq!((p.stats().idle_ticks, p.stats().skipped_ticks), (61, 0));
        p.push(frame(64, 64));
        let next = p.next_tick_at();
        assert_eq!(p.tick(next).unwrap().index, 61);
    }

    /// A frame with a size and nothing else, so long runs stay cheap.
    struct Sized(Resolution);

    impl PacedFrame for Sized {
        fn resolution(&self) -> Resolution {
            self.0
        }
    }

    #[test]
    fn every_tick_is_sent_skipped_or_idle_exactly_once() {
        // From QA's S1 review: a caller late by random amounts, frames
        // arriving at random. Indices only grow, every tick is due when sent,
        // and sent + skipped + idle ticks cover every index up to the last.
        for rate in [FrameRate::Fps30, FrameRate::Fps60] {
            let epoch = MediaEpoch::now();
            let mut p = FramePacer::new(epoch, rate);
            let mut seed = 0x9e37_79b9_7f4a_7c15_u64 ^ u64::from(rate.fps());
            let mut below = |n: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % n
            };
            let mut now = epoch.instant();
            let (mut last_index, mut last_ts) = (None::<u64>, 0);
            for _ in 0..20_000 {
                if below(3) == 0 {
                    p.push(Sized(Resolution::new(64, 64)));
                }
                now += match below(10) {
                    0 => Duration::from_millis(below(400)),
                    1..=3 => Duration::from_micros(below(5_000)),
                    _ => p.next_tick_at().saturating_duration_since(now),
                };
                if let Some(t) = p.tick(now) {
                    assert!(t.at <= now, "a tick that is not due");
                    if let Some(last) = last_index {
                        assert!(t.index > last, "a tick went back or repeated");
                        assert!(t.timestamp_us > last_ts);
                    }
                    last_index = Some(t.index);
                    last_ts = t.timestamp_us;
                }
            }
            let s = p.stats();
            let last = last_index.expect("some tick was sent");
            assert_eq!(s.ticks + s.skipped_ticks + s.idle_ticks, last + 1, "{s:?}");
        }
    }

    #[test]
    fn a_pacer_resumed_after_the_epoch_counts_no_earlier_ticks() {
        // The portal dialog took 10 s after the epoch.
        let epoch = MediaEpoch::now();
        let from = epoch.instant() + Duration::from_secs(10);
        let mut p = FramePacer::resume(epoch, FrameRate::Fps60, from);
        assert_eq!(p.next_tick_at(), from, "10 s is a tick: it is the first");
        p.push(frame(64, 64));
        let t = p.tick(from).unwrap();
        assert_eq!((t.index, t.skipped, t.timestamp_us), (600, 0, 10_000_000));
        let s = p.stats();
        assert_eq!((s.ticks, s.skipped_ticks, s.idle_ticks), (1, 0, 0));
        // Between two ticks: the next one after it.
        let mut p = FramePacer::<YuvFrame>::resume(
            epoch,
            FrameRate::Fps30,
            epoch.instant() + Duration::from_millis(10),
        );
        assert_eq!(
            p.next_tick_at(),
            epoch.instant() + Duration::from_nanos(33_333_333)
        );
        assert!(p
            .tick(epoch.instant() + Duration::from_millis(20))
            .is_none());
        // Before the epoch: the first tick is the epoch.
        let p = FramePacer::<YuvFrame>::resume(
            epoch,
            FrameRate::Fps60,
            epoch.instant() - Duration::from_secs(1),
        );
        assert_eq!(p.next_tick_at(), epoch.instant());
    }

    #[test]
    fn a_rate_change_carries_the_frame_and_keeps_timestamps_increasing() {
        let (mut old, epoch) = pacer(FrameRate::Fps60);
        old.push(frame(96, 64));
        let mut last_ts = 0;
        for _ in 0..61 {
            let at = old.next_tick_at();
            last_ts = old.tick(at).unwrap().timestamp_us;
        }
        // 61 ticks at 60 fps: the last at 1 s.
        assert_eq!(old.last_tick_at(), Some(epoch + Duration::from_secs(1)));
        assert_eq!(last_ts, 1_000_000);
        let after = old.last_tick_at().unwrap() + Duration::from_nanos(1);
        let mut new = FramePacer::resume(MediaEpoch::at(epoch), FrameRate::Fps30, after);
        new.push(old.into_frame().expect("the frame is carried"));
        let at = new.next_tick_at();
        let t = new.tick(at).unwrap();
        assert!(
            t.timestamp_us > last_ts,
            "{} after {last_ts}",
            t.timestamp_us
        );
        assert_eq!((t.index, t.timestamp_us), (31, 1_033_333));
        assert!(!t.repeated, "the carried frame is sent as new");
        assert_eq!(
            t.new_size,
            Some(Resolution::new(96, 64)),
            "the new pacer flags it"
        );
        assert_eq!(new.stats().skipped_ticks, 0);
    }

    #[test]
    fn into_frame_prefers_the_waiting_frame() {
        let (mut p, epoch) = pacer(FrameRate::Fps60);
        assert!(
            FramePacer::<YuvFrame>::new(MediaEpoch::at(epoch), FrameRate::Fps60)
                .into_frame()
                .is_none()
        );
        assert_eq!(p.last_tick_at(), None, "nothing sent yet");
        p.push(frame(64, 64));
        p.tick(epoch).unwrap();
        p.push(frame(96, 64));
        assert_eq!(
            p.into_frame().unwrap().resolution(),
            Resolution::new(96, 64)
        );
    }

    #[test]
    fn a_size_change_is_flagged_once() {
        let (mut p, _) = pacer(FrameRate::Fps60);
        let mut sizes = Vec::new();
        for (w, h) in [(640, 368), (640, 368), (1280, 720), (1280, 720)] {
            p.push(frame(w, h));
            let next = p.next_tick_at();
            sizes.push(p.tick(next).unwrap().new_size);
            // A repeat never flags a size change.
            let next = p.next_tick_at();
            assert_eq!(p.tick(next).unwrap().new_size, None);
        }
        let r = Resolution::new;
        assert_eq!(
            sizes,
            vec![Some(r(640, 368)), None, Some(r(1280, 720)), None]
        );
    }

    #[test]
    fn a_pacing_thread_runs_on_the_manual_clock() {
        // A thread sleeps on the clock until each tick, as the host will;
        // the test moves the time one period at a time.
        let clock = ManualClock::new();
        let epoch = clock.epoch_now();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let clock = clock.clone();
            std::thread::spawn(move || {
                let mut p = FramePacer::new(epoch, FrameRate::Fps30);
                p.push(frame(64, 64));
                for _ in 0..5 {
                    clock.sleep_until(p.next_tick_at());
                    let t = p.tick(clock.now()).expect("due after the sleep");
                    tx.send((t.index, t.timestamp_us, t.skipped)).unwrap();
                }
            })
        };
        let wait = Duration::from_secs(5);
        assert_eq!(
            rx.recv_timeout(wait).unwrap(),
            (0, 0, 0),
            "tick 0 is at the epoch"
        );
        for n in 1..5u64 {
            assert!(
                rx.recv_timeout(Duration::from_millis(20)).is_err(),
                "not before time"
            );
            clock.advance(Duration::from_nanos(33_333_334));
            assert_eq!(rx.recv_timeout(wait).unwrap(), (n, n * 1_000_000 / 30, 0));
        }
        worker.join().unwrap();
    }
}
