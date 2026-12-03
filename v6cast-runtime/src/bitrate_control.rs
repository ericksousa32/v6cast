//! The host's adaptive bitrate: follow what the viewers' paths can carry.
//!
//! One stream goes to every viewer, so the worst viewer sets it. Once per
//! [`UPDATE_INTERVAL`] the host session hands the [`BitrateController`] one
//! [`PathSignal`] per viewer and gets back a new target bitrate, if any:
//!
//! * **Loss** (a viewer reports more than [`CONGESTION_LOSS_PPM`] of its
//!   datagrams lost): the target drops at once by a quarter, or by half for
//!   heavy loss.
//! * **A queue** (a viewer's round trip well above the least seen, in
//!   [`QUEUE_SAMPLES`] updates in a row): the target drops by a tenth. One
//!   high round trip alone only holds the target still: on Wi-Fi a single
//!   spike is common and says little, and the first internet tests dropped
//!   the bitrate by half for spikes that lasted a second, with no loss.
//! * After either, the target never goes below the preset's minimum and
//!   does not rise again for [`HOLD_AFTER_CONGESTION`].
//! * **A clean path** (loss under [`CLEAN_LOSS_PPM`] and no queue) for a while:
//!   the target rises by a tenth, up to the preset's maximum. Rising is slow
//!   and falling is fast, so the stream finds the path's limit from below.
//! * In between (a little loss): nothing changes.
//!
//! The frame rate is never touched: the plan gives it priority over quality.
//! openh264 is rebuilt for every new bitrate, which costs an IDR, so with it
//! the controller waits longer between changes ([`EncoderKind::Software`]).
//!
//! Reports are bounded before use (loss at 100%, a round trip at 10 s), and a
//! viewer whose last report is older than [`STALE_REPORT`] does not count.

use std::time::{Duration, Instant};

use v6cast_media::codec::BitrateRange;

/// How often the session updates the controller.
pub const UPDATE_INTERVAL: Duration = Duration::from_secs(1);
/// Loss above this is congestion: 2%.
pub const CONGESTION_LOSS_PPM: u32 = 20_000;
/// Loss above this halves the bitrate: 10%.
pub const HEAVY_LOSS_PPM: u32 = 100_000;
/// Loss below this counts as a clean path: 0.5%.
pub const CLEAN_LOSS_PPM: u32 = 5_000;
/// Updates in a row with a high round trip before it counts as a queue.
pub const QUEUE_SAMPLES: u32 = 2;
/// What a queue without loss leaves of the target.
const QUEUE_FACTOR: f64 = 0.9;
/// No rise for this long after congestion.
pub const HOLD_AFTER_CONGESTION: Duration = Duration::from_secs(10);
/// A viewer report older than this is ignored.
pub const STALE_REPORT: Duration = Duration::from_secs(3);
/// Longest round trip believed; above it the value is clamped.
const MAX_RTT: Duration = Duration::from_secs(10);

/// What the encoder costs per change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    /// Retunes in place (VA-API).
    Hardware,
    /// Rebuilt with an IDR for every change (openh264).
    Software,
}

impl EncoderKind {
    /// Clean time needed before a rise, and between rises.
    fn rise_after(self) -> Duration {
        match self {
            Self::Hardware => Duration::from_secs(5),
            Self::Software => Duration::from_secs(10),
        }
    }

    /// Shortest time between two drops.
    fn drop_after(self) -> Duration {
        match self {
            Self::Hardware => Duration::from_secs(1),
            Self::Software => Duration::from_secs(3),
        }
    }
}

/// One viewer's path, as the host sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathSignal {
    /// Datagram loss the viewer reported for its last interval.
    pub loss_ppm: u32,
    /// The QUIC round trip now, and the least seen on this connection.
    pub rtt: Duration,
    pub min_rtt: Duration,
}

impl PathSignal {
    fn bounded(self) -> Self {
        Self {
            loss_ppm: self.loss_ppm.min(1_000_000),
            rtt: self.rtt.min(MAX_RTT),
            min_rtt: self.min_rtt.min(MAX_RTT),
        }
    }

    /// The round trip grew well beyond the least seen: a queue is filling.
    /// Half the least seen plus 20 ms, so the jitter of a short path is not
    /// taken for a queue.
    fn queueing(&self) -> bool {
        self.rtt > self.min_rtt + self.min_rtt / 2 + Duration::from_millis(20)
    }
}

/// Why the target changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateReason {
    /// Loss or a growing queue on some viewer's path.
    Congestion,
    /// Every path has been clean for a while.
    Headroom,
}

/// A new target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateChange {
    pub bitrate_bps: u32,
    pub reason: BitrateReason,
}

/// See the module docs.
#[derive(Debug, Clone)]
pub struct BitrateController {
    range: BitrateRange,
    current: u32,
    last_change: Option<Instant>,
    /// Since when every path has been clean.
    clean_since: Option<Instant>,
    hold_until: Option<Instant>,
    /// Updates in a row with a high round trip.
    queueing_streak: u32,
}

