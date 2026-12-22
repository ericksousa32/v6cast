//! Whether the host's encoder keeps up with the frame rate: what to lower
//! when it does not, and when to raise it again once it has room.
//!
//! An encoder that needs longer than a frame period for each frame cannot
//! send the target frame rate: the pacer skips the ticks it misses, and the
//! stream stutters. openh264 at 1080p60 and above is the usual case, and
//! either kind of encoder next to a game that keeps the processor or the GPU
//! busy. [`EncoderLoad`] adds up the time the encoder spends per frame over
//! windows of [`LOAD_WINDOW`], and the host lowers the profile one step
//! ([`lower`]) when they show an overload that lasts:
//!
//! * the frame rate first, keeping the size: 60 fps to 30 fps, which halves
//!   the encoder's work and keeps text sharp;
//! * at 30 fps, the resolution (Native and 1440p to 1080p, then 720p),
//!   skipping a preset that would not make the picture smaller for this
//!   source. 720p only comes once even 1080p 30 does not keep up;
//! * at 720p 30 (or the smallest size at 30 fps) it stays: the host only
//!   reports that the encoder does not keep up.
//!
//! Each profile change starts a new window and forgets the earlier ones, so
//! a step is judged on the new encoder alone.
//!
//! # When it is an overload
//!
//! The worse the encoder falls behind, the fewer windows it takes, out of
//! the last [`LOAD_HISTORY`] ([`RATE_LIMITS`] at 60 fps, [`SIZE_LIMITS`] at
//! 30 fps). Lowering at the first window a little over would cost more than
//! it saves:
//!
//! * a late frame is sent as soon as the encoder is free, so an encoder a
//!   little over the period loses few frames (57 of 60 fps at 104 %);
//! * up to twice the period, the gap between two frames sent at 60 fps is
//!   two ticks at most, never longer than at 30 fps. Only above that is
//!   30 fps smoother at every moment, so only that lowers it at once;
//! * a game has short peaks (a loading screen, an explosion) that are over
//!   before a lower profile helps, and each step down lasts a minute or more;
//! * but an encoder that stays over the period keeps a core or the GPU's
//!   encoder busy all the time, which the game needs too: 20 s of it in the
//!   last 30 lower the profile even when the loss is small;
//! * at 30 fps there is less to lose, so the limits are lower.
//!
//! # Going back up
//!
//! The profile the host chose is the ceiling. [`Recovery`] keeps the steps
//! lowered from it and takes them back one at a time, last first, once the
//! encoder has room for the step above. Whether it has is predicted from
//! the frames encoded at the step below ([`Window::predict`]):
//!
//! * only frames with something new on screen count: repeats of a still
//!   screen say nothing about the next burst of motion. A window with a new
//!   frame on fewer than [`MIN_NEW_SHARE`] of its ticks counts neither way;
//! * a frame one step up is predicted to take its time now times the ratio
//!   of the pixels: a size step scales it, a rate step keeps it, against
//!   the shorter period;
//! * a rate step needs the prediction within [`RATE_RAISE_LIMIT`] of the
//!   target's frame period, a size step within [`SIZE_RAISE_LIMIT`]: on
//!   openh264 the time per frame follows the pixels less closely than the
//!   rate (measured: within 13 % for a rate step, up to 45 % over for a
//!   size step);
//! * at most [`OVERRUN_LIMIT`] of the new frames may be predicted over the
//!   target's period: content whose keyframes cost several times its other
//!   frames (a fast game) skips ticks with an average that fits;
//! * [`RAISE_WINDOWS`] windows in a row must show room, and [`FIRST_WAIT`]
//!   must have passed since the last change.
//!
//! A raise lowered again within [`FAILED_RAISE_WINDOW`] failed: the wait
//! before the next raise to that profile is multiplied by [`WAIT_FACTOR`],
//! up to [`LONGEST_WAIT`], so a load that comes and goes (a periodic
//! background job) does not move the profile up and down all session. A
//! profile the host chooses is a new ceiling, and recovery starts over.
//!
//! The values come from a simulation of sessions, both ways, on openh264
//! encode times measured alone and next to a game-like load on half to all
//! of the cores (six kinds of content, three sizes, both rates, slower and
//! faster processors), and on a model of a hardware encoder that waits for a
//! busy GPU: steady play, matches with menus and loading screens, bursts, a
//! heavy program for a few minutes, a background job that comes and goes.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use v6cast_media::{FrameRate, Preset, Resolution};

