//! Where the host's video comes from.
//!
//! A [`VideoSource`] hands over captured frames without waiting: the host's
//! pacing thread polls it at every tick and keeps the newest frame. Two
//! sources exist:
//!
//! * [`ScreenCapture`], the capture of `v6cast-media` (portal + PipeWire on
//!   Linux, Desktop Duplication or Windows Graphics Capture on Windows);
//! * [`SyntheticSource`], a scripted source for tests and demos. It follows
//!   a [`ManualClock`](crate::ManualClock) or the system clock and behaves
//!   like a compositor: a moving picture sends frames at its own rate, a
//!   still one sends a single frame when it appears (damage) and then
//!   nothing.
//!
//! Some capture errors concern one buffer only (an empty or zero-size
//! PipeWire buffer, a frame that cannot be scaled); [`is_transient`] tells
//! them apart from errors that end the capture.

use std::time::{Duration, Instant};

use v6cast_media::capture::{CaptureError, CapturedFrame, MediaEpoch, OutputSize, ScreenCapture};
use v6cast_media::{Alignment, FrameRate, Preset, Resolution, YuvFrame};

use crate::clock::SharedClock;

/// A source of captured video frames.
pub trait VideoSource: Send {
    /// The newest frame captured since the last call, or `Ok(None)` when
    /// there is none. Never waits. An error for one buffer (see
    /// [`is_transient`]) is followed by more frames.
    fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError>;

    /// Size the following frames are scaled to (a preset change).
    fn set_output(&mut self, output: OutputSize);

    /// The stream's frame rate: a source that sends more frames than that
    /// may stop converting the ones the pacer would drop. The default does
    /// nothing.
    fn set_frame_rate(&mut self, _rate: FrameRate) {}
}

/// True for capture errors that concern one buffer, after which the capture
/// goes on: skip the buffer. False for errors that end the capture.
pub fn is_transient(error: &CaptureError) -> bool {
    matches!(
        error,
        CaptureError::BadFrame(_)
            | CaptureError::Frame(_)
            | CaptureError::Scale(_)
            | CaptureError::Timeout
    )
}

/// The capture output size for a preset: the preset's box, or the capture
/// size up to the 2.5K ceiling for `Native`, with even sides.
pub fn output_for(preset: Preset) -> OutputSize {
    match preset {
        Preset::Native => OutputSize::Native(Alignment::Two),
        other => OutputSize::Preset(other, Alignment::Two),
    }
}

impl VideoSource for ScreenCapture {
    fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
        match self.recv_timeout(Duration::ZERO) {
            Ok(frame) => Ok(Some(frame)),
            Err(CaptureError::Timeout) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn set_output(&mut self, output: OutputSize) {
        ScreenCapture::set_output(self, output);
    }

    fn set_frame_rate(&mut self, rate: FrameRate) {
        self.set_max_rate(Some(rate));
    }
}

/// What the synthetic screen does during a [`Segment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    /// The picture changes `fps` times per second; each change is a frame.
    Moving { fps: u32 },
    /// One frame when the segment starts, then nothing (a still window).
    Still,
    /// Every capture at `fps` is an empty buffer (`CaptureError::BadFrame`).
    EmptyBuffers { fps: u32 },
}

/// A stretch of the synthetic screen's script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    /// How long it lasts; the last segment lasts forever.
    pub duration: Duration,
    /// Size of the captured monitor or window, before scaling.
    pub source: Resolution,
    pub motion: Motion,
}

impl Segment {
    pub fn moving(duration: Duration, source: Resolution, fps: u32) -> Self {
        Self {
            duration,
            source,
            motion: Motion::Moving { fps },
        }
    }

    pub fn still(duration: Duration, source: Resolution) -> Self {
        Self {
            duration,
            source,
            motion: Motion::Still,
        }
    }
}

/// A scripted video source. See the module docs.
pub struct SyntheticSource {
    clock: SharedClock,
    epoch: Instant,
    start: Instant,
    script: Vec<Segment>,
    output: OutputSize,
    /// Segment and capture number of the last event handed over.
    last: Option<(usize, u64)>,
    frames: u64,
    /// Pictures drawn so far, by size and variant: drawing a 1080p picture
    /// pixel by pixel is slow in a debug build, copying one is not.
    pictures: Vec<((Resolution, u64), YuvFrame)>,
}

