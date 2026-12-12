//! Whether the host's encoder keeps up with the frame rate, and what to
//! lower when it does not.
//!
//! An encoder that needs longer than a frame period for each frame cannot
//! send the target frame rate: the pacer skips the ticks it misses, and the
//! stream stutters. openh264 at 1080p60 and above is the usual case.
//! [`EncoderLoad`] adds up the time the encoder spends per frame over a
//! window of [`LOAD_WINDOW`]; when the average is over [`BUSY_LIMIT`] of the
//! frame period, the host lowers the profile one step ([`lower`]):
//!
//! * the frame rate first, keeping the size: 60 fps to 30 fps, which halves
//!   the encoder's work and keeps text sharp;
//! * at 30 fps, the resolution (Native and 1440p to 1080p, then 720p),
//!   skipping a preset that would not make the picture smaller for this
//!   source. 720p only comes once even 1080p 30 does not keep up;
//! * at 720p 30 (or the smallest size at 30 fps) it stays: the host only
//!   reports that the encoder does not keep up.
//!
//! It never raises the profile again by itself: going back is the host's
//! choice. Each profile change starts a new window, so a step is judged on
//! the new encoder alone.

use std::time::{Duration, Instant};

use v6cast_media::{FrameRate, Preset, Resolution};

use crate::source::output_for;

/// Time over which the encode times are averaged before deciding.
pub const LOAD_WINDOW: Duration = Duration::from_secs(5);

/// Share of the frame period the average encode may take. Above it the
/// frames sent fall under about 90 % of the target rate.
pub const BUSY_LIMIT: f64 = 0.9;

/// A window in which the encoder did not keep up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overload {
    /// Average time the encoder took per frame.
    pub average: Duration,
    /// The frame period of the target rate.
    pub period: Duration,
}

/// Encode times of the current window. See the module docs.
#[derive(Debug, Clone)]
pub struct EncoderLoad {
    period: Duration,
    window: Duration,
    /// Tick time of the window's first frame; `None` before it.
    start: Option<Instant>,
    busy: Duration,
    frames: u32,
}

impl EncoderLoad {
    pub fn new(rate: FrameRate) -> Self {
        Self::with_window(rate, LOAD_WINDOW)
    }

    pub fn with_window(rate: FrameRate, window: Duration) -> Self {
        Self {
            period: period_of(rate),
            window,
            start: None,
            busy: Duration::ZERO,
            frames: 0,
        }
    }

    /// Starts over for a new profile.
    pub fn restart(&mut self, rate: FrameRate) {
        *self = Self::with_window(rate, self.window);
    }

    /// Records a frame ticked at `at` that the encoder took `took` for.
    /// Returns the overload at the end of a window in which the encoder
    /// did not keep up.
    pub fn record(&mut self, at: Instant, took: Duration) -> Option<Overload> {
        let start = *self.start.get_or_insert(at);
        self.busy += took;
        self.frames += 1;
        if at.saturating_duration_since(start) < self.window {
            return None;
        }
        let average = self.busy / self.frames;
        self.start = None;
        self.busy = Duration::ZERO;
        self.frames = 0;
        (average.as_secs_f64() > self.period.as_secs_f64() * BUSY_LIMIT).then_some(Overload {
            average,
            period: self.period,
        })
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

    /// Records `seconds` of frames at 60 fps, each taking `took`; returns
    /// the overloads.
    fn run(load: &mut EncoderLoad, start: Instant, seconds: u32, took: Duration) -> Vec<Overload> {
        (0..seconds * 60)
            .filter_map(|i| load.record(start + period_of(FrameRate::Fps60) * i, took))
            .collect()
    }

    #[test]
    fn an_encoder_within_the_period_is_fine() {
        let mut load = EncoderLoad::new(FrameRate::Fps60);
        // 14 ms of 16.7: 84 %.
        assert!(run(&mut load, Instant::now(), 20, Duration::from_millis(14)).is_empty());
    }

    #[test]
    fn an_encoder_over_the_limit_is_reported_once_a_window() {
        let mut load = EncoderLoad::new(FrameRate::Fps60);
        // 16 ms of 16.7: 96 %, over the 90 % limit.
        let over = run(&mut load, Instant::now(), 12, Duration::from_millis(16));
        assert_eq!(over.len(), 2, "{over:?}");
        assert_eq!(over[0].average, Duration::from_millis(16));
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
                load.record(start + period * i, took)
            })
            .collect();
        assert!(over.is_empty(), "{over:?}");
    }

    #[test]
    fn a_restart_drops_the_window_so_far() {
        let mut load = EncoderLoad::new(FrameRate::Fps60);
        let start = Instant::now();
        let slow = Duration::from_millis(28);
        assert!(run(&mut load, start, 4, slow).is_empty());
        load.restart(FrameRate::Fps30);
        // A whole new window, at 30 fps: 28 ms of 33.3 ms is 84 %.
        let later = start + Duration::from_secs(4);
        let over: Vec<_> = (0..300u32)
            .filter_map(|i| load.record(later + period_of(FrameRate::Fps30) * i, slow))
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
}