use crate::source::output_for;

/// Time over which the encode times are averaged before deciding.
pub const LOAD_WINDOW: Duration = Duration::from_secs(5);

/// Windows remembered to tell a load that lasts from a peak: 30 s.
pub const LOAD_HISTORY: usize = 6;

/// How far behind, and how often, is an overload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoadLimit {
    /// Share of the frame period the average encode of a window may take.
    pub share: f64,
    /// Windows over it, of the last [`LOAD_HISTORY`], that make an overload.
    pub windows: usize,
}

/// What lowers 60 fps to 30 fps. Under twice the period the stream still
/// has more frames than at 30 fps, and no longer gaps.
pub const RATE_LIMITS: [LoadLimit; 3] = [
    LoadLimit {
        share: 2.0,
        windows: 1,
    },
    LoadLimit {
        share: 1.5,
        windows: 2,
    },
    LoadLimit {
        share: 1.05,
        windows: 4,
    },
];

/// What lowers the size at 30 fps: 1.5 is 20 fps sent, 1.2 is 25 fps.
pub const SIZE_LIMITS: [LoadLimit; 3] = [
    LoadLimit {
        share: 1.5,
        windows: 1,
    },
    LoadLimit {
        share: 1.2,
        windows: 2,
    },
    LoadLimit {
        share: 1.05,
        windows: 4,
    },
];

/// Windows in a row that must show room before a raise: 20 s.
pub const RAISE_WINDOWS: u32 = 4;

/// Share of the target's frame period a frame may be predicted to take for
/// a raise of the frame rate (same size).
pub const RATE_RAISE_LIMIT: f64 = 0.75;

/// Share of the frame period a frame may be predicted to take for a raise
/// of the size, which is predicted less closely.
pub const SIZE_RAISE_LIMIT: f64 = 0.6;

/// Share of the new frames that may be predicted over the target's period.
pub const OVERRUN_LIMIT: f64 = 0.1;

/// Least share of a window's ticks with a new frame for it to count.
pub const MIN_NEW_SHARE: f64 = 0.2;

/// Least time from a profile change to a raise.
pub const FIRST_WAIT: Duration = Duration::from_secs(60);

/// A raise lowered again within this failed.
pub const FAILED_RAISE_WINDOW: Duration = Duration::from_secs(180);

/// The wait before a raise to a profile grows this many times each time a
/// raise to it fails.
pub const WAIT_FACTOR: u32 = 4;

/// Longest wait before a raise.
pub const LONGEST_WAIT: Duration = Duration::from_secs(600);

/// An encoder that does not keep up, as its last window shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overload {
    /// Average time the encoder took per frame.
    pub average: Duration,
    /// The frame period of the target rate.
    pub period: Duration,
}

/// What a window of encodes showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// Average time the encoder took per frame, repeats included.
    pub average: Duration,
    /// The frame period of the rate the window ran at.
    pub period: Duration,
    /// Ticks of the cadence the window spans, the skipped ones included.
    pub ticks: u32,
    /// Time each frame with something new on screen took.
    pub new_frames: Vec<Duration>,
    /// It is over a limit, with enough of the windows before it.
    pub overloaded: bool,
}

/// A step up from the current profile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Step {
    /// The frame period of the profile above.
    pub period: Duration,
    /// Its pixels per frame over the current ones.
    pub scale: f64,
}

impl Step {
    /// From frames of `current` size to `to`, for a capture of `source`.
    /// `None` when the size of `to` is unknown.
    pub fn new(current: Resolution, to: (Preset, FrameRate), source: Resolution) -> Option<Self> {
        let target = output_for(to.0).for_source(source).ok()?;
        let pixels = |r: Resolution| f64::from(r.width) * f64::from(r.height);
        let now = pixels(current);
        (now > 0.0).then(|| Self {
            period: period_of(to.1),
            scale: pixels(target) / now,
        })
    }
}