/// Pictures the synthetic source keeps.
const KEPT_PICTURES: usize = 4;

impl SyntheticSource {
    /// Plays `script` from the clock's current time; timestamps count from
    /// `epoch`. An empty script is a still 1280x720 screen.
    pub fn new(
        clock: SharedClock,
        epoch: MediaEpoch,
        script: Vec<Segment>,
        output: OutputSize,
    ) -> Self {
        let script = if script.is_empty() {
            vec![Segment::still(Duration::ZERO, Resolution::new(1280, 720))]
        } else {
            script
        };
        let start = clock.now();
        Self {
            clock,
            epoch: epoch.instant(),
            start,
            script,
            output,
            last: None,
            frames: 0,
            pictures: Vec::new(),
        }
    }

    /// Frames handed over so far.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The segment playing `elapsed` after the start, and when it started.
    fn segment_at(&self, elapsed: Duration) -> (usize, Duration) {
        let mut begin = Duration::ZERO;
        for (i, segment) in self.script.iter().enumerate() {
            let end = begin.saturating_add(segment.duration);
            if elapsed < end || i + 1 == self.script.len() {
                return (i, begin);
            }
            begin = end;
        }
        unreachable!("the script is never empty")
    }

    /// The picture of `size` for `variant`, drawn once and then copied.
    fn cached_picture(&mut self, size: Resolution, variant: u64) -> Result<YuvFrame, CaptureError> {
        let key = (size, variant);
        if let Some((_, picture)) = self.pictures.iter().find(|(k, _)| *k == key) {
            return Ok(picture.clone());
        }
        let picture = Self::picture(size, variant)?;
        if self.pictures.len() == KEPT_PICTURES {
            self.pictures.remove(0);
        }
        self.pictures.push((key, picture.clone()));
        Ok(picture)
    }

    /// A frame of `size`: a diagonal gradient that moves with `n`.
    fn picture(size: Resolution, n: u64) -> Result<YuvFrame, CaptureError> {
        let mut frame = YuvFrame::black(size)?;
        let w = size.width as usize;
        let shift = (n % 200) as usize;
        let (y, u, v) = frame.planes_mut();
        for (i, px) in y.iter_mut().enumerate() {
            *px = 16 + ((i % w + i / w + shift * 3) % 200) as u8;
        }
        u.fill(128 - (shift / 4) as u8);
        v.fill(128 + (shift / 4) as u8);
        Ok(frame)
    }
}