impl BitrateController {
    /// Starts at the range's default.
    pub fn new(range: BitrateRange) -> Self {
        Self {
            range,
            current: range.default_bps,
            last_change: None,
            clean_since: None,
            hold_until: None,
            queueing_streak: 0,
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.current
    }

    pub fn range(&self) -> BitrateRange {
        self.range
    }

    /// One update at `now` with the fresh signals of every viewer.
    pub fn update(
        &mut self,
        now: Instant,
        paths: &[PathSignal],
        encoder: EncoderKind,
    ) -> Option<BitrateChange> {
        if paths.is_empty() {
            // Nobody to measure: keep the target, start over when someone comes.
            self.clean_since = None;
            self.queueing_streak = 0;
            return None;
        }
        let paths: Vec<PathSignal> = paths.iter().map(|p| p.bounded()).collect();
        let worst_loss = paths.iter().map(|p| p.loss_ppm).max().unwrap_or(0);
        let queueing = paths.iter().any(PathSignal::queueing);
        let since_change = self.last_change.map(|t| now.saturating_duration_since(t));

        self.queueing_streak = if queueing {
            self.queueing_streak + 1
        } else {
            0
        };
        let lossy = worst_loss > CONGESTION_LOSS_PPM;
        if lossy || self.queueing_streak >= QUEUE_SAMPLES {
            self.clean_since = None;
            self.hold_until = Some(now + HOLD_AFTER_CONGESTION);
            if since_change.is_some_and(|d| d < encoder.drop_after()) {
                return None;
            }
            let factor = if worst_loss > HEAVY_LOSS_PPM {
                0.5
            } else if lossy {
                0.75
            } else {
                QUEUE_FACTOR
            };
            let target = self.range.clamp((f64::from(self.current) * factor) as u32);
            return self.change(now, target, BitrateReason::Congestion);
        }
        if queueing || worst_loss >= CLEAN_LOSS_PPM {
            // One high round trip, or a little loss: hold still.
            self.clean_since = None;
            return None;
        }
        let clean_since = *self.clean_since.get_or_insert(now);
        let held = self.hold_until.is_some_and(|until| now < until);
        let clean_long_enough = now.saturating_duration_since(clean_since) >= encoder.rise_after();
        let rose_long_ago = since_change.is_none_or(|d| d >= encoder.rise_after());
        if held || !clean_long_enough || !rose_long_ago {
            return None;
        }
        let step = (self.current / 10).max(250_000);
        let target = self.range.clamp(self.current.saturating_add(step));
        self.change(now, target, BitrateReason::Headroom)
    }

    fn change(
        &mut self,
        now: Instant,
        target: u32,
        reason: BitrateReason,
    ) -> Option<BitrateChange> {
        if target == self.current {
            return None;
        }
        self.current = target;
        self.last_change = Some(now);
        Some(BitrateChange {
            bitrate_bps: target,
            reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use v6cast_media::codec::bitrate_range;
    use v6cast_protocol::{FrameRate, Preset};

    use super::*;

    const HW: EncoderKind = EncoderKind::Hardware;
    const SW: EncoderKind = EncoderKind::Software;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn path(loss_ppm: u32, rtt_ms: u64) -> PathSignal {
        PathSignal {
            loss_ppm,
            rtt: ms(rtt_ms),
            min_rtt: ms(20),
        }
    }

    const CLEAN: PathSignal = PathSignal {
        loss_ppm: 0,
        rtt: Duration::from_millis(22),
        min_rtt: Duration::from_millis(20),
    };

    fn range() -> BitrateRange {
        bitrate_range(Preset::P1080, FrameRate::Fps60)
    }

    /// Updates once a second from `t0 + from` for `count` seconds; returns
    /// the changes.
    fn run(
        c: &mut BitrateController,
        t0: Instant,
        from: u64,
        count: u64,
        paths: &[PathSignal],
        kind: EncoderKind,
    ) -> Vec<(u64, BitrateChange)> {
        (from..from + count)
            .filter_map(|s| c.update(t0 + secs(s), paths, kind).map(|ch| (s, ch)))
            .collect()
    }

    #[test]
    fn a_clean_path_raises_the_bitrate_slowly_up_to_the_maximum() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        assert_eq!(c.bitrate(), 8_000_000);
        let changes = run(&mut c, t0, 0, 60, &[CLEAN], HW);
        // The first rise after 5 clean seconds, then every 5 s, by 10%.
        assert_eq!(changes[0].0, 5);
        assert_eq!(changes[0].1.bitrate_bps, 8_800_000);
        assert_eq!(changes[0].1.reason, BitrateReason::Headroom);
        assert!(changes.windows(2).all(|w| w[1].0 - w[0].0 == 5));
        assert_eq!(
            c.bitrate(),
            range().max_bps,
            "capped at the preset's maximum"
        );
        assert_eq!(changes.last().unwrap().1.bitrate_bps, range().max_bps);
    }

    #[test]
    fn congestion_drops_at_once_and_holds_the_rise() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        let lossy = path(50_000, 22);
        let ch = c.update(t0, &[CLEAN, lossy], HW).expect("a drop");
        assert_eq!(ch.reason, BitrateReason::Congestion);
        assert_eq!(ch.bitrate_bps, 6_000_000, "the worst viewer sets it: -25%");
        // Heavy loss halves.
        let ch = c.update(t0 + secs(1), &[path(200_000, 22)], HW).unwrap();
        assert_eq!(ch.bitrate_bps, 3_000_000);
        // Never under the minimum.
        let changes = run(&mut c, t0, 2, 5, &[path(200_000, 22)], HW);
        assert!(changes.is_empty(), "already at the minimum: {changes:?}");
        assert_eq!(c.bitrate(), range().min_bps);
        // Clean again: no rise during the hold (10 s from the last congestion).
        let changes = run(&mut c, t0, 7, 30, &[CLEAN], HW);
        assert_eq!(changes[0].0, 16, "hold until 16 s, then a rise");
    }

    #[test]
    fn a_queue_needs_two_high_round_trips_in_a_row_and_drops_a_tenth() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        // 20 ms least seen: up to 50 ms is jitter.
        assert_eq!(c.update(t0, &[path(0, 50)], HW), None);
        // One spike only holds still.
        assert_eq!(c.update(t0 + secs(1), &[path(0, 218)], HW), None);
        assert_eq!(c.update(t0 + secs(2), &[path(0, 22)], HW), None);
        assert_eq!(c.update(t0 + secs(3), &[path(0, 51)], HW), None);
        let ch = c.update(t0 + secs(4), &[path(0, 51)], HW).unwrap();
        assert_eq!(ch.reason, BitrateReason::Congestion);
        assert_eq!(ch.bitrate_bps, 7_200_000, "a tenth off");
        // While the queue lasts, a tenth more each second.
        let ch = c.update(t0 + secs(5), &[path(0, 60)], HW).unwrap();
        assert_eq!(ch.bitrate_bps, 6_480_000);
        // Loss together with a queue: the loss rule.
        let ch = c.update(t0 + secs(6), &[path(50_000, 60)], HW).unwrap();
        assert_eq!(ch.bitrate_bps, 4_860_000);
        // A long path is judged against its own least round trip.
        let mut c = BitrateController::new(range());
        let far = PathSignal {
            loss_ppm: 0,
            rtt: ms(240),
            min_rtt: ms(200),
        };
        assert_eq!(c.update(t0, &[far], HW), None);
    }

    #[test]
    fn a_single_spike_restarts_the_clean_time_but_drops_nothing() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        run(&mut c, t0, 0, 4, &[CLEAN], HW);
        assert_eq!(c.update(t0 + secs(4), &[path(0, 218)], HW), None);
        let changes = run(&mut c, t0, 5, 6, &[CLEAN], HW);
        assert_eq!(changes[0].0, 10, "5 clean seconds again, from 5 s");
        assert_eq!(changes[0].1.reason, BitrateReason::Headroom);
    }