/// How a step up would fit, predicted from a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prediction {
    /// Average time of the window's new frames.
    pub average: Duration,
    /// What a frame would take one step up.
    pub predicted: Duration,
    /// The frame period one step up.
    pub period: Duration,
    /// Within the step's limit, with few frames over the period.
    pub fits: bool,
}

impl Window {
    /// The overload, when the encoder does not keep up. See the module docs.
    pub fn overload(&self) -> Option<Overload> {
        self.overloaded.then_some(Overload {
            average: self.average,
            period: self.period,
        })
    }

    /// How `step` would fit, from the new frames; `None` when too few were
    /// new to tell. See the module docs.
    pub fn predict(&self, step: Step) -> Option<Prediction> {
        let new = self.new_frames.len();
        if new == 0 || (new as f64) < MIN_NEW_SHARE * f64::from(self.ticks) {
            return None;
        }
        let total: Duration = self.new_frames.iter().sum();
        let average = total.div_f64(new as f64);
        let predicted = average.mul_f64(step.scale);
        let period = step.period.as_secs_f64();
        let limit = if step.scale > 1.0 {
            SIZE_RAISE_LIMIT
        } else {
            RATE_RAISE_LIMIT
        };
        let over = self
            .new_frames
            .iter()
            .filter(|took| took.as_secs_f64() * step.scale > period)
            .count();
        Some(Prediction {
            average,
            predicted,
            period: step.period,
            fits: predicted.as_secs_f64() <= period * limit
                && over as f64 <= OVERRUN_LIMIT * new as f64,
        })
    }
}

/// Encode times of the current window, and how the last ones went. See the
/// module docs.
#[derive(Debug, Clone)]
pub struct EncoderLoad {
    period: Duration,
    window: Duration,
    limits: [LoadLimit; 3],
    /// Share of the period the average encode took in each of the last
    /// [`LOAD_HISTORY`] windows, the latest last.
    history: VecDeque<f64>,
    /// Tick time of the window's first frame; `None` before it.
    start: Option<Instant>,
    busy: Duration,
    frames: u32,
    new_frames: Vec<Duration>,
}

impl EncoderLoad {
    pub fn new(rate: FrameRate) -> Self {
        Self::with_window(rate, LOAD_WINDOW)
    }

    pub fn with_window(rate: FrameRate, window: Duration) -> Self {
        Self {
            period: period_of(rate),
            window,
            limits: match rate {
                FrameRate::Fps60 => RATE_LIMITS,
                FrameRate::Fps30 => SIZE_LIMITS,
            },
            history: VecDeque::with_capacity(LOAD_HISTORY),
            start: None,
            busy: Duration::ZERO,
            frames: 0,
            new_frames: Vec::new(),
        }
    }

    /// Starts over for a new profile.
    pub fn restart(&mut self, rate: FrameRate) {
        *self = Self::with_window(rate, self.window);
    }

    /// Records a frame ticked at `at` that the encoder took `took` for;
    /// `repeated` when nothing was new on screen. Returns the window when it
    /// ends.
    pub fn record(&mut self, at: Instant, took: Duration, repeated: bool) -> Option<Window> {
        let start = *self.start.get_or_insert(at);
        self.busy += took;
        self.frames += 1;
        if !repeated {
            self.new_frames.push(took);
        }
        let span = at.saturating_duration_since(start);
        if span < self.window {
            return None;
        }
        let ticks = (span.as_secs_f64() / self.period.as_secs_f64()).round() as u32 + 1;
        let kept = self.new_frames.len();
        let average = self.busy / self.frames;
        let window = Window {
            average,
            period: self.period,
            ticks,
            new_frames: std::mem::replace(&mut self.new_frames, Vec::with_capacity(kept)),
            overloaded: self.is_overload(average),
        };
        self.start = None;
        self.busy = Duration::ZERO;
        self.frames = 0;
        Some(window)
    }

    /// Remembers a window whose frames took `average`; whether it is over a
    /// limit that enough of the last windows were over too.
    fn is_overload(&mut self, average: Duration) -> bool {
        let share = average.as_secs_f64() / self.period.as_secs_f64();
        if self.history.len() == LOAD_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(share);
        self.limits.iter().any(|limit| {
            share > limit.share
                && self.history.iter().filter(|&&s| s > limit.share).count() >= limit.windows
        })
    }
}

