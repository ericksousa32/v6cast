//! Where the host's video comes from.
//!
//! A [`VideoSource`] hands over captured frames without waiting: the host's
//! pacing thread polls it at every tick and keeps the newest frame. Two
//! sources exist:
//!
//! * [`ScreenCapture`], the portal + PipeWire capture of `v6cast-media`;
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
use v6cast_media::{Alignment, Preset, Resolution, YuvFrame};

use crate::clock::SharedClock;

/// A source of captured video frames.
pub trait VideoSource: Send {
    /// The newest frame captured since the last call, or `Ok(None)` when
    /// there is none. Never waits. An error for one buffer (see
    /// [`is_transient`]) is followed by more frames.
    fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError>;

    /// Size the following frames are scaled to (a preset change).
    fn set_output(&mut self, output: OutputSize);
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
}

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
        let n = if fps.is_some() { capture } else { 0 };
        let frame = Self::picture(size, n + index as u64 * 1000)?;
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