    #[test]
    fn a_little_loss_holds_the_bitrate_still() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        let changes = run(&mut c, t0, 0, 30, &[path(10_000, 22)], HW);
        assert!(changes.is_empty());
        assert_eq!(c.bitrate(), 8_000_000);
        // And it restarts the clean time.
        let mut c = BitrateController::new(range());
        run(&mut c, t0, 0, 4, &[CLEAN], HW);
        assert_eq!(c.update(t0 + secs(4), &[path(10_000, 22)], HW), None);
        let changes = run(&mut c, t0, 5, 6, &[CLEAN], HW);
        assert_eq!(changes[0].0, 10, "5 clean seconds again, from 5 s");
    }

    #[test]
    fn software_encoding_changes_less_often() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        let changes = run(&mut c, t0, 0, 30, &[CLEAN], SW);
        assert_eq!(
            changes.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![10, 20]
        );
        // Drops at most every 3 s.
        let mut c = BitrateController::new(range());
        let changes = run(&mut c, t0, 0, 7, &[path(50_000, 22)], SW);
        assert_eq!(
            changes.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![0, 3, 6]
        );
    }

    #[test]
    fn no_viewers_changes_nothing_and_restarts_the_clean_time() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        run(&mut c, t0, 0, 4, &[CLEAN], HW);
        assert_eq!(c.update(t0 + secs(4), &[], HW), None);
        let changes = run(&mut c, t0, 5, 6, &[CLEAN], HW);
        assert_eq!(changes[0].0, 10);
    }

    #[test]
    fn reports_out_of_range_are_bounded() {
        let t0 = Instant::now();
        let mut c = BitrateController::new(range());
        let absurd = PathSignal {
            loss_ppm: u32::MAX,
            rtt: Duration::MAX,
            min_rtt: Duration::MAX,
        };
        let ch = c.update(t0, &[absurd], HW).unwrap();
        assert_eq!(ch.bitrate_bps, 4_000_000, "treated as 100% loss");
    }
}