/// The way back up to the host's profile. See the module docs.
#[derive(Debug, Clone, Default)]
pub struct Recovery {
    /// Profiles lowered from, the latest last.
    lowered_from: Vec<(Preset, FrameRate)>,
    /// Wait before a raise to a profile, once a raise to it failed.
    waits: HashMap<(Preset, FrameRate), Duration>,
    /// When the profile last changed by itself.
    changed_at: Option<Instant>,
    /// Windows in a row with room for the next step.
    streak: u32,
    /// The last raise and when, to tell one that failed.
    last_raise: Option<((Preset, FrameRate), Instant)>,
}

impl Recovery {
    pub fn new() -> Self {
        Self::default()
    }

    /// The profile the next raise goes to; `None` at the ceiling.
    pub fn target(&self) -> Option<(Preset, FrameRate)> {
        self.lowered_from.last().copied()
    }

    /// Wait from the last change before a raise to `to`.
    pub fn wait_for(&self, to: (Preset, FrameRate)) -> Duration {
        self.waits.get(&to).copied().unwrap_or(FIRST_WAIT)
    }

    /// The profile went down from `from` at `at`. Returns whether that
    /// undid a raise to `from`, whose next raise then waits longer.
    pub fn lowered(&mut self, from: (Preset, FrameRate), at: Instant) -> bool {
        let failed = self.last_raise.take().is_some_and(|(to, when)| {
            to == from && at.saturating_duration_since(when) < FAILED_RAISE_WINDOW
        });
        if failed {
            let wait = self.wait_for(from).saturating_mul(WAIT_FACTOR);
            self.waits.insert(from, wait.min(LONGEST_WAIT));
        }
        self.lowered_from.push(from);
        self.changed_at = Some(at);
        self.streak = 0;
        failed
    }

    /// A window in which the encoder did not keep up: no room.
    pub fn overloaded(&mut self) {
        self.streak = 0;
    }

    /// Takes a window that ended at `at`, with its prediction for the step
    /// to [`Recovery::target`] (`None`: too few new frames to tell).
    /// Returns the profile to raise to, once it is time.
    pub fn judge(
        &mut self,
        prediction: Option<Prediction>,
        at: Instant,
    ) -> Option<(Preset, FrameRate)> {
        let target = self.target()?;
        let prediction = prediction?;
        if !prediction.fits {
            self.streak = 0;
            return None;
        }
        self.streak += 1;
        let since = self
            .changed_at
            .map_or(Duration::MAX, |c| at.saturating_duration_since(c));
        (self.streak >= RAISE_WINDOWS && since >= self.wait_for(target)).then_some(target)
    }

    /// The profile went back up to `to` at `at`.
    pub fn raised(&mut self, to: (Preset, FrameRate), at: Instant) {
        if self.target() == Some(to) {
            self.lowered_from.pop();
        }
        self.last_raise = Some((to, at));
        self.changed_at = Some(at);
        self.streak = 0;
    }
}

/// The frame period of `rate`.
pub fn period_of(rate: FrameRate) -> Duration {
    Duration::from_secs(1) / u32::from(rate.fps())
}