impl VideoSource for SyntheticSource {
    fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
        let now = self.clock.now();
        let elapsed = now.saturating_duration_since(self.start);
        let (index, begin) = self.segment_at(elapsed);
        let segment = self.script[index];
        let into = elapsed - begin;
        // Capture number within the segment of the newest event due now.
        let (capture, fps) = match segment.motion {
            Motion::Still => (0, None),
            Motion::Moving { fps } | Motion::EmptyBuffers { fps } => {
                let n = into.as_nanos() * u128::from(fps.max(1)) / 1_000_000_000;
                (u64::try_from(n).unwrap_or(u64::MAX), Some(fps))
            }
        };
        if self.last == Some((index, capture)) {
            return Ok(None);
        }
        self.last = Some((index, capture));
        if let Motion::EmptyBuffers { .. } = segment.motion {
            return Err(CaptureError::BadFrame("empty buffer"));
        }
        let size = self.output.for_source(segment.source)?;
        // A moving picture alternates between two variants, so every frame
        // differs from the one before; each segment has its own pair.
        let n = if fps.is_some() { capture % 2 } else { 0 };
        let frame = self.cached_picture(size, n + index as u64 * 2)?;
        self.frames += 1;
        let us = now.saturating_duration_since(self.epoch).as_micros();
        Ok(Some(CapturedFrame {
            frame,
            source_size: segment.source,
            timestamp_us: u64::try_from(us).unwrap_or(u64::MAX),
        }))
    }

    fn set_output(&mut self, output: OutputSize) {
        self.output = output;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{Clock, ManualClock};

    fn r(w: u32, h: u32) -> Resolution {
        Resolution::new(w, h)
    }

    fn source(script: Vec<Segment>, output: OutputSize) -> (SyntheticSource, ManualClock) {
        let clock = ManualClock::new();
        let shared: SharedClock = Arc::new(clock.clone());
        let epoch = clock.epoch_now();
        (SyntheticSource::new(shared, epoch, script, output), clock)
    }

    #[test]
    fn a_still_screen_sends_one_frame_until_the_next_segment() {
        let script = vec![
            Segment::still(Duration::from_secs(2), r(1920, 1080)),
            Segment::still(Duration::from_secs(2), r(1280, 720)),
        ];
        let (mut s, clock) = source(script, output_for(Preset::P720));
        let first = s.poll().unwrap().expect("damage when it appears");
        assert_eq!(first.frame.resolution(), r(1280, 720), "scaled to 720p");
        assert_eq!(first.source_size, r(1920, 1080));
        assert_eq!(first.timestamp_us, 0);
        for _ in 0..10 {
            clock.advance(Duration::from_millis(100));
            assert!(s.poll().unwrap().is_none(), "nothing while still");
        }
        clock.advance(Duration::from_secs(1));
        let next = s.poll().unwrap().expect("the next segment appears");
        assert_eq!(next.source_size, r(1280, 720));
        assert_eq!(next.timestamp_us, 2_000_000);
        assert!(s.poll().unwrap().is_none());
        assert_eq!(s.frames(), 2);
    }

    #[test]
    fn a_moving_screen_sends_the_newest_frame_at_its_rate() {
        let script = vec![Segment::moving(Duration::from_secs(10), r(640, 368), 10)];
        let (mut s, clock) = source(script, output_for(Preset::Native));
        let a = s.poll().unwrap().unwrap();
        assert!(s.poll().unwrap().is_none(), "one frame per capture");
        clock.advance(Duration::from_millis(100));
        let b = s.poll().unwrap().unwrap();
        assert_ne!(a.frame.y(), b.frame.y(), "the picture moves");
        // Three captures passed: only the newest is handed over.
        clock.advance(Duration::from_millis(300));
        let c = s.poll().unwrap().unwrap();
        assert_eq!(c.timestamp_us, 400_000);
        assert!(s.poll().unwrap().is_none());
        assert_eq!(c.frame.resolution(), r(640, 368), "native keeps the size");
    }

    #[test]
    fn the_output_size_follows_set_output() {
        let script = vec![Segment::moving(Duration::from_secs(10), r(1920, 1080), 30)];
        let (mut s, clock) = source(script, output_for(Preset::P1080));
        assert_eq!(s.poll().unwrap().unwrap().frame.resolution(), r(1920, 1080));
        s.set_output(output_for(Preset::P720));
        clock.advance(Duration::from_millis(40));
        assert_eq!(s.poll().unwrap().unwrap().frame.resolution(), r(1280, 720));
    }

    #[test]
    fn empty_buffers_are_transient_errors() {
        let script = vec![
            Segment {
                duration: Duration::from_millis(200),
                source: r(640, 368),
                motion: Motion::EmptyBuffers { fps: 10 },
            },
            Segment::still(Duration::ZERO, r(640, 368)),
        ];
        let (mut s, clock) = source(script, output_for(Preset::Native));
        let e = s.poll().unwrap_err();
        assert!(is_transient(&e), "{e}");
        assert!(s.poll().unwrap().is_none(), "one error per buffer");
        clock.advance(Duration::from_millis(200));
        assert!(s.poll().unwrap().is_some(), "frames resume");
    }

    #[test]
    fn errors_that_end_the_capture_are_not_transient() {
        assert!(is_transient(&CaptureError::BadFrame("x")));
        assert!(is_transient(&CaptureError::Timeout));
        for fatal in [
            CaptureError::Closed,
            CaptureError::Cancelled,
            CaptureError::Unsupported,
            CaptureError::PipeWire("gone".into()),
            CaptureError::Portal("no".into()),
        ] {
            assert!(!is_transient(&fatal), "{fatal}");
        }
    }

    #[test]
    fn presets_map_to_capture_output_sizes() {
        let src = r(2560, 1600);
        let size = |p| output_for(p).for_source(src).unwrap();
        assert_eq!(size(Preset::P720), r(1152, 720));
        assert_eq!(size(Preset::P1080), r(1728, 1080));
        assert_eq!(size(Preset::P1440), r(2304, 1440));
        assert_eq!(size(Preset::Native), r(2304, 1440));
    }
}