/// The next profile down from `preset` at `rate` for a stream of `current`
/// pixels captured from `source`: 30 fps first, then a smaller size.
/// `None` when nothing is left to lower.
pub fn lower(
    preset: Preset,
    rate: FrameRate,
    source: Resolution,
    current: Resolution,
) -> Option<(Preset, FrameRate)> {
    if rate == FrameRate::Fps60 {
        return Some((preset, FrameRate::Fps30));
    }
    let pixels = |r: Resolution| u64::from(r.width) * u64::from(r.height);
    [Preset::P1440, Preset::P1080, Preset::P720]
        .into_iter()
        .find(|&p| {
            output_for(p)
                .for_source(source)
                .is_ok_and(|size| pixels(size) < pixels(current))
        })
        .map(|p| (p, FrameRate::Fps30))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(width: u32, height: u32) -> Resolution {
        Resolution::new(width, height)
    }

    /// Records `seconds` of new frames at 60 fps, each taking `took`;
    /// returns the overloads.
    fn run(load: &mut EncoderLoad, start: Instant, seconds: u32, took: Duration) -> Vec<Overload> {
        (0..seconds * 60)
            .filter_map(|i| {
                load.record(start + period_of(FrameRate::Fps60) * i, took, false)
                    .and_then(|w| w.overload())
            })
            .collect()
    }

    /// Feeds a window for each share of the frame period in `shares`;
    /// returns the windows (from 1) that were an overload.
    fn overloaded_at(rate: FrameRate, shares: &[f64]) -> Vec<usize> {
        let mut load = EncoderLoad::new(rate);
        let period = period_of(rate);
        let mut at = Instant::now();
        let mut found = Vec::new();
        for (n, share) in shares.iter().enumerate() {
            loop {
                let window = load.record(at, period.mul_f64(*share), false);
                at += period;
                if let Some(window) = window {
                    if window.overload().is_some() {
                        found.push(n + 1);
                    }
                    break;
                }
            }
        }
        found
    }

    #[test]
    fn an_encoder_at_its_period_is_fine() {
        for rate in [FrameRate::Fps60, FrameRate::Fps30] {
            for share in [0.84, 0.96, 1.04] {
                assert!(
                    overloaded_at(rate, &[share; 40]).is_empty(),
                    "{share} {rate:?}"
                );
            }
        }
    }

    #[test]
    fn the_worse_the_overload_the_sooner_it_counts() {
        let first = |rate, share| overloaded_at(rate, &[share; 8])[0];
        // 60 fps: 20 s a little over, 10 s at 1.6, at once over twice.
        assert_eq!(first(FrameRate::Fps60, 1.1), 4);
        assert_eq!(first(FrameRate::Fps60, 1.4), 4);
        assert_eq!(first(FrameRate::Fps60, 1.6), 2);
        assert_eq!(first(FrameRate::Fps60, 2.1), 1);
        // 30 fps has less to lose.
        assert_eq!(first(FrameRate::Fps30, 1.1), 4);
        assert_eq!(first(FrameRate::Fps30, 1.3), 2);
        assert_eq!(first(FrameRate::Fps30, 1.6), 1);
    }

    #[test]
    fn a_peak_alone_is_not_an_overload() {
        // A loading screen now and then, over five seconds each.
        let peaks = [0.7, 1.8, 0.7, 0.7, 0.7, 0.7, 0.7, 1.8, 0.7, 0.7];
        assert!(overloaded_at(FrameRate::Fps60, &peaks).is_empty());
        // Two of them within 30 s are.
        let close = [0.7, 1.8, 0.7, 0.7, 0.7, 0.7, 1.8, 0.7];
        assert_eq!(overloaded_at(FrameRate::Fps60, &close), vec![7]);
    }

    #[test]
    fn a_game_that_is_heavy_on_and_off_counts_over_30_s() {
        // Action and calm in turn never make four windows in a row, but do
        // make four of six.
        let game = [1.2, 1.2, 0.8, 1.2, 0.8, 1.2, 0.8];
        assert_eq!(overloaded_at(FrameRate::Fps60, &game), vec![6]);
        // Half of the time over is not enough.
        let half = [1.2, 0.8].repeat(10);
        assert!(overloaded_at(FrameRate::Fps60, &half).is_empty());
        // A calm window is never the one that counts.
        let after = [1.1, 1.1, 1.1, 0.7, 0.7];
        assert!(overloaded_at(FrameRate::Fps60, &after).is_empty());
    }

    #[test]
    fn an_overload_carries_the_average_and_the_period() {
        let mut load = EncoderLoad::new(FrameRate::Fps60);
        // 40 ms of 16.7, once a window.
        let over = run(&mut load, Instant::now(), 12, Duration::from_millis(40));
        assert_eq!(over.len(), 2, "{over:?}");
        assert_eq!(over[0].average, Duration::from_millis(40));
        assert_eq!(over[0].period, period_of(FrameRate::Fps60));
    }

    #[test]
    fn a_short_burst_is_averaged_out() {
        let mut load = EncoderLoad::new(FrameRate::Fps60);
        let start = Instant::now();
        let period = period_of(FrameRate::Fps60);
        // Half a second of 40 ms encodes (a burst of motion on openh264) in
        // five seconds of 5 ms ones: 8.5 ms on average.
        let over: Vec<_> = (0..600u32)
            .filter_map(|i| {
                let took = Duration::from_millis(if i < 30 { 40 } else { 5 });
                load.record(start + period * i, took, false)
                    .and_then(|w| w.overload())
            })
            .collect();
        assert!(over.is_empty(), "{over:?}");
    }

    #[test]
    fn a_restart_drops_the_windows_so_far() {
        let mut load = EncoderLoad::new(FrameRate::Fps60);
        let start = Instant::now();
        // One window at 1.7 times the period, and most of a second one.
        let slow = Duration::from_millis(28);
        assert!(run(&mut load, start, 9, slow).is_empty());
        assert_eq!(load.history.len(), 1);
        load.restart(FrameRate::Fps30);
        assert!(load.history.is_empty());
        // Whole new windows, at 30 fps: 28 ms of 33.3 ms is 84 %.
        let later = start + Duration::from_secs(9);
        let over: Vec<_> = (0..300u32)
            .filter_map(|i| {
                load.record(later + period_of(FrameRate::Fps30) * i, slow, false)
                    .and_then(|w| w.overload())
            })
            .collect();
        assert!(over.is_empty(), "{over:?}");
    }

    #[test]
    fn the_rate_goes_down_first_then_the_size() {
        let screen = r(1920, 1080);
        assert_eq!(
            lower(Preset::P1080, FrameRate::Fps60, screen, r(1920, 1080)),
            Some((Preset::P1080, FrameRate::Fps30))
        );
        // 720p only once even 1080p at 30 fps does not keep up.
        assert_eq!(
            lower(Preset::P1080, FrameRate::Fps30, screen, r(1920, 1080)),
            Some((Preset::P720, FrameRate::Fps30))
        );
        assert_eq!(
            lower(Preset::P720, FrameRate::Fps30, screen, r(1280, 720)),
            None
        );
        // 720p at 60 fps goes to 30 fps, and stays there.
        assert_eq!(
            lower(Preset::P720, FrameRate::Fps60, screen, r(1280, 720)),
            Some((Preset::P720, FrameRate::Fps30))
        );
    }

    #[test]
    fn a_large_picture_comes_down_to_1080p_before_720p() {
        let screen = r(2560, 1440);
        assert_eq!(
            lower(Preset::Native, FrameRate::Fps60, screen, screen),
            Some((Preset::Native, FrameRate::Fps30))
        );
        assert_eq!(
            lower(Preset::Native, FrameRate::Fps30, screen, screen),
            Some((Preset::P1080, FrameRate::Fps30))
        );
    }

    #[test]
    fn a_preset_that_would_not_shrink_the_picture_is_skipped() {
        // Native on a 4K screen is 2560x1440, as 1440p: 1080p is next.
        assert_eq!(
            lower(
                Preset::Native,
                FrameRate::Fps30,
                r(3840, 2160),
                r(2560, 1440)
            ),
            Some((Preset::P1080, FrameRate::Fps30))
        );
        // A small window already under 720p: only the rate is left.
        assert_eq!(
            lower(Preset::P1080, FrameRate::Fps60, r(1000, 600), r(1000, 600)),
            Some((Preset::P1080, FrameRate::Fps30))
        );
        assert_eq!(
            lower(Preset::P1080, FrameRate::Fps30, r(1000, 600), r(1000, 600)),
            None
        );
    }

    const P30: Duration = Duration::from_nanos(33_333_333);

    /// A window of 5 s at 30 fps whose new frames took `new`.
    fn window_of(new: Vec<Duration>) -> Window {
        Window {
            average: Duration::from_millis(10),
            period: P30,
            ticks: 151,
            new_frames: new,
            overloaded: false,
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_window_counts_its_ticks_and_its_new_frames() {
        let mut load = EncoderLoad::new(FrameRate::Fps30);
        let start = Instant::now();
        // A new frame every other tick, the others repeats. The tick at 5 s
        // and after ends the window: the 152nd.
        let windows: Vec<Window> = (0..=151u32)
            .filter_map(|i| load.record(start + P30 * i, ms(10 + u64::from(i % 2)), i % 2 == 1))
            .collect();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].ticks, 152);
        assert_eq!(windows[0].new_frames.len(), 76);
        assert!(windows[0].new_frames.iter().all(|&t| t == ms(10)));
        // Ticks the pacer skipped (a slow encode) count as ticks.
        let mut load = EncoderLoad::new(FrameRate::Fps60);
        let p60 = period_of(FrameRate::Fps60);
        let windows: Vec<Window> = (0..=151u32)
            .filter_map(|i| load.record(start + p60 * (2 * i), ms(20), false))
            .collect();
        assert_eq!(windows.len(), 1);
        assert_eq!((windows[0].ticks, windows[0].new_frames.len()), (303, 152));
    }

    #[test]
    fn a_rate_step_fits_within_three_quarters_of_the_period() {
        let screen = r(1920, 1080);
        let step = Step::new(screen, (Preset::P1080, FrameRate::Fps60), screen).unwrap();
        assert_eq!(step.scale, 1.0);
        // 12 ms of 16.7: 72 %.
        let fit = window_of(vec![ms(12); 150]).predict(step).unwrap();
        assert!(fit.fits, "{fit:?}");
        assert_eq!((fit.average, fit.predicted), (ms(12), ms(12)));
        assert_eq!(fit.period, period_of(FrameRate::Fps60));
        // 13 ms: 78 %.
        assert!(!window_of(vec![ms(13); 150]).predict(step).unwrap().fits);
    }

    #[test]
    fn a_size_step_scales_by_the_pixels_and_needs_more_room() {
        let screen = r(2560, 1440);
        let step = Step::new(r(1920, 1080), (Preset::P1440, FrameRate::Fps30), screen).unwrap();
        assert!((step.scale - 16.0 / 9.0).abs() < 1e-9, "{step:?}");
        // 11 ms at 1080p is 19.6 ms at 1440p: 59 % of 33.3 ms.
        let fit = window_of(vec![ms(11); 150]).predict(step).unwrap();
        assert!(fit.fits, "{fit:?}");
        assert!(fit.predicted > ms(19) && fit.predicted < ms(20));
        // 12 ms is 21.3 ms: 64 %, over the 60 % of a size step.
        assert!(!window_of(vec![ms(12); 150]).predict(step).unwrap().fits);
    }

    #[test]
    fn frames_that_would_overrun_the_period_hold_a_raise_back() {
        let screen = r(1920, 1080);
        let step = Step::new(screen, (Preset::P1080, FrameRate::Fps60), screen).unwrap();
        // Keyframes of 30 ms among 5 ms frames: 8.75 ms on average would fit,
        // but 15 % of the frames would miss their tick at 60 fps.
        let mut frames = vec![ms(5); 85];
        frames.extend(vec![ms(30); 15]);
        let fit = window_of(frames).predict(step).unwrap();
        assert!(fit.predicted < ms(9) && !fit.fits, "{fit:?}");
        // 8 % of them is fine.
        let mut frames = vec![ms(5); 92];
        frames.extend(vec![ms(30); 8]);
        assert!(window_of(frames).predict(step).unwrap().fits);
    }

    #[test]
    fn a_window_with_few_new_frames_tells_nothing() {
        let screen = r(1920, 1080);
        let step = Step::new(screen, (Preset::P1080, FrameRate::Fps60), screen).unwrap();
        // 29 new frames in 151 ticks: under 20 %.
        assert_eq!(window_of(vec![ms(5); 29]).predict(step), None);
        assert!(window_of(vec![ms(5); 31]).predict(step).is_some());
        assert_eq!(window_of(Vec::new()).predict(step), None);
    }

    fn prediction(fits: bool) -> Option<Prediction> {
        Some(Prediction {
            average: ms(10),
            predicted: ms(10),
            period: period_of(FrameRate::Fps60),
            fits,
        })
    }

    /// Judges a window every 5 s from `from` (exclusive) to `to`
    /// (inclusive) seconds after `start`; returns the first raise and when.
    fn judge_until(
        recovery: &mut Recovery,
        start: Instant,
        from: u64,
        to: u64,
        fits: bool,
    ) -> Option<(u64, (Preset, FrameRate))> {
        (from / 5 + 1..=to / 5).find_map(|n| {
            let at = start + Duration::from_secs(n * 5);
            recovery.judge(prediction(fits), at).map(|p| (n * 5, p))
        })
    }

    const UP: (Preset, FrameRate) = (Preset::P1440, FrameRate::Fps60);
    const MID: (Preset, FrameRate) = (Preset::P1440, FrameRate::Fps30);

    #[test]
    fn steps_come_back_last_first_after_four_windows_and_a_minute() {
        let start = Instant::now();
        let mut recovery = Recovery::new();
        assert_eq!(recovery.target(), None, "at the ceiling");
        assert!(!recovery.lowered(UP, start));
        assert!(!recovery.lowered(MID, start + Duration::from_secs(10)));
        assert_eq!(recovery.target(), Some(MID));
        // Room from 10 s on: four windows by 30 s, but a minute since the
        // last change only at 70 s.
        assert_eq!(
            judge_until(&mut recovery, start, 10, 70, true),
            Some((70, MID))
        );
        recovery.raised(MID, start + Duration::from_secs(70));
        assert_eq!(recovery.target(), Some(UP));
        assert_eq!(
            judge_until(&mut recovery, start, 70, 130, true),
            Some((130, UP))
        );
        recovery.raised(UP, start + Duration::from_secs(130));
        assert_eq!(recovery.target(), None);
        assert_eq!(judge_until(&mut recovery, start, 130, 400, true), None);
    }

    #[test]
    fn a_window_without_room_starts_the_count_again() {
        let start = Instant::now();
        let lowered = || {
            let mut recovery = Recovery::new();
            recovery.lowered(UP, start);
            assert_eq!(judge_until(&mut recovery, start, 0, 55, true), None);
            recovery
        };
        assert_eq!(
            judge_until(&mut lowered(), start, 55, 60, true),
            Some((60, UP))
        );
        // No room at 60 s: four more windows, to 80 s.
        let mut recovery = lowered();
        assert_eq!(judge_until(&mut recovery, start, 55, 60, false), None);
        assert_eq!(
            judge_until(&mut recovery, start, 60, 100, true),
            Some((80, UP))
        );
        // An overload does the same.
        let mut recovery = lowered();
        recovery.overloaded();
        assert_eq!(
            judge_until(&mut recovery, start, 55, 100, true),
            Some((75, UP))
        );
        // A window that tells nothing does not count, either way.
        let mut recovery = lowered();
        assert_eq!(recovery.judge(None, start + Duration::from_secs(60)), None);
        assert_eq!(
            judge_until(&mut recovery, start, 60, 65, true),
            Some((65, UP))
        );
    }

    #[test]
    fn a_raise_undone_soon_waits_four_times_longer_up_to_ten_minutes() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut recovery = Recovery::new();
        recovery.lowered(UP, at(0));
        assert_eq!(
            judge_until(&mut recovery, start, 0, 60, true),
            Some((60, UP))
        );
        recovery.raised(UP, at(60));
        // Lowered again 2 minutes later: failed, 4 minutes to the next try.
        assert!(recovery.lowered(UP, at(180)));
        assert_eq!(recovery.wait_for(UP), Duration::from_secs(240));
        assert_eq!(judge_until(&mut recovery, start, 180, 415, true), None);
        assert_eq!(
            judge_until(&mut recovery, start, 415, 420, true),
            Some((420, UP))
        );
        recovery.raised(UP, at(420));
        assert!(recovery.lowered(UP, at(430)));
        assert_eq!(recovery.wait_for(UP), LONGEST_WAIT);
        assert_eq!(judge_until(&mut recovery, start, 430, 1025, true), None);
        assert_eq!(
            judge_until(&mut recovery, start, 1025, 1030, true),
            Some((1030, UP))
        );
        recovery.raised(UP, at(1030));
        // Lowered over 3 minutes after the raise: a new load, not a failure.
        assert!(!recovery.lowered(UP, at(1030 + 180)));
        assert_eq!(recovery.wait_for(UP), LONGEST_WAIT);
        // Other profiles keep the first wait.
        assert_eq!(recovery.wait_for(MID), FIRST_WAIT);
    }
}
